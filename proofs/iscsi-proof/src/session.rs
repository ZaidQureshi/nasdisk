//! One iSCSI session with one connection (RFC 7143), ErrorRecoveryLevel 0.
//!
//! Login runs on the caller's thread. After it, a reader thread takes every
//! PDU the target sends (Data-In, SCSI Response, R2T, NOP-In, Async
//! Message, Reject, Logout Response) and a sender thread writes every PDU in
//! the order commands were numbered, so that the reader never blocks on a
//! write and CmdSN order always matches wire order.

use iscsi_target::pdu::{self, op, Bhs, PduReader, RESERVED_TAG};
use iscsi_target::{chap, text};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// What to log in to, and as whom.
#[derive(Clone)]
pub struct LoginOptions {
    /// `host:port`; the port defaults to 3260.
    pub portal: String,
    pub target: String,
    pub initiator: String,
    /// The initiator session ID. A login with the ISID of a live session of
    /// the same initiator name reinstates it: the target ends the old one.
    pub isid: [u8; 6],
    /// One-way CHAP user name and secret.
    pub chap: Option<(String, Vec<u8>)>,
    pub lun: u16,
    /// Our MaxRecvDataSegmentLength.
    pub max_recv: u32,
    pub max_burst: u32,
    pub first_burst: u32,
    pub timeout: Duration,
}

impl LoginOptions {
    /// A new random-format ISID (RFC 7143, 10.12.5, type 10b).
    pub fn random_isid() -> [u8; 6] {
        let mut r = [0u8; 6];
        let _ = iscsi_target::random::fill(&mut r);
        r[0] = 0x80;
        r
    }
}

/// The operational values the login settled on.
#[derive(Clone, Debug, Default)]
pub struct Negotiated {
    pub tsih: u16,
    pub auth: String,
    /// The target's MaxRecvDataSegmentLength: our largest data segment.
    pub target_max_recv: u32,
    pub first_burst: u32,
    pub max_burst: u32,
    pub immediate_data: bool,
    pub initial_r2t: bool,
    pub max_outstanding_r2t: u32,
    /// Every key the target sent, in order.
    pub target_keys: Vec<(String, String)>,
    pub login_time: Duration,
    /// MaxCmdSN - ExpCmdSN + 1 after login: commands we may have in flight.
    pub cmd_window: u32,
}

#[derive(Debug)]
pub enum LoginError {
    Io(io::Error),
    Refused { class: u8, detail: u8 },
    Protocol(String),
}

impl fmt::Display for LoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoginError::Io(e) => write!(f, "{e}"),
            LoginError::Refused { class, detail } => {
                write!(f, "the target refused the login: {} (status {class:#04x}{detail:02x})", login_status(*class, *detail))
            }
            LoginError::Protocol(m) => write!(f, "login protocol error: {m}"),
        }
    }
}

impl From<io::Error> for LoginError {
    fn from(e: io::Error) -> Self {
        LoginError::Io(e)
    }
}

/// RFC 7143, 11.13.5.
pub fn login_status(class: u8, detail: u8) -> &'static str {
    match (class, detail) {
        (1, 1) => "target moved temporarily",
        (1, 2) => "target moved permanently",
        (2, 0) => "initiator error",
        (2, 1) => "authentication failure",
        (2, 2) => "authorization failure (this initiator may not use the target)",
        (2, 3) => "target not found",
        (2, 4) => "target removed",
        (2, 5) => "unsupported version",
        (2, 6) => "too many connections",
        (2, 7) => "missing parameter",
        (2, 8) => "cannot include in session",
        (2, 9) => "session type not supported",
        (2, 10) => "session does not exist",
        (2, 11) => "invalid request during login",
        (3, 0) => "target error",
        (3, 1) => "service unavailable",
        (3, 2) => "out of resources",
        _ => "unknown status",
    }
}

/// How a command ended at the target.
#[derive(Clone, Debug, Default)]
pub struct Completion {
    /// iSCSI response code: 0 means the target completed the command.
    pub response: u8,
    /// SCSI status: 0 GOOD, 2 CHECK CONDITION, 8 BUSY, 0x18 RESERVATION
    /// CONFLICT, 0x28 TASK SET FULL.
    pub status: u8,
    /// Sense data, for CHECK CONDITION.
    pub sense: Vec<u8>,
    /// Data-In, for reads.
    pub data: Vec<u8>,
    /// Bytes the target did not transfer (underflow) or could not
    /// (overflow, negative).
    pub residual: i64,
}

/// Direction and data of a command.
pub enum Dir {
    None,
    /// Expected Data-In length.
    Read(usize),
    Write(Arc<Vec<u8>>),
}

/// An Async Message from the target (RFC 7143, 11.9).
#[derive(Clone, Debug)]
pub struct AsyncEvent {
    pub event: u8,
    pub params: [u16; 3],
    #[allow(dead_code)]
    pub at: Instant,
}

impl AsyncEvent {
    pub fn describe(&self) -> String {
        let what = match self.event {
            0 => "SCSI asynchronous event",
            1 => "target requests logout",
            2 => "target will drop this connection",
            3 => "target will drop every connection of the session",
            4 => "target requests renegotiation",
            _ => "vendor-specific event",
        };
        format!("{what} (event {}, parameters {:?})", self.event, self.params)
    }
}

/// Counters a test can read.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub commands: u64,
    pub r2ts: u64,
    pub data_out_pdus: u64,
    /// NOP-Ins the target sent unasked (its keep-alive pings).
    pub target_pings: u64,
    pub async_events: Vec<AsyncEvent>,
    pub rejects: u64,
}

struct Task {
    /// Read buffer, filled by Data-In.
    buf: Mutex<Vec<u8>>,
    write: Option<Arc<Vec<u8>>>,
    done: Mutex<Option<Result<Completion, String>>>,
    cv: Condvar,
}

impl Task {
    fn new(read_len: usize, write: Option<Arc<Vec<u8>>>) -> Arc<Task> {
        Arc::new(Task { buf: Mutex::new(vec![0u8; read_len]), write, done: Mutex::new(None), cv: Condvar::new() })
    }

    fn finish(&self, r: Result<Completion, String>) {
        let mut d = lock(&self.done);
        if d.is_none() {
            *d = Some(r);
            self.cv.notify_all();
        }
    }

    fn wait(&self, timeout: Duration) -> Result<Completion, String> {
        let deadline = Instant::now() + timeout;
        let mut d = lock(&self.done);
        loop {
            if let Some(r) = d.take() {
                return r;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("no answer within {} s", timeout.as_secs()));
            }
            d = self.cv.wait_timeout(d, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

struct State {
    cmd_sn: u32,
    exp_cmd_sn: u32,
    max_cmd_sn: u32,
    next_itt: u32,
    tasks: HashMap<u32, Arc<Task>>,
    closed: Option<String>,
}

#[allow(clippy::enum_variant_names)]
enum Out {
    Cmd { bhs: Bhs, data: Option<Arc<Vec<u8>>>, imm: usize },
    DataOut { itt: u32, ttt: u32, lun: u64, off: usize, len: usize, data: Arc<Vec<u8>> },
    Pdu { bhs: Bhs, data: Vec<u8> },
}

struct Inner {
    stream: TcpStream,
    lun: u64,
    neg: Negotiated,
    state: Mutex<State>,
    window: Condvar,
    exp_stat_sn: AtomicU32,
    out: Mutex<Option<mpsc::Sender<Out>>>,
    stats: Mutex<Stats>,
    target_pings: AtomicU64,
    r2ts: AtomicU64,
    data_out_pdus: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Serial number arithmetic (RFC 1982, 32 bits): a < b.
fn sn_lt(a: u32, b: u32) -> bool {
    a != b && (b.wrapping_sub(a) as i32) > 0
}

fn sn_le(a: u32, b: u32) -> bool {
    a == b || sn_lt(a, b)
}

/// How a PDU's StatSN field counts (RFC 7143, 11.7.4 and 11.19).
#[derive(Clone, Copy, PartialEq)]
enum Stat {
    /// The PDU carries status: ExpStatSN becomes StatSN + 1.
    Advance,
    /// The field holds the next StatSN without using it.
    Peek,
    /// The field is reserved.
    Ignore,
}

impl Inner {
    fn update_sn(&self, b: &Bhs, stat: Stat) {
        match stat {
            Stat::Advance => self.raise_exp_stat(b.u32_at(24).wrapping_add(1)),
            Stat::Peek => self.raise_exp_stat(b.u32_at(24)),
            Stat::Ignore => {}
        }
        let exp = b.u32_at(28);
        let max = b.u32_at(32);
        // MaxCmdSN < ExpCmdSN - 1 means both fields are to be ignored.
        if sn_lt(max, exp.wrapping_sub(1)) {
            return;
        }
        let mut st = lock(&self.state);
        if sn_lt(st.exp_cmd_sn, exp) {
            st.exp_cmd_sn = exp;
        }
        if sn_lt(st.max_cmd_sn, max) {
            st.max_cmd_sn = max;
            self.window.notify_all();
        }
    }

    fn raise_exp_stat(&self, v: u32) {
        let cur = self.exp_stat_sn.load(Ordering::Relaxed);
        if sn_lt(cur, v) {
            self.exp_stat_sn.store(v, Ordering::Relaxed);
        }
    }

    fn task(&self, itt: u32) -> Option<Arc<Task>> {
        lock(&self.state).tasks.get(&itt).cloned()
    }

    fn complete(&self, itt: u32, r: Result<Completion, String>) {
        let t = lock(&self.state).tasks.remove(&itt);
        if let Some(t) = t {
            t.finish(r);
        }
    }

    fn send(&self, o: Out) -> Result<(), String> {
        match lock(&self.out).as_ref() {
            Some(tx) => tx.send(o).map_err(|_| "the connection is closed".to_string()),
            None => Err("the connection is closed".into()),
        }
    }

    /// Ends the connection: every waiting command fails with `why`.
    fn close(&self, why: String) {
        let tasks: Vec<Arc<Task>> = {
            let mut st = lock(&self.state);
            if st.closed.is_none() {
                st.closed = Some(why.clone());
            }
            self.window.notify_all();
            st.tasks.drain().map(|(_, t)| t).collect()
        };
        for t in tasks {
            t.finish(Err(why.clone()));
        }
        lock(&self.out).take();
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn header(&self, opcode: u8, itt: u32) -> Bhs {
        let mut b = Bhs::new(opcode);
        b.set_lun(self.lun);
        b.set_itt(itt);
        b
    }
}

pub struct Session {
    inner: Arc<Inner>,
    threads: Vec<JoinHandle<()>>,
    pub neg: Negotiated,
    pub isid: [u8; 6],
}

/// The 8-byte LUN field for a LUN below 16384 (SAM peripheral or flat
/// addressing).
pub fn lun_field(lun: u16) -> u64 {
    if lun < 256 {
        (lun as u64) << 48
    } else {
        ((0x4000 | lun as u64) & 0x7fff) << 48
    }
}

impl Session {
    pub fn login(o: &LoginOptions) -> Result<Session, LoginError> {
        let started = Instant::now();
        let addr_text = with_port(&o.portal);
        let addr = addr_text
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| LoginError::Protocol(format!("{addr_text} has no address")))?;
        let mut s = TcpStream::connect_timeout(&addr, o.timeout)?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(o.timeout))?;
        s.set_write_timeout(Some(o.timeout))?;

        let mut l = Login { s: &mut s, isid: o.isid, cmd_sn: 1, exp_stat_sn: 0, exp_cmd_sn: 1, max_cmd_sn: 1, tsih: 0 };
        let mut neg = Negotiated::default();

        // Security stage.
        let mut keys: Vec<(String, String)> = vec![
            ("InitiatorName".into(), o.initiator.clone()),
            ("SessionType".into(), "Normal".into()),
            ("TargetName".into(), o.target.clone()),
            ("AuthMethod".into(), if o.chap.is_some() { "CHAP,None".into() } else { "None".into() }),
        ];
        let (mut flags, got) = l.exchange(0, 1, o.chap.is_none(), &keys)?;
        neg.target_keys.extend(got.iter().cloned());
        let method = get(&got, "AuthMethod").unwrap_or("None").to_string();
        neg.auth = method.clone();
        match method.as_str() {
            "CHAP" => {
                let Some((user, secret)) = &o.chap else {
                    return Err(LoginError::Protocol("the target wants CHAP and no CHAP secret was given".into()));
                };
                let (_, got) = l.exchange(0, 1, false, &[("CHAP_A".to_string(), "5".to_string())])?;
                neg.target_keys.extend(got.iter().cloned());
                if get(&got, "CHAP_A") != Some("5") {
                    return Err(LoginError::Protocol(format!("the target chose CHAP algorithm {:?}, not MD5", get(&got, "CHAP_A"))));
                }
                let id: u8 = get(&got, "CHAP_I")
                    .and_then(|v| v.trim().parse().ok())
                    .ok_or_else(|| LoginError::Protocol("no usable CHAP_I".into()))?;
                let challenge = get(&got, "CHAP_C")
                    .and_then(chap::decode_binary)
                    .ok_or_else(|| LoginError::Protocol("no usable CHAP_C".into()))?;
                let answer = chap::response(id, secret, &challenge);
                keys = vec![("CHAP_N".into(), user.clone()), ("CHAP_R".into(), chap::encode_hex(&answer))];
                let (f, got) = l.exchange(0, 1, true, &keys)?;
                neg.target_keys.extend(got.iter().cloned());
                flags = f;
            }
            "None" => {}
            m => return Err(LoginError::Protocol(format!("the target chose authentication method {m:?}"))),
        }
        // Until the target agrees to move on to the operational stage.
        let mut rounds = 0;
        while !(flags & 0x80 != 0 && flags & 3 == 1) {
            rounds += 1;
            if rounds > 4 {
                return Err(LoginError::Protocol("the target never left the security stage".into()));
            }
            let (f, got) = l.exchange(0, 1, true, &[])?;
            neg.target_keys.extend(got.iter().cloned());
            flags = f;
        }

        // Operational parameter stage.
        let ours: Vec<(String, String)> = vec![
            ("HeaderDigest".into(), "None".into()),
            ("DataDigest".into(), "None".into()),
            ("MaxConnections".into(), "1".into()),
            ("InitialR2T".into(), "Yes".into()),
            ("ImmediateData".into(), "Yes".into()),
            ("MaxRecvDataSegmentLength".into(), o.max_recv.to_string()),
            ("MaxBurstLength".into(), o.max_burst.to_string()),
            ("FirstBurstLength".into(), o.first_burst.to_string()),
            ("DefaultTime2Wait".into(), "0".into()),
            ("DefaultTime2Retain".into(), "0".into()),
            ("MaxOutstandingR2T".into(), "1".into()),
            ("DataPDUInOrder".into(), "Yes".into()),
            ("DataSequenceInOrder".into(), "Yes".into()),
            ("ErrorRecoveryLevel".into(), "0".into()),
        ];
        // RFC 7143 defaults, for keys the target leaves out.
        neg.target_max_recv = 8192;
        neg.first_burst = 65536;
        neg.max_burst = 262144;
        neg.immediate_data = true;
        neg.initial_r2t = true;
        neg.max_outstanding_r2t = 1;
        let mut send = ours.clone();
        let mut rounds = 0;
        loop {
            rounds += 1;
            if rounds > 6 {
                return Err(LoginError::Protocol("operational negotiation did not finish".into()));
            }
            let (f, got) = l.exchange(1, 3, true, &send)?;
            neg.target_keys.extend(got.iter().cloned());
            send = Vec::new();
            for (k, v) in &got {
                let num = || v.trim().parse::<u32>().ok();
                match k.as_str() {
                    "MaxRecvDataSegmentLength" => neg.target_max_recv = num().unwrap_or(8192).max(512),
                    "FirstBurstLength" => neg.first_burst = num().unwrap_or(neg.first_burst),
                    "MaxBurstLength" => neg.max_burst = num().unwrap_or(neg.max_burst),
                    "MaxOutstandingR2T" => neg.max_outstanding_r2t = num().unwrap_or(1),
                    "ImmediateData" => neg.immediate_data = v == "Yes",
                    "InitialR2T" => neg.initial_r2t = v == "Yes",
                    "TargetAlias" | "TargetAddress" | "TargetPortalGroupTag" | "TargetName" => {}
                    _ => {
                        // A key the target offers on its own: accept it, unless
                        // it is an answer to one of ours.
                        let offered_by_us = ours.iter().any(|(ok, _)| ok == k);
                        let special = matches!(v.as_str(), "Reject" | "Irrelevant" | "NotUnderstood");
                        if !offered_by_us && !special {
                            let answer = if v.contains(',') {
                                if v.split(',').any(|x| x == "None") { "None".to_string() } else { v.split(',').next().unwrap_or("").to_string() }
                            } else {
                                v.clone()
                            };
                            send.push((k.clone(), answer));
                        }
                    }
                }
            }
            if f & 0x80 != 0 && f & 3 == 3 {
                break;
            }
        }
        if l.tsih == 0 {
            return Err(LoginError::Protocol("the final login response has no TSIH".into()));
        }
        neg.tsih = l.tsih;
        neg.login_time = started.elapsed();
        neg.cmd_window = l.max_cmd_sn.wrapping_sub(l.exp_cmd_sn).wrapping_add(1);
        let (cmd_sn, exp_cmd_sn, max_cmd_sn, exp_stat_sn) = (l.exp_cmd_sn, l.exp_cmd_sn, l.max_cmd_sn, l.exp_stat_sn);

        s.set_read_timeout(None)?;
        s.set_write_timeout(Some(Duration::from_secs(60)))?;
        let (tx, rx) = mpsc::channel();
        let inner = Arc::new(Inner {
            stream: s.try_clone()?,
            lun: lun_field(o.lun),
            neg: neg.clone(),
            state: Mutex::new(State { cmd_sn, exp_cmd_sn, max_cmd_sn, next_itt: 1, tasks: HashMap::new(), closed: None }),
            window: Condvar::new(),
            exp_stat_sn: AtomicU32::new(exp_stat_sn),
            out: Mutex::new(Some(tx)),
            stats: Mutex::new(Stats::default()),
            target_pings: AtomicU64::new(0),
            r2ts: AtomicU64::new(0),
            data_out_pdus: AtomicU64::new(0),
        });
        let mut threads = Vec::new();
        {
            let inner = inner.clone();
            let r = PduReader::new(s.try_clone()?, 256 * 1024);
            threads.push(thread::Builder::new().name("iscsi-rx".into()).spawn(move || reader(inner, r))?);
        }
        {
            let inner = inner.clone();
            let w = s;
            threads.push(thread::Builder::new().name("iscsi-tx".into()).spawn(move || sender(inner, w, rx))?);
        }
        Ok(Session { inner, threads, neg, isid: o.isid })
    }

    /// Runs one SCSI command and waits up to `timeout` for its end.
    pub fn command(&self, cdb: &[u8], dir: Dir, timeout: Duration) -> Result<Completion, String> {
        assert!(cdb.len() <= 16);
        let (read_len, write, edtl, flags) = match dir {
            Dir::None => (0, None, 0, 0x80u8),
            Dir::Read(n) => (n, None, n, 0x80 | 0x40),
            Dir::Write(d) => {
                let n = d.len();
                (0, Some(d), n, 0x80 | 0x20)
            }
        };
        let task = Task::new(read_len, write.clone());
        {
            let deadline = Instant::now() + timeout;
            let mut st = lock(&self.inner.state);
            loop {
                if let Some(why) = &st.closed {
                    return Err(why.clone());
                }
                if sn_le(st.cmd_sn, st.max_cmd_sn) {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(format!("the target's command window stayed closed for {} s", timeout.as_secs()));
                }
                st = self.inner.window.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
            }
            let mut itt = st.next_itt;
            while itt == RESERVED_TAG || st.tasks.contains_key(&itt) {
                itt = itt.wrapping_add(1);
            }
            st.next_itt = itt.wrapping_add(1);
            let cmd_sn = st.cmd_sn;
            st.cmd_sn = cmd_sn.wrapping_add(1);
            st.tasks.insert(itt, task.clone());

            let mut b = self.inner.header(op::SCSI_CMD, itt);
            b.set_flags(flags | 0x01); // simple task attribute
            b.set_u32(20, edtl as u32);
            b.set_u32(24, cmd_sn);
            b.0[32..32 + cdb.len()].copy_from_slice(cdb);
            let imm = match &write {
                Some(d) if self.neg.immediate_data => {
                    d.len().min(self.neg.first_burst as usize).min(self.neg.target_max_recv as usize)
                }
                _ => 0,
            };
            b.set_data_len(imm);
            if let Err(e) = self.inner.send(Out::Cmd { bhs: b, data: write, imm }) {
                st.tasks.remove(&itt);
                return Err(e);
            }
            lock(&self.inner.stats).commands += 1;
        }
        let mut c = task.wait(timeout)?;
        if read_len > 0 {
            c.data = std::mem::take(&mut *lock(&task.buf));
        }
        Ok(c)
    }

    /// Sends a NOP-Out ping and waits for the target's NOP-In.
    pub fn ping(&self, timeout: Duration) -> Result<Duration, String> {
        let task = Task::new(0, None);
        let started = Instant::now();
        {
            let mut st = lock(&self.inner.state);
            if let Some(why) = &st.closed {
                return Err(why.clone());
            }
            let mut itt = st.next_itt;
            while itt == RESERVED_TAG || st.tasks.contains_key(&itt) {
                itt = itt.wrapping_add(1);
            }
            st.next_itt = itt.wrapping_add(1);
            st.tasks.insert(itt, task.clone());
            let mut b = self.inner.header(op::NOP_OUT, itt);
            b.0[0] |= 0x40; // immediate
            b.set_flags(0x80);
            b.set_u32(20, RESERVED_TAG);
            b.set_u32(24, st.cmd_sn);
            self.inner.send(Out::Pdu { bhs: b, data: Vec::new() })?;
        }
        task.wait(timeout)?;
        Ok(started.elapsed())
    }

    /// Logs out (closes the session) and waits for the answer.
    pub fn logout(&self, timeout: Duration) -> Result<u8, String> {
        let task = Task::new(0, None);
        {
            let mut st = lock(&self.inner.state);
            if let Some(why) = &st.closed {
                return Err(why.clone());
            }
            let itt = st.next_itt;
            st.next_itt = itt.wrapping_add(1);
            st.tasks.insert(itt, task.clone());
            let mut b = Bhs::new(op::LOGOUT_REQ);
            b.0[0] |= 0x40;
            b.set_flags(0x80); // reason 0: close the session
            b.set_itt(itt);
            b.set_u32(24, st.cmd_sn);
            self.inner.send(Out::Pdu { bhs: b, data: Vec::new() })?;
        }
        let c = task.wait(timeout)?;
        self.inner.close("logged out".into());
        Ok(c.response)
    }

    /// Drops the TCP connection with no logout, as a crash would.
    pub fn drop_connection(&self) {
        self.inner.close("connection dropped on purpose".into());
    }

    /// Why the connection ended, if it has.
    pub fn closed(&self) -> Option<String> {
        lock(&self.inner.state).closed.clone()
    }

    pub fn stats(&self) -> Stats {
        let mut s = lock(&self.inner.stats).clone();
        s.target_pings = self.inner.target_pings.load(Ordering::Relaxed);
        s.r2ts = self.inner.r2ts.load(Ordering::Relaxed);
        s.data_out_pdus = self.inner.data_out_pdus.load(Ordering::Relaxed);
        s
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.inner.close("session dropped".into());
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// `host:port`, with port 3260 when none is given.
pub fn with_port(p: &str) -> String {
    if p.starts_with('[') {
        if p.contains("]:") { p.to_string() } else { format!("{p}:3260") }
    } else if p.matches(':').count() == 1 {
        p.to_string()
    } else if p.contains(':') {
        format!("[{p}]:3260")
    } else {
        format!("{p}:3260")
    }
}

fn get<'a>(keys: &'a [(String, String)], k: &str) -> Option<&'a str> {
    keys.iter().rev().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str())
}

struct Login<'a> {
    s: &'a mut TcpStream,
    isid: [u8; 6],
    cmd_sn: u32,
    exp_stat_sn: u32,
    exp_cmd_sn: u32,
    max_cmd_sn: u32,
    tsih: u16,
}

impl Login<'_> {
    /// Sends one login request and returns the response's flags and keys,
    /// following continued (C bit) responses to their end.
    fn exchange(
        &mut self,
        csg: u8,
        nsg: u8,
        transit: bool,
        keys: &[(String, String)],
    ) -> Result<(u8, Vec<(String, String)>), LoginError> {
        let mut data = text::encode(keys);
        let mut transit = transit;
        let mut collected = Vec::new();
        loop {
            let mut b = Bhs::new(op::LOGIN_REQ);
            b.0[0] |= 0x40;
            b.set_flags(if transit { 0x80 | (csg << 2) | nsg } else { csg << 2 });
            b.set_data_len(data.len());
            b.0[8..14].copy_from_slice(&self.isid);
            b.set_u16(14, self.tsih);
            b.set_itt(0);
            b.set_u32(24, self.cmd_sn);
            b.set_u32(28, self.exp_stat_sn);
            pdu::write_pdu(self.s, &b, &data)?;

            let r = pdu::read_bhs(self.s)?;
            if r.opcode() != op::LOGIN_RSP {
                return Err(LoginError::Protocol(format!("expected a login response, got opcode {:#04x}", r.opcode())));
            }
            pdu::skip(self.s, r.ahs_len())?;
            let mut d = vec![0u8; r.data_len()];
            pdu::read_data(self.s, &mut d)?;
            let (class, detail) = (r.u8_at(36), r.u8_at(37));
            if class != 0 {
                return Err(LoginError::Refused { class, detail });
            }
            self.exp_stat_sn = r.u32_at(24).wrapping_add(1);
            self.exp_cmd_sn = r.u32_at(28);
            self.max_cmd_sn = r.u32_at(32);
            if r.u16_at(14) != 0 {
                self.tsih = r.u16_at(14);
            }
            collected.extend_from_slice(&d);
            if r.flags() & 0x40 != 0 {
                // The target has more text: ask for it with an empty request.
                data = Vec::new();
                transit = false;
                continue;
            }
            return Ok((r.flags(), text::parse(&collected)));
        }
    }
}

fn residual(b: &Bhs) -> i64 {
    let n = b.u32_at(44) as i64;
    match b.flags() {
        f if f & 0x02 != 0 => n,  // underflow
        f if f & 0x04 != 0 => -n, // overflow
        _ => 0,
    }
}

fn reader(inner: Arc<Inner>, mut r: PduReader<TcpStream>) {
    let why = loop {
        if let Err(e) = read_one(&inner, &mut r) {
            break e;
        }
    };
    let why = if why.kind() == io::ErrorKind::UnexpectedEof {
        "the target closed the connection".to_string()
    } else {
        format!("connection lost: {why}")
    };
    inner.close(why);
}

fn read_one(inner: &Inner, r: &mut PduReader<TcpStream>) -> io::Result<()> {
    let b = pdu::read_bhs(r)?;
    if b.ahs_len() > 0 {
        pdu::skip(r, b.ahs_len())?;
    }
    let dlen = b.data_len();
    let itt = b.itt();
    match b.opcode() {
        op::DATA_IN => {
            let has_status = b.flags() & 0x01 != 0;
            inner.update_sn(&b, if has_status { Stat::Advance } else { Stat::Ignore });
            let off = b.u32_at(40) as usize;
            match inner.task(itt) {
                Some(t) => {
                    let mut buf = lock(&t.buf);
                    if off + dlen > buf.len() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "Data-In past the end of the buffer"));
                    }
                    pdu::read_data(r, &mut buf[off..off + dlen])?;
                }
                None => pdu::skip_data(r, dlen)?,
            }
            if has_status {
                inner.complete(itt, Ok(Completion { status: b.u8_at(3), residual: residual(&b), ..Default::default() }));
            }
        }
        op::SCSI_RSP => {
            inner.update_sn(&b, Stat::Advance);
            let mut d = vec![0u8; dlen];
            pdu::read_data(r, &mut d)?;
            let sense = if d.len() >= 2 {
                let n = u16::from_be_bytes([d[0], d[1]]) as usize;
                d.get(2..2 + n).map(<[u8]>::to_vec).unwrap_or_default()
            } else {
                Vec::new()
            };
            inner.complete(
                itt,
                Ok(Completion { response: b.u8_at(2), status: b.u8_at(3), sense, residual: residual(&b), data: Vec::new() }),
            );
        }
        op::R2T => {
            inner.update_sn(&b, Stat::Peek);
            pdu::skip_data(r, dlen)?;
            inner.r2ts.fetch_add(1, Ordering::Relaxed);
            let (ttt, off, len) = (b.u32_at(20), b.u32_at(40) as usize, b.u32_at(44) as usize);
            if let Some(t) = inner.task(itt) {
                if let Some(data) = &t.write {
                    if off + len > data.len() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "R2T past the end of the write"));
                    }
                    let _ = inner.send(Out::DataOut { itt, ttt, lun: b.lun(), off, len, data: data.clone() });
                }
            }
        }
        op::NOP_IN => {
            let mut d = vec![0u8; dlen];
            pdu::read_data(r, &mut d)?;
            if itt == RESERVED_TAG {
                // The target's own ping. Its StatSN is not used up.
                inner.update_sn(&b, Stat::Peek);
                inner.target_pings.fetch_add(1, Ordering::Relaxed);
                let ttt = b.u32_at(20);
                if ttt != RESERVED_TAG {
                    let mut o = Bhs::new(op::NOP_OUT);
                    o.0[0] |= 0x40;
                    o.set_flags(0x80);
                    o.set_lun(b.lun());
                    o.set_itt(RESERVED_TAG);
                    o.set_u32(20, ttt);
                    o.set_u32(24, lock(&inner.state).cmd_sn);
                    o.set_data_len(d.len());
                    let _ = inner.send(Out::Pdu { bhs: o, data: d });
                }
            } else {
                inner.update_sn(&b, Stat::Advance);
                inner.complete(itt, Ok(Completion::default()));
            }
        }
        op::ASYNC_MSG => {
            inner.update_sn(&b, Stat::Advance);
            pdu::skip_data(r, dlen)?;
            let ev = AsyncEvent { event: b.u8_at(36), params: [b.u16_at(38), b.u16_at(40), b.u16_at(42)], at: Instant::now() };
            lock(&inner.stats).async_events.push(ev);
        }
        op::REJECT => {
            inner.update_sn(&b, Stat::Advance);
            let mut d = vec![0u8; dlen];
            pdu::read_data(r, &mut d)?;
            lock(&inner.stats).rejects += 1;
            let rejected_itt = if d.len() >= 20 { u32::from_be_bytes([d[16], d[17], d[18], d[19]]) } else { RESERVED_TAG };
            inner.complete(rejected_itt, Err(format!("the target rejected the PDU (reason {:#04x})", b.u8_at(2))));
        }
        op::LOGOUT_RSP | op::TMF_RSP | op::TEXT_RSP => {
            inner.update_sn(&b, Stat::Advance);
            pdu::skip_data(r, dlen)?;
            inner.complete(itt, Ok(Completion { response: b.u8_at(2), ..Default::default() }));
        }
        other => {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unexpected PDU opcode {other:#04x}")));
        }
    }
    Ok(())
}

fn sender(inner: Arc<Inner>, mut w: TcpStream, rx: mpsc::Receiver<Out>) {
    for o in rx {
        let exp_stat = inner.exp_stat_sn.load(Ordering::Relaxed);
        let r = match o {
            Out::Cmd { mut bhs, data, imm } => {
                bhs.set_u32(28, exp_stat);
                let d: &[u8] = match &data {
                    Some(d) => &d[..imm],
                    None => &[],
                };
                pdu::write_pdu(&mut w, &bhs, d)
            }
            Out::DataOut { itt, ttt, lun, off, len, data } => {
                let chunk = inner.neg.target_max_recv as usize;
                let mut res = Ok(());
                let mut sent = 0usize;
                let mut data_sn = 0u32;
                while sent < len {
                    let n = chunk.min(len - sent);
                    let mut b = Bhs::new(op::DATA_OUT);
                    if sent + n == len {
                        b.set_flags(0x80);
                    }
                    b.set_lun(lun);
                    b.set_itt(itt);
                    b.set_u32(20, ttt);
                    b.set_u32(28, inner.exp_stat_sn.load(Ordering::Relaxed));
                    b.set_u32(36, data_sn);
                    b.set_u32(40, (off + sent) as u32);
                    b.set_data_len(n);
                    res = pdu::write_pdu(&mut w, &b, &data[off + sent..off + sent + n]);
                    if res.is_err() {
                        break;
                    }
                    inner.data_out_pdus.fetch_add(1, Ordering::Relaxed);
                    sent += n;
                    data_sn += 1;
                }
                res
            }
            Out::Pdu { mut bhs, data } => {
                bhs.set_u32(28, exp_stat);
                pdu::write_pdu(&mut w, &bhs, &data)
            }
        };
        if let Err(e) = r {
            inner.close(format!("send failed: {e}"));
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_numbers_wrap() {
        assert!(sn_lt(1, 2));
        assert!(sn_lt(u32::MAX, 0));
        assert!(!sn_lt(0, u32::MAX));
        assert!(sn_le(5, 5));
    }

    #[test]
    fn lun_fields() {
        assert_eq!(lun_field(0), 0);
        assert_eq!(lun_field(1), 0x0001_0000_0000_0000);
        assert_eq!(lun_field(300), 0x412c_0000_0000_0000);
        assert_eq!(iscsi_target::pdu::decode_lun(lun_field(300)), Some(300));
    }
}
