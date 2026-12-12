//! One iSCSI connection: login, then the full feature phase.
//!
//! The reading thread parses PDUs, collects Data-Out, executes SCSI commands
//! and hands everything it wants to send to a writer thread. Only the writer
//! assigns StatSN, so status numbers always go out in order.

use crate::params::{self, Params};
use crate::pdu::{self, op, reject, Bhs, RESERVED_TAG};
use crate::scsi::{status, Outcome, Sense};
use crate::text;
use crate::wire;
use crate::{debug, info, trace, warn, Target};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufWriter, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Login PDUs may carry at most 8192 bytes (RFC 7143, 6.1); allow more.
const LOGIN_MAX_DATA: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionType {
    Normal,
    Discovery,
}

/// Outcome of a successful login.
pub struct LoginResult {
    pub session_type: SessionType,
    pub params: Params,
    pub initiator: String,
    /// Next StatSN to send.
    pub stat_sn: u32,
    /// CmdSN of the first command in the full feature phase.
    pub cmd_sn: u32,
    pub tsih: u16,
}

/// A small pool of data buffers, so large transfers don't hit the allocator.
pub struct BufPool {
    bufs: Mutex<Vec<Vec<u8>>>,
    max_buffers: usize,
    max_capacity: usize,
}

impl BufPool {
    pub fn new(max_buffers: usize, max_capacity: usize) -> Self {
        BufPool { bufs: Mutex::new(Vec::new()), max_buffers, max_capacity }
    }

    /// An empty buffer with at least `cap` bytes of capacity.
    pub fn get(&self, cap: usize) -> Vec<u8> {
        let mut g = self.bufs.lock().unwrap();
        if let Some(i) = g.iter().position(|b| b.capacity() >= cap) {
            let mut b = g.swap_remove(i);
            b.clear();
            return b;
        }
        drop(g);
        Vec::with_capacity(cap)
    }

    pub fn put(&self, mut b: Vec<u8>) {
        if b.capacity() == 0 || b.capacity() > self.max_capacity {
            return;
        }
        b.clear();
        let mut g = self.bufs.lock().unwrap();
        if g.len() < self.max_buffers {
            g.push(b);
        }
    }
}

/// Command sequence numbers, shared by reader and writer.
struct Seq {
    exp_cmd_sn: AtomicU32,
    window: u32,
    /// Commands handed to the worker pool and not finished yet. They use up
    /// the command window, which keeps the work queued per session bounded.
    running: AtomicU32,
}

impl Seq {
    fn exp(&self) -> u32 {
        self.exp_cmd_sn.load(Ordering::Acquire)
    }

    /// MaxCmdSN to advertise. ExpCmdSN - 1 closes the window. Initiators
    /// ignore a MaxCmdSN lower than one they have seen, so a smaller value
    /// only stops the window from growing.
    fn max(&self) -> u32 {
        let free = self.window.saturating_sub(self.running.load(Ordering::Acquire));
        self.exp().wrapping_add(free).wrapping_sub(1)
    }
}

/// Commands running on the worker pool, and task management responses
/// that wait for some of them to finish.
#[derive(Default)]
struct Running {
    tasks: Mutex<Tasks>,
}

#[derive(Default)]
struct Tasks {
    /// Commands on the pool by ITT. The flag is set when a task management
    /// function aborts the command: its response is then dropped.
    running: HashMap<u32, bool>,
    /// Task management responses that go out once the commands they
    /// aborted have finished.
    deferred: Vec<Deferred>,
}

/// A task management response waiting for aborted commands.
struct Deferred {
    itt: u32,
    response: u8,
    close: bool,
    /// The aborted commands still running.
    left: Vec<u32>,
}

impl Tasks {
    /// Marks the running commands among `itts` aborted. If any of them is
    /// still running, the response `tmf` is kept until they have all
    /// finished and true is returned; the connection reads on meanwhile.
    fn abort(&mut self, itts: impl IntoIterator<Item = u32>, tmf: (u32, u8, bool)) -> bool {
        let mut left = Vec::new();
        for itt in itts {
            if let Some(aborted) = self.running.get_mut(&itt) {
                *aborted = true;
                left.push(itt);
            }
        }
        if left.is_empty() {
            return false;
        }
        let (itt, response, close) = tmf;
        self.deferred.push(Deferred { itt, response, close, left });
        true
    }

    /// Forgets a finished command; returns whether it was aborted, and the
    /// task management responses that were waiting only for it.
    fn finished(&mut self, itt: u32) -> (bool, Vec<Out>) {
        let aborted = self.running.remove(&itt).unwrap_or(false);
        let mut ready = Vec::new();
        if aborted {
            self.deferred.retain_mut(|d| {
                d.left.retain(|&i| i != itt);
                if d.left.is_empty() {
                    ready.push(Out::Tmf { itt: d.itt, response: d.response, close: d.close });
                }
                !d.left.is_empty()
            });
        }
        (aborted, ready)
    }
}

/// Something for the writer to send.
enum Out {
    /// A finished SCSI command. For reads with GOOD status the data goes out
    /// as Data-In PDUs and the last one carries the status.
    Scsi {
        itt: u32,
        lun: u64,
        status: u8,
        sense: Option<Sense>,
        data: Vec<u8>,
        is_read: bool,
        edtl: u32,
        /// Residual flags (0x02 underflow, 0x04 overflow) and count for
        /// commands without Data-In.
        residual: (u8, u32),
        times: Times,
    },
    R2t {
        itt: u32,
        lun: u64,
        ttt: u32,
        r2tsn: u32,
        offset: u32,
        len: u32,
    },
    NopIn {
        itt: u32,
        lun: u64,
        data: Vec<u8>,
    },
    /// A task management response; `close` ends the connection after it.
    Tmf {
        itt: u32,
        response: u8,
        close: bool,
    },
    Text {
        itt: u32,
        ttt: u32,
        fin: bool,
        data: Vec<u8>,
    },
    Logout {
        itt: u32,
        response: u8,
    },
    Reject {
        reason: u8,
        header: [u8; pdu::BHS_LEN],
    },
    /// The command with this order number gets no response (it was
    /// aborted); with `in_order`, the responses after it may go.
    Skip {
        order: u64,
    },
}

impl Out {
    /// Gives a SCSI response its command's order number.
    fn numbered(mut self, order: u64) -> Out {
        if let Out::Scsi { times, .. } = &mut self {
            times.order = order;
        }
        self
    }
}

/// When a command was ready to run (it had arrived with all of its data),
/// when its response was queued for the writer, and the command's number in
/// the order the connection's commands were run (for `in_order`).
#[derive(Clone, Copy, Debug)]
struct Times {
    ready: Instant,
    queued: Instant,
    order: u64,
}

/// What a connection is working on, to time the pauses between commands.
#[derive(Default)]
struct Flow {
    /// Commands ready to run or running whose response has not been sent.
    busy: u32,
    /// When `busy` last dropped to zero; taken when the pause is counted.
    idle_since: Option<Instant>,
    /// Whether the current pause has had its ping (`TargetConfig::idle_ping`).
    pinged: bool,
    /// The last ping sent.
    ping: Option<Ping>,
}

/// A ping (a NOP-In the initiator must answer) sent during a pause.
#[derive(Clone, Copy, Debug)]
struct Ping {
    ttt: u32,
    sent: Instant,
    answered: bool,
    /// Whether the pause's next command has arrived.
    commanded: bool,
}

impl Flow {
    /// `n` responses were sent, or dropped, at `now`.
    fn done(&mut self, n: u32, now: Instant) {
        self.busy = self.busy.saturating_sub(n);
        if self.busy == 0 {
            self.idle_since = Some(now);
            self.pinged = false;
        }
    }

    /// When the current pause's ping is due, if the connection is pausing
    /// and has not had it yet.
    fn ping_due(&self, after: Duration) -> Option<Instant> {
        match self.idle_since {
            Some(since) if self.busy == 0 && !self.pinged => Some(since + after),
            _ => None,
        }
    }
}

/// Target transfer tags of pings: the high bit set, so that they are
/// told apart from those of R2Ts, which count up from 1.
const PING_TTT: u32 = 0x8000_0000;

fn lock(flow: &Mutex<Flow>) -> MutexGuard<'_, Flow> {
    flow.lock().unwrap_or_else(|e| e.into_inner())
}

/// The connection's socket as the reader sees it: counts the read calls.
struct Counted {
    inner: TcpStream,
    target: Arc<Target>,
}

impl Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.target.counters.wire.socket_reads.fetch_add(1, Ordering::Relaxed);
        self.inner.read(buf)
    }
}

/// Applies the TCP test switches (quick acknowledgements, send buffer
/// size) to a new connection.
fn tcp_options(stream: &TcpStream, target: &Target, peer: SocketAddr) {
    let c = &target.config;
    if c.quick_ack {
        if let Err(e) = wire::set_quick_ack(stream) {
            warn!("{}: cannot turn on quick acknowledgements: {}", peer, e);
        }
    }
    if let Some(n) = c.send_buffer {
        if let Err(e) = wire::set_send_buffer(stream, n) {
            warn!("{}: cannot set the send buffer to {} bytes: {}", peer, n, e);
        }
    }
    let buffer = match wire::send_buffer(stream) {
        Ok(n) => format!("{} bytes", n),
        Err(e) => format!("unknown ({})", e),
    };
    if c.quick_ack || c.send_buffer.is_some() {
        info!(
            "{}: TCP send buffer {}, quick acknowledgements {}",
            peer,
            buffer,
            if c.quick_ack { "on" } else { "off" }
        );
    } else {
        debug!("{}: TCP send buffer {}", peer, buffer);
    }
}

/// Serves one TCP connection until logout or disconnect.
pub fn run(stream: TcpStream, target: Arc<Target>) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let local = stream.local_addr()?;
    let peer = stream.peer_addr()?;
    tcp_options(&stream, &target, peer);
    let mut rd = pdu::PduReader::new(Counted { inner: stream.try_clone()?, target: target.clone() }, 256 * 1024);
    let mut wr = stream.try_clone()?;

    let login = match login(&mut rd, &mut wr, &target)? {
        Some(l) => l,
        None => {
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }
    };
    info!(
        "{}: {:?} session from {} (TSIH {}), burst {}/{}, data segments {}/{}, InitialR2T {}, ImmediateData {}",
        peer,
        login.session_type,
        login.initiator,
        login.tsih,
        login.params.first_burst_length,
        login.params.max_burst_length,
        login.params.target_mrdsl,
        login.params.initiator_mrdsl,
        login.params.initial_r2t,
        login.params.immediate_data,
    );

    let seq = Arc::new(Seq {
        exp_cmd_sn: AtomicU32::new(login.cmd_sn),
        window: target.config.cmd_window,
        running: AtomicU32::new(0),
    });
    let pool = Arc::new(BufPool::new(64, 32 * 1024 * 1024));
    let flow = Arc::new(Mutex::new(Flow::default()));
    let (tx, rx) = mpsc::channel::<Out>();
    let writer = Writer {
        w: BufWriter::with_capacity(256 * 1024, stream.try_clone()?),
        stat_sn: login.stat_sn,
        seq: seq.clone(),
        mrdsl: login.params.initiator_mrdsl as usize,
        max_burst: login.params.max_burst_length as usize,
        pool: pool.clone(),
        target: target.clone(),
        flow: flow.clone(),
        pings: 0,
        last_send: None,
        written: 0,
        next_order: 0,
        held: BTreeMap::new(),
    };
    let wh = std::thread::Builder::new().name("iscsi-writer".into()).spawn(move || writer.run(rx))?;

    let mut ffp = Ffp {
        target: target.clone(),
        running: Arc::new(Running::default()),
        params: login.params,
        session_type: login.session_type,
        seq,
        pool,
        tx,
        pending: HashMap::new(),
        next_ttt: 1,
        next_order: 0,
        local,
        text_accum: Vec::new(),
        arrived: Instant::now(),
        flow,
    };
    let res = ffp.run(&mut rd);
    if let Err(e) = &res {
        debug!("{}: reader stopped: {}", peer, e);
        let _ = stream.shutdown(Shutdown::Both);
    }
    drop(ffp); // closes the channel, so the writer finishes and exits
    match wh.join() {
        Ok(Err(e)) => debug!("{}: writer stopped: {}", peer, e),
        Err(_) => warn!("{}: writer thread panicked", peer),
        Ok(Ok(())) => {}
    }
    let _ = stream.shutdown(Shutdown::Both);
    info!("{}: connection closed", peer);
    if login.session_type == SessionType::Normal {
        info!("{}: commands since the target started: {}", peer, target.lun.stats.summary());
    }
    res
}

struct LoginResponse<'a> {
    req: &'a Bhs,
    flags: u8,
    stat_sn: u32,
    cmd_sn: u32,
    window: u32,
    tsih: u16,
    status_class: u8,
    status_detail: u8,
}

fn send_login_response<W: Write>(w: &mut W, r: LoginResponse<'_>, data: &[u8]) -> io::Result<()> {
    let mut h = Bhs::new(op::LOGIN_RSP);
    h.set_flags(r.flags);
    h.set_u8(2, 0x00); // Version-max
    h.set_u8(3, 0x00); // Version-active
    h.set_data_len(data.len());
    h.0[8..14].copy_from_slice(&r.req.0[8..14]); // ISID
    h.set_u16(14, r.tsih);
    h.set_itt(r.req.itt());
    h.set_u32(24, r.stat_sn);
    h.set_u32(28, r.cmd_sn);
    h.set_u32(32, r.cmd_sn.wrapping_add(r.window.saturating_sub(1)));
    h.set_u8(36, r.status_class);
    h.set_u8(37, r.status_detail);
    pdu::write_pdu(w, &h, data)?;
    w.flush()
}

/// Where authentication stands during a login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Auth {
    /// Nothing negotiated yet.
    Pending,
    /// We chose CHAP and wait for the initiator's algorithm list.
    Chosen,
    /// We sent a challenge and wait for the response.
    Challenged { id: u8, challenge: [u8; 16] },
    /// Authenticated, or no authentication needed.
    Done,
}

/// Runs the login phase. Returns `None` when the login was refused (the
/// refusal has already been sent).
pub fn login<R: Read, W: Write>(rd: &mut R, wr: &mut W, target: &Target) -> io::Result<Option<LoginResult>> {
    let prefs = &target.config.prefs;
    let window = target.config.cmd_window;
    let mut params = Params::rfc_defaults(prefs.max_recv_data_segment_length);
    let mut first = true;
    let mut stat_sn: u32 = 1;
    let mut cmd_sn: u32 = 0;
    let mut initiator: Option<String> = None;
    let mut session_type: Option<SessionType> = None;
    let mut target_name: Option<String> = None;
    let mut sent_tpgt = false;
    let mut sent_mrdsl = false;
    let mut sent_alias = false;
    let mut text_accum: Vec<u8> = Vec::new();
    let mut auth = Auth::Pending;

    loop {
        let bhs = pdu::read_bhs(rd)?;
        if bhs.opcode() != op::LOGIN_REQ {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("expected a login request, got {:?}", bhs)));
        }
        pdu::skip(rd, bhs.ahs_len())?;
        let dlen = bhs.data_len();
        if dlen > LOGIN_MAX_DATA {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "login data segment too long"));
        }
        let mut data = vec![0u8; dlen];
        pdu::read_data(rd, &mut data)?;

        let flags = bhs.flags();
        let transit = flags & 0x80 != 0;
        let cont = flags & 0x40 != 0;
        let csg = (flags >> 2) & 0x3;
        let nsg = flags & 0x3;

        // Refuses the login with a status class and detail.
        macro_rules! fail {
            ($class:expr, $detail:expr) => {
                return refuse(wr, &bhs, $class, $detail, stat_sn, cmd_sn, window)
            };
        }

        if first {
            cmd_sn = bhs.u32_at(24);
            let version_min = bhs.u8_at(3);
            if version_min > 0 {
                fail!(0x02, 0x05); // unsupported version
            }
            if bhs.u16_at(14) != 0 {
                fail!(0x02, 0x0a); // session does not exist
            }
        }

        text_accum.extend_from_slice(&data);
        if cont {
            // The initiator has more text for this stage: acknowledge and wait.
            send_login_response(
                wr,
                LoginResponse {
                    req: &bhs,
                    flags: csg << 2,
                    stat_sn,
                    cmd_sn,
                    window,
                    tsih: 0,
                    status_class: 0,
                    status_detail: 0,
                },
                &[],
            )?;
            stat_sn = stat_sn.wrapping_add(1);
            first = false;
            continue;
        }
        let pairs = text::parse(&text_accum);
        text_accum.clear();

        let mut resp: Vec<(String, String)> = Vec::new();
        let mut auth_method: Option<String> = None;
        let mut chap_keys: HashMap<String, String> = HashMap::new();
        for (k, v) in pairs {
            if k.starts_with("CHAP_") {
                trace!("login key {}", k);
                chap_keys.insert(k, v);
                continue;
            }
            trace!("login key {}={}", k, v);
            match k.as_str() {
                "InitiatorName" => initiator = Some(v),
                "InitiatorAlias" => {}
                "SessionType" => {
                    session_type = Some(match v.as_str() {
                        "Normal" => SessionType::Normal,
                        "Discovery" => SessionType::Discovery,
                        _ => fail!(0x02, 0x09),
                    })
                }
                "TargetName" => target_name = Some(v),
                "AuthMethod" => auth_method = Some(v),
                "TargetAlias" | "TargetAddress" | "TargetPortalGroupTag" => {}
                _ => {
                    if let Some(r) = params::negotiate(&mut params, prefs, &k, &v) {
                        resp.push((k, r));
                    }
                }
            }
        }

        if first && initiator.is_none() {
            fail!(0x02, 0x07); // missing parameter
        }
        let stype = session_type.unwrap_or(SessionType::Normal);

        // Authentication (RFC 7143, 12.1.3). With CHAP configured, normal
        // sessions must pass it before leaving the security stage.
        let chap = target.config.chap.as_ref();
        let chap_required = chap.is_some() && stype == SessionType::Normal;
        if csg == 0 {
            if let Some(m) = auth_method {
                let offered: Vec<&str> = m.split(',').map(str::trim).collect();
                if chap.is_some() && auth == Auth::Pending && offered.contains(&"CHAP") {
                    resp.push(("AuthMethod".into(), "CHAP".into()));
                    auth = Auth::Chosen;
                } else if !chap_required && offered.contains(&"None") {
                    resp.push(("AuthMethod".into(), "None".into()));
                    auth = Auth::Done;
                } else {
                    warn!("login from {} offers no usable authentication method ({})", who(&initiator), m);
                    fail!(0x02, 0x01); // authentication failure
                }
            }
            if let Some(a) = chap_keys.get("CHAP_A") {
                if auth != Auth::Chosen || !a.split(',').any(|x| x.trim() == "5") {
                    fail!(0x02, 0x01);
                }
                let mut c = [0u8; 17];
                crate::random::fill(&mut c)?;
                let challenge: [u8; 16] = c[1..].try_into().unwrap();
                resp.push(("CHAP_A".into(), "5".into()));
                resp.push(("CHAP_I".into(), c[0].to_string()));
                resp.push(("CHAP_C".into(), crate::chap::encode_hex(&challenge)));
                auth = Auth::Challenged { id: c[0], challenge };
            }
            if chap_keys.contains_key("CHAP_N") || chap_keys.contains_key("CHAP_R") {
                let (Auth::Challenged { id, challenge }, Some(creds)) = (auth, chap) else {
                    fail!(0x02, 0x01);
                };
                if chap_keys.contains_key("CHAP_I") || chap_keys.contains_key("CHAP_C") {
                    warn!("login from {} asks for mutual CHAP, which is not supported", who(&initiator));
                    fail!(0x02, 0x01);
                }
                let name = chap_keys.get("CHAP_N").map(String::as_str).unwrap_or("");
                let expected = crate::chap::response(id, &creds.secret, &challenge);
                let answer_ok = chap_keys
                    .get("CHAP_R")
                    .and_then(|r| crate::chap::decode_binary(r))
                    .is_some_and(|r| crate::chap::same(&r, &expected));
                if !answer_ok || !crate::chap::same(name.as_bytes(), creds.user.as_bytes()) {
                    warn!("CHAP authentication failed for user {:?} from {}", name, who(&initiator));
                    fail!(0x02, 0x01);
                }
                debug!("CHAP authentication succeeded for {:?}", name);
                auth = Auth::Done;
            }
            if transit && auth == Auth::Pending && !chap_required {
                auth = Auth::Done; // AuthMethod defaults to None
            }
        } else if auth != Auth::Done {
            if chap_required {
                warn!("login from {} skipped authentication", who(&initiator));
                fail!(0x02, 0x01);
            }
            auth = Auth::Done;
        }
        if stype == SessionType::Normal {
            match &target_name {
                None if first => fail!(0x02, 0x07),
                Some(n) if n != &target.config.iqn => {
                    warn!("login for unknown target {}", n);
                    fail!(0x02, 0x03); // not found
                }
                _ => {}
            }
            if !sent_tpgt {
                resp.push(("TargetPortalGroupTag".into(), "1".into()));
                sent_tpgt = true;
            }
            if !sent_alias {
                if let Some(alias) = &target.config.alias {
                    resp.push(("TargetAlias".into(), alias.clone()));
                }
                sent_alias = true;
            }
        }
        if csg == 1 && !sent_mrdsl {
            resp.push(("MaxRecvDataSegmentLength".into(), prefs.max_recv_data_segment_length.to_string()));
            sent_mrdsl = true;
        }

        let (resp_flags, done) = if transit {
            match (csg, nsg) {
                // Stay in the security stage until authentication is done.
                (0, 1) | (0, 3) if auth != Auth::Done => (csg << 2, false),
                (0, 1) | (0, 3) | (1, 3) => (0x80 | (csg << 2) | nsg, nsg == 3),
                _ => fail!(0x02, 0x0b), // invalid during login
            }
        } else {
            (csg << 2, false)
        };
        let tsih = if done { target.alloc_tsih() } else { 0 };
        send_login_response(
            wr,
            LoginResponse {
                req: &bhs,
                flags: resp_flags,
                stat_sn,
                cmd_sn,
                window,
                tsih,
                status_class: 0,
                status_detail: 0,
            },
            &text::encode(&resp),
        )?;
        stat_sn = stat_sn.wrapping_add(1);
        first = false;

        if done {
            params.finalize();
            return Ok(Some(LoginResult {
                session_type: stype,
                params,
                initiator: initiator.unwrap_or_default(),
                stat_sn,
                cmd_sn,
                tsih,
            }));
        }
    }
}

fn refuse<W: Write>(
    wr: &mut W,
    req: &Bhs,
    class: u8,
    detail: u8,
    stat_sn: u32,
    cmd_sn: u32,
    window: u32,
) -> io::Result<Option<LoginResult>> {
    warn!("login refused: status {:#04x}{:02x}", class, detail);
    send_login_response(
        wr,
        LoginResponse { req, flags: 0, stat_sn, cmd_sn, window, tsih: 0, status_class: class, status_detail: detail },
        &[],
    )?;
    Ok(None)
}

/// One outstanding R2T: the data sequence it asked for.
struct R2tSeq {
    ttt: u32,
    end: usize,
    next_offset: usize,
    next_data_sn: u32,
}

/// A command waiting for its Data-Out.
///
/// The data must arrive exactly in order: each sequence (the unsolicited
/// one, and one per R2T) numbers its PDUs from DataSN 0 with contiguous
/// buffer offsets. A PDU out of sequence fails the task (see `data_out`).
struct Pending {
    lun: u64,
    cdb: [u8; 16],
    edtl: usize,
    buf: Vec<u8>,
    received: usize,
    /// True while unsolicited Data-Out may still arrive. R2Ts start only
    /// after the unsolicited sequence has ended.
    unsol_open: bool,
    /// End of the unsolicited window (immediate data plus FirstBurstLength).
    unsol_end: usize,
    unsol_next_offset: usize,
    unsol_next_data_sn: u32,
    /// Offset up to which data has been sent unsolicited or requested.
    next_r2t_offset: usize,
    r2ts: Vec<R2tSeq>,
    r2tsn: u32,
    /// Set when a sequence error has doomed the task; it then only waits
    /// for its outstanding data to end before reporting this sense.
    failed: Option<Sense>,
}

/// Full feature phase, reading side.
struct Ffp {
    target: Arc<Target>,
    running: Arc<Running>,
    params: Params,
    session_type: SessionType,
    seq: Arc<Seq>,
    pool: Arc<BufPool>,
    tx: Sender<Out>,
    pending: HashMap<u32, Pending>,
    next_ttt: u32,
    /// The order number of the next command run.
    next_order: u64,
    local: SocketAddr,
    text_accum: Vec<u8>,
    /// When the PDU being handled arrived (its header was read).
    arrived: Instant,
    flow: Arc<Mutex<Flow>>,
}

fn nanos(d: Duration) -> u64 {
    d.as_nanos().min(u64::MAX as u128) as u64
}

fn protocol_error(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

impl Ffp {
    fn run<R: Read>(&mut self, rd: &mut R) -> io::Result<()> {
        loop {
            let bhs = match pdu::read_bhs(rd) {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(e),
            };
            self.arrived = Instant::now();
            pdu::skip(rd, bhs.ahs_len())?;
            let dlen = bhs.data_len();
            if dlen > self.params.target_mrdsl as usize {
                return Err(protocol_error(format!("data segment of {} bytes exceeds our limit", dlen)));
            }
            trace!("rx {:?}", bhs);
            match bhs.opcode() {
                op::SCSI_CMD => {
                    self.note_command();
                    self.scsi_cmd(&bhs, rd)?
                }
                op::DATA_OUT => self.data_out(&bhs, rd)?,
                op::NOP_OUT => self.nop_out(&bhs, rd)?,
                op::TEXT_REQ => self.text_req(&bhs, rd)?,
                op::TMF_REQ => self.tmf(&bhs, rd)?,
                op::LOGOUT_REQ => {
                    if self.logout(&bhs, rd)? {
                        return Ok(());
                    }
                }
                op::SNACK_REQ => {
                    pdu::skip_data(rd, dlen)?;
                    self.reject(reject::COMMAND_NOT_SUPPORTED, &bhs);
                }
                other => {
                    pdu::skip_data(rd, dlen)?;
                    self.reject(reject::PROTOCOL_ERROR, &bhs);
                    return Err(protocol_error(format!("unexpected opcode {:#04x}", other)));
                }
            }
        }
    }

    fn send(&self, out: Out) {
        // The writer only goes away after an I/O error; the reader will see
        // the same error on its next read.
        let _ = self.tx.send(out);
    }

    /// A SCSI command arrived. If the connection had nothing to work on,
    /// counts the pause since its last response went out.
    fn note_command(&self) {
        let w = &self.target.counters.wire;
        w.scsi_pdus.fetch_add(1, Ordering::Relaxed);
        let mut f = lock(&self.flow);
        if f.busy == 0 {
            if let Some(since) = f.idle_since.take() {
                w.idle.record(self.arrived.saturating_duration_since(since));
            }
        }
        if let Some(p) = f.ping.as_mut().filter(|p| !p.commanded) {
            p.commanded = true;
            w.ping_to_command.record(self.arrived.saturating_duration_since(p.sent));
        }
    }

    fn reject(&self, reason: u8, bhs: &Bhs) {
        debug!("rejecting {:?} with reason {:#04x}", bhs, reason);
        self.send(Out::Reject { reason, header: bhs.0 });
    }

    /// Checks the CmdSN of a request and advances ExpCmdSN for a
    /// non-immediate one. Returns false when the request must be silently
    /// ignored because its CmdSN lies outside [ExpCmdSN, MaxCmdSN]
    /// (RFC 7143, 4.2.2.1). Immediate requests are always accepted.
    fn accept_cmd_sn(&self, bhs: &Bhs) -> bool {
        if bhs.is_immediate() {
            return true;
        }
        let cmd_sn = bhs.u32_at(24);
        let exp = self.seq.exp();
        let ahead = cmd_sn.wrapping_sub(exp);
        if ahead >= self.seq.window {
            // Below ExpCmdSN (a duplicate) or above MaxCmdSN.
            debug!("ignoring {:?}: CmdSN {} outside window {}..+{}", bhs, cmd_sn, exp, self.seq.window);
            return false;
        }
        if ahead != 0 {
            // A gap cannot happen on a single connection unless the initiator
            // skipped numbers; carry on rather than stall.
            debug!("CmdSN {} while expecting {}", cmd_sn, exp);
        }
        self.seq.exp_cmd_sn.store(cmd_sn.wrapping_add(1), Ordering::Release);
        true
    }

    fn alloc_ttt(&mut self) -> u32 {
        let t = self.next_ttt;
        self.next_ttt = self.next_ttt.wrapping_add(1);
        if self.next_ttt == RESERVED_TAG {
            self.next_ttt = 1;
        }
        t
    }

    fn scsi_cmd<R: Read>(&mut self, bhs: &Bhs, rd: &mut R) -> io::Result<()> {
        let imm = bhs.data_len();
        if self.session_type == SessionType::Discovery {
            pdu::skip_data(rd, imm)?;
            self.reject(reject::PROTOCOL_ERROR, bhs);
            return Ok(());
        }
        if !self.accept_cmd_sn(bhs) {
            return pdu::skip_data(rd, imm);
        }
        let itt = bhs.itt();
        let lun = bhs.lun();
        let flags = bhs.flags();
        let (is_read, is_write, fin) = (flags & 0x40 != 0, flags & 0x20 != 0, flags & 0x80 != 0);
        let edtl = bhs.u32_at(20) as usize;
        let mut cdb = [0u8; 16];
        cdb.copy_from_slice(&bhs.0[32..48]);

        if is_read && is_write {
            pdu::skip_data(rd, imm)?;
            self.complete(itt, lun, &cdb, Vec::new(), false, 0, Some(Sense::INVALID_FIELD_IN_CDB));
            return Ok(());
        }
        if !is_write {
            if imm > 0 {
                pdu::skip_data(rd, imm)?;
            }
            self.complete(itt, lun, &cdb, Vec::new(), is_read, edtl as u32, None);
            return Ok(());
        }
        if imm > edtl {
            pdu::skip_data(rd, imm)?;
            self.reject(reject::PROTOCOL_ERROR, bhs);
            return Ok(());
        }
        if edtl > self.target.max_edtl() {
            // Larger than anything a valid command may carry.
            pdu::skip_data(rd, imm)?;
            self.reject(reject::PROTOCOL_ERROR, bhs);
            return Ok(());
        }
        if self.pending.contains_key(&itt) || self.running.tasks.lock().unwrap().running.contains_key(&itt) {
            // ITTs must be unique among the tasks in flight.
            pdu::skip_data(rd, imm)?;
            return Err(protocol_error(format!("ITT {:#x} is already in use", itt)));
        }
        let mut buf = self.pool.get(edtl);
        buf.resize(edtl, 0);
        pdu::read_data(rd, &mut buf[..imm])?;
        // Unsolicited Data-Out may follow unless the F bit says otherwise, or
        // InitialR2T forbids it, or the immediate data already used up the
        // first burst.
        let unsol_end =
            if self.params.initial_r2t { imm } else { (self.params.first_burst_length as usize).min(edtl).max(imm) };
        let unsol_open = !fin && imm < unsol_end;
        let mut p = Pending {
            lun,
            cdb,
            edtl,
            buf,
            received: imm,
            unsol_open,
            unsol_end,
            unsol_next_offset: imm,
            unsol_next_data_sn: 0,
            next_r2t_offset: imm,
            r2ts: Vec::new(),
            r2tsn: 0,
            failed: None,
        };
        if p.received == p.edtl {
            self.finish_write(itt, p);
        } else {
            self.issue_r2ts(itt, &mut p);
            self.pending.insert(itt, p);
        }
        Ok(())
    }

    /// Asks for more data, up to MaxOutstandingR2T sequences at a time, once
    /// the unsolicited data has ended.
    fn issue_r2ts(&mut self, itt: u32, p: &mut Pending) {
        if p.unsol_open || p.failed.is_some() {
            return;
        }
        while (p.r2ts.len() as u32) < self.params.max_outstanding_r2t && p.next_r2t_offset < p.edtl {
            let len = (self.params.max_burst_length as usize).min(p.edtl - p.next_r2t_offset);
            let ttt = self.alloc_ttt();
            self.send(Out::R2t {
                itt,
                lun: p.lun,
                ttt,
                r2tsn: p.r2tsn,
                offset: p.next_r2t_offset as u32,
                len: len as u32,
            });
            p.r2ts.push(R2tSeq { ttt, end: p.next_r2t_offset + len, next_offset: p.next_r2t_offset, next_data_sn: 0 });
            p.r2tsn += 1;
            p.next_r2t_offset += len;
        }
    }

    fn data_out<R: Read>(&mut self, bhs: &Bhs, rd: &mut R) -> io::Result<()> {
        let itt = bhs.itt();
        let ttt = bhs.u32_at(20);
        let data_sn = bhs.u32_at(36);
        let offset = bhs.u32_at(40) as usize;
        let len = bhs.data_len();
        let fin = bhs.flags() & 0x80 != 0;
        let Some(mut p) = self.pending.remove(&itt) else {
            // Usually a task that was just aborted.
            debug!("Data-Out for unknown task {:#x}", itt);
            return pdu::skip_data(rd, len);
        };
        let end = offset.saturating_add(len);
        let r2t = if ttt == RESERVED_TAG {
            None
        } else {
            match p.r2ts.iter().position(|r| r.ttt == ttt) {
                Some(i) => Some(i),
                None => {
                    // Nothing ties this PDU to a sequence, so there is no way
                    // to tell when the task's data ends.
                    pdu::skip_data(rd, len)?;
                    self.pool.put(p.buf);
                    return Err(protocol_error(format!(
                        "Data-Out with unknown Target Transfer Tag {:#x} for ITT {:#x}",
                        ttt, itt
                    )));
                }
            }
        };
        // A PDU out of sequence implies a lost one (RFC 7143, 7.8). Without
        // recovery R2Ts (ERL 0) the task ends with CHECK CONDITION once all
        // of its data sequences have ended (7.7, option b); the session stays.
        let fault = match r2t {
            None if !p.unsol_open || end > p.unsol_end => Some(Sense::UNEXPECTED_UNSOLICITED_DATA),
            None if data_sn != p.unsol_next_data_sn || offset != p.unsol_next_offset => {
                Some(Sense::PROTOCOL_SERVICE_CRC_ERROR)
            }
            Some(i) => {
                let r = &p.r2ts[i];
                if data_sn != r.next_data_sn || offset != r.next_offset || end > r.end || (fin && end != r.end) {
                    Some(Sense::PROTOCOL_SERVICE_CRC_ERROR)
                } else {
                    None
                }
            }
            None => None,
        };
        match fault {
            Some(sense) => {
                debug!(
                    "Data-Out out of sequence (ITT {:#x}, TTT {:#x}, DataSN {}, offset {}, length {}): failing the task",
                    itt, ttt, data_sn, offset, len
                );
                pdu::skip_data(rd, len)?;
                p.failed.get_or_insert(sense);
            }
            None if p.failed.is_some() => pdu::skip_data(rd, len)?,
            None => {
                pdu::read_data(rd, &mut p.buf[offset..end])?;
                p.received += len;
            }
        }
        // Track where each sequence stands, also for a failed task.
        match r2t {
            None if p.unsol_open => {
                p.unsol_next_offset = end;
                p.unsol_next_data_sn = data_sn.wrapping_add(1);
                if fin || (p.failed.is_none() && end == p.unsol_end) {
                    p.unsol_open = false;
                    p.next_r2t_offset = end.min(p.edtl);
                }
            }
            None => {}
            Some(i) => {
                p.r2ts[i].next_offset = end;
                p.r2ts[i].next_data_sn = data_sn.wrapping_add(1);
                if fin {
                    p.r2ts.swap_remove(i);
                }
            }
        }
        if let Some(sense) = p.failed {
            if !p.unsol_open && p.r2ts.is_empty() {
                self.pool.put(p.buf);
                self.complete(itt, p.lun, &p.cdb, Vec::new(), false, p.edtl as u32, Some(sense));
            } else {
                self.pending.insert(itt, p);
            }
        } else if p.received >= p.edtl {
            self.finish_write(itt, p);
        } else {
            self.issue_r2ts(itt, &mut p);
            self.pending.insert(itt, p);
        }
        Ok(())
    }

    fn finish_write(&mut self, itt: u32, p: Pending) {
        self.complete(itt, p.lun, &p.cdb, p.buf, false, p.edtl as u32, None);
    }

    /// Runs a command whose Data-Out (if any) is complete and queues its
    /// response. Media commands go to the worker pools (reads to their own);
    /// the rest, which only touch memory, run here.
    #[allow(clippy::too_many_arguments)]
    fn complete(
        &mut self,
        itt: u32,
        lun: u64,
        cdb: &[u8; 16],
        dout: Vec<u8>,
        is_read: bool,
        edtl: u32,
        fail: Option<Sense>,
    ) {
        // Every call ends in one SCSI response, sent by the writer or
        // dropped for an aborted task; both take the command off `busy`.
        lock(&self.flow).busy += 1;
        let ready = self.arrived;
        let order = self.next_order;
        self.next_order += 1;
        if fail.is_some() || !runs_on_pool(cdb[0]) || self.target.workers.is_none() {
            let out = execute(&self.target, &self.pool, itt, lun, cdb, &dout, is_read, edtl, fail, ready);
            self.pool.put(dout);
            self.send(out.numbered(order));
            return;
        }
        self.running.tasks.lock().unwrap().running.insert(itt, false);
        self.seq.running.fetch_add(1, Ordering::AcqRel);
        let (target, pool, running, seq, tx, cdb) =
            (self.target.clone(), self.pool.clone(), self.running.clone(), self.seq.clone(), self.tx.clone(), *cdb);
        let flow = self.flow.clone();
        let reads = reads_medium(cdb[0]);
        let workers = if reads { &self.target.readers } else { &self.target.workers };
        let workers = workers.as_ref().expect("checked above");
        let handed = Instant::now();
        workers.spawn(move || {
            let started = Instant::now();
            let out = catch_unwind(AssertUnwindSafe(|| {
                execute(&target, &pool, itt, lun, &cdb, &dout, is_read, edtl, None, ready)
            }))
            .unwrap_or_else(|_| {
                crate::error!("command {:02x?} panicked", &cdb[..10]);
                scsi_out(
                    itt,
                    lun,
                    Outcome::check(Sense::INTERNAL_TARGET_FAILURE),
                    Vec::new(),
                    is_read,
                    edtl,
                    (0, 0),
                    ready,
                )
            })
            .numbered(order);
            pool.put(dout);
            let c = &target.counters;
            let queued = nanos(started - handed);
            c.commands.fetch_add(1, Ordering::Relaxed);
            c.queued_ns.fetch_add(queued, Ordering::Relaxed);
            c.command_ns.fetch_add(nanos(handed.elapsed()), Ordering::Relaxed);
            if reads {
                c.reads.fetch_add(1, Ordering::Relaxed);
                c.read_queued_ns.fetch_add(queued, Ordering::Relaxed);
            }
            // Forget the task before its response goes out, so the initiator
            // may reuse the ITT as soon as it sees the response.
            let (aborted, ready) = {
                let mut tasks = running.tasks.lock().unwrap();
                let r = tasks.finished(itt);
                seq.running.fetch_sub(1, Ordering::AcqRel);
                r
            };
            if aborted {
                if let Out::Scsi { data, .. } = out {
                    pool.put(data);
                }
                lock(&flow).done(1, Instant::now());
                if target.config.in_order {
                    let _ = tx.send(Out::Skip { order });
                }
            } else {
                let _ = tx.send(out);
            }
            for tmf in ready {
                let _ = tx.send(tmf);
            }
        });
    }

    fn nop_out<R: Read>(&mut self, bhs: &Bhs, rd: &mut R) -> io::Result<()> {
        let mut data = vec![0u8; bhs.data_len()];
        pdu::read_data(rd, &mut data)?;
        let itt = bhs.itt();
        if itt == RESERVED_TAG {
            // The answer to a NOP-In, or a ping that wants no reply.
            let ttt = bhs.u32_at(20);
            let mut f = lock(&self.flow);
            if let Some(p) = f.ping.as_mut().filter(|p| p.ttt == ttt && !p.answered) {
                p.answered = true;
                let w = &self.target.counters.wire;
                w.ping_answer.record(self.arrived.saturating_duration_since(p.sent));
                if !p.commanded {
                    w.ping_answer_first.fetch_add(1, Ordering::Relaxed);
                }
            }
            return Ok(());
        }
        if !self.accept_cmd_sn(bhs) {
            return Ok(());
        }
        self.send(Out::NopIn { itt, lun: bhs.lun(), data });
        Ok(())
    }

    fn text_req<R: Read>(&mut self, bhs: &Bhs, rd: &mut R) -> io::Result<()> {
        let mut data = vec![0u8; bhs.data_len()];
        pdu::read_data(rd, &mut data)?;
        if !self.accept_cmd_sn(bhs) {
            return Ok(());
        }
        let itt = bhs.itt();
        self.text_accum.extend_from_slice(&data);
        if bhs.flags() & 0x40 != 0 {
            let ttt = self.alloc_ttt();
            self.send(Out::Text { itt, ttt, fin: false, data: Vec::new() });
            return Ok(());
        }
        let pairs = text::parse(&self.text_accum);
        self.text_accum.clear();
        let iqn = &self.target.config.iqn;
        let mut resp: Vec<(String, String)> = Vec::new();
        for (k, v) in pairs {
            if k == "SendTargets" {
                let wanted = v == "All" || &v == iqn || (v.is_empty() && self.session_type == SessionType::Normal);
                if wanted {
                    resp.push(("TargetName".into(), iqn.clone()));
                    let addr = match self.local {
                        SocketAddr::V4(a) => format!("{}:{},1", a.ip(), a.port()),
                        SocketAddr::V6(a) => format!("[{}]:{},1", a.ip(), a.port()),
                    };
                    resp.push(("TargetAddress".into(), addr));
                }
            } else {
                resp.push((k, "NotUnderstood".into()));
            }
        }
        self.send(Out::Text { itt, ttt: RESERVED_TAG, fin: true, data: text::encode(&resp) });
        Ok(())
    }

    fn tmf<R: Read>(&mut self, bhs: &Bhs, rd: &mut R) -> io::Result<()> {
        pdu::skip_data(rd, bhs.data_len())?;
        if !self.accept_cmd_sn(bhs) {
            return Ok(());
        }
        let function = bhs.flags() & 0x7f;
        let lun_ok = pdu::decode_lun(bhs.lun()) == Some(0);
        let itt = bhs.itt();
        // A response that waits for aborted commands is sent by the worker
        // that finishes the last of them.
        let (response, close, deferred) = match function {
            1 => match self.abort_task(bhs) {
                Some(r) => (r, false, false),
                None => (0, false, true),
            },
            // ABORT TASK SET, CLEAR TASK SET, LOGICAL UNIT RESET.
            2 | 4 | 5 if !lun_ok => (2, false, false),
            2 | 4 | 5 | 6 => (0, false, self.abort_all(itt, false)),
            // TARGET COLD RESET: like a warm reset, then the connection
            // closes after the response.
            7 => (0, true, self.abort_all(itt, true)),
            8 => (4, false, false), // task reassignment needs ErrorRecoveryLevel 2
            _ => (5, false, false), // CLEAR ACA (no ACA support) and anything unknown
        };
        if deferred {
            info!("task management function {}: response once the commands it aborted have finished", function);
        } else {
            info!("task management function {} -> response {}", function, response);
            self.send(Out::Tmf { itt, response, close });
        }
        Ok(())
    }

    /// ABORT TASK (RFC 7143, 11.5.1). Commands run to completion as they
    /// arrive, so only writes still waiting for Data-Out can be stopped; an
    /// aborted task gets no SCSI Response. Returns the response, or `None`
    /// if it waits for the task to finish.
    fn abort_task(&mut self, bhs: &Bhs) -> Option<u8> {
        let rtt = bhs.u32_at(20);
        if let Some(p) = self.pending.remove(&rtt) {
            self.pool.put(p.buf);
            return Some(0);
        }
        // Running on the pool: it cannot be stopped, but its response can be
        // dropped. Answer once it has finished.
        if self.running.tasks.lock().unwrap().abort([rtt], (bhs.itt(), 0, false)) {
            return None;
        }
        // No such task. If its CmdSN is in the window and below this
        // request's, the command never arrived: count it as received and
        // report success. Otherwise it already finished.
        let ref_cmd_sn = bhs.u32_at(32);
        let exp = self.seq.exp();
        let in_window = ref_cmd_sn.wrapping_sub(exp) < self.seq.window;
        let before_us = (ref_cmd_sn.wrapping_sub(bhs.u32_at(24)) as i32) < 0;
        if in_window && before_us {
            if ref_cmd_sn == exp {
                self.seq.exp_cmd_sn.store(exp.wrapping_add(1), Ordering::Release);
            }
            Some(0)
        } else {
            Some(1)
        }
    }

    /// Aborts every task. Returns true if the response to the request
    /// `itt` waits for commands still running.
    fn abort_all(&mut self, itt: u32, close: bool) -> bool {
        for (_, p) in self.pending.drain() {
            self.pool.put(p.buf);
        }
        let mut tasks = self.running.tasks.lock().unwrap();
        let running: Vec<u32> = tasks.running.keys().copied().collect();
        tasks.abort(running, (itt, 0, close))
    }

    /// Returns true when the logout was accepted and the connection closes.
    fn logout<R: Read>(&mut self, bhs: &Bhs, rd: &mut R) -> io::Result<bool> {
        pdu::skip_data(rd, bhs.data_len())?;
        if !self.accept_cmd_sn(bhs) {
            return Ok(false);
        }
        let reason = bhs.flags() & 0x7f;
        let response = if reason == 2 { 2 } else { 0 };
        debug!("logout, reason {}", reason);
        self.send(Out::Logout { itt: bhs.itt(), response });
        Ok(true)
    }
}

/// The media commands that only read. They run on workers of their own, so
/// that a read never waits behind writes that wait for the device (a full
/// write log holds writes for seconds).
fn reads_medium(opcode: u8) -> bool {
    matches!(
        opcode,
        0x08 | 0x28 | 0xa8 | 0x88 // READ
            | 0x2f | 0xaf | 0x8f // VERIFY
    )
}

/// Commands that may block on the device run on the worker pools.
fn runs_on_pool(opcode: u8) -> bool {
    matches!(
        opcode,
        0x08 | 0x28 | 0xa8 | 0x88 // READ
            | 0x0a | 0x2a | 0xaa | 0x8a // WRITE
            | 0x2e | 0xae | 0x8e // WRITE AND VERIFY
            | 0x2f | 0xaf | 0x8f // VERIFY
            | 0x35 | 0x91 // SYNCHRONIZE CACHE
            | 0x42 // UNMAP
    )
}

/// Executes a command and builds its response.
#[allow(clippy::too_many_arguments)]
fn execute(
    target: &Target,
    pool: &BufPool,
    itt: u32,
    lun: u64,
    cdb: &[u8; 16],
    dout: &[u8],
    is_read: bool,
    edtl: u32,
    fail: Option<Sense>,
    ready: Instant,
) -> Out {
    let lu = &target.lun;
    let mut din = if is_read { pool.get(edtl as usize) } else { Vec::new() };
    let outcome = match fail {
        Some(s) => Outcome::check(s),
        None => lu.execute(pdu::decode_lun(lun), cdb, dout, &mut din),
    };
    if outcome.status != status::GOOD {
        debug!("command {:02x?} -> status {:#04x} sense {:?}", &cdb[..10], outcome.status, outcome.sense);
    }
    // Residuals for commands that carry Data-Out.
    let mut residual = (0u8, 0u32);
    if !is_read {
        if let Some(expected) = lu.expected_data_out(cdb) {
            let edtl = edtl as usize;
            if edtl > expected {
                residual = (0x02, (edtl - expected) as u32);
            } else if edtl < expected {
                residual = (0x04, (expected - edtl) as u32);
            }
        }
    }
    scsi_out(itt, lun, outcome, din, is_read, edtl, residual, ready)
}

#[allow(clippy::too_many_arguments)]
fn scsi_out(
    itt: u32,
    lun: u64,
    outcome: Outcome,
    data: Vec<u8>,
    is_read: bool,
    edtl: u32,
    residual: (u8, u32),
    ready: Instant,
) -> Out {
    let times = Times { ready, queued: Instant::now(), order: 0 };
    Out::Scsi { itt, lun, status: outcome.status, sense: outcome.sense, data, is_read, edtl, residual, times }
}

/// Full feature phase, writing side.
struct Writer {
    w: BufWriter<TcpStream>,
    stat_sn: u32,
    seq: Arc<Seq>,
    mrdsl: usize,
    max_burst: usize,
    pool: Arc<BufPool>,
    target: Arc<Target>,
    flow: Arc<Mutex<Flow>>,
    /// The number of the last ping sent.
    pings: u32,
    /// When the last send call ended (for `send_gap`).
    last_send: Option<Instant>,
    /// Messages written into the buffer since the last send call.
    written: usize,
    /// With `in_order`: the order number of the next response to send, and
    /// the responses that finished before it.
    next_order: u64,
    held: BTreeMap<u64, Out>,
}

impl Writer {
    fn run(mut self, rx: Receiver<Out>) -> io::Result<()> {
        let r = self.pump(&rx);
        if r.is_err() {
            let _ = self.w.get_ref().shutdown(Shutdown::Both);
        }
        r
    }

    fn pump(&mut self, rx: &Receiver<Out>) -> io::Result<()> {
        // When each SCSI response of the batch being sent was ready to run.
        let mut ready: Vec<Instant> = Vec::new();
        while let Some(msg) = self.next(rx)? {
            let start = Instant::now();
            self.written = 0;
            let mut close = self.take(msg, &mut ready)?;
            if !close && !self.target.config.send_each {
                close = self.gather(rx, &mut ready, start)?;
            }
            if self.written > 0 {
                self.w.flush()?;
                let now = Instant::now();
                self.last_send = Some(now);
                let wire = &self.target.counters.wire;
                wire.send.record(now - start);
                if !ready.is_empty() {
                    let n = ready.len() as u32;
                    for r in ready.drain(..) {
                        wire.turnaround.record(now.saturating_duration_since(r));
                    }
                    lock(&self.flow).done(n, now);
                }
            }
            if close {
                let _ = self.w.get_ref().shutdown(Shutdown::Write);
                return Ok(());
            }
        }
        Ok(())
    }

    /// Adds to the batch being sent the messages that are ready. With
    /// `coalesce`, also waits for the responses of the commands still
    /// running, up to that long; with `send_gap`, until that long after
    /// the last send call. Both wait spinning: the waits are microseconds,
    /// shorter than the system's timers. Returns true when the connection
    /// should close.
    fn gather(&mut self, rx: &Receiver<Out>, ready: &mut Vec<Instant>, start: Instant) -> io::Result<bool> {
        let (coalesce, gap) = (self.target.config.coalesce, self.target.config.send_gap);
        let gap_until = match (gap, self.last_send) {
            (Some(g), Some(last)) => last + g,
            _ => start,
        };
        let wait_for = match coalesce {
            Some(c) => {
                let busy = lock(&self.flow).busy as usize;
                (busy > ready.len()).then_some((start + c, busy))
            }
            None => None,
        };
        loop {
            match rx.try_recv() {
                Ok(m) => {
                    if self.take(m, ready)? {
                        return Ok(true);
                    }
                    continue;
                }
                Err(TryRecvError::Disconnected) => return Ok(false),
                Err(TryRecvError::Empty) => {}
            }
            let now = Instant::now();
            let gathered = match wait_for {
                Some((until, n)) => ready.len() >= n || now >= until,
                None => true,
            };
            if now >= gap_until && gathered {
                return Ok(false);
            }
            std::hint::spin_loop();
        }
    }

    /// Takes a message from the reader or a worker into the batch. With
    /// `in_order`, a SCSI response waits until those of the commands run
    /// before it have gone (or were dropped), and then goes with every
    /// waiting response that may follow it.
    fn take(&mut self, msg: Out, ready: &mut Vec<Instant>) -> io::Result<bool> {
        if !self.target.config.in_order {
            return self.send_timed(msg, ready);
        }
        let order = match &msg {
            Out::Scsi { times, .. } => times.order,
            Out::Skip { order } => *order,
            _ => return self.send_timed(msg, ready),
        };
        if order > self.next_order {
            self.held.insert(order, msg);
            return Ok(false);
        }
        // Below next_order cannot happen; send it rather than hold it forever.
        let close = self.send_timed(msg, ready)?;
        self.next_order = self.next_order.max(order + 1);
        while let Some(m) = self.held.remove(&self.next_order) {
            self.send_timed(m, ready)?;
            self.next_order += 1;
        }
        Ok(close)
    }

    /// Waits for the next message, pinging the initiator when a pause
    /// grows long enough (`TargetConfig::idle_ping`). `None` once the
    /// reader has gone.
    fn next(&mut self, rx: &Receiver<Out>) -> io::Result<Option<Out>> {
        let Some(after) = self.target.config.idle_ping else {
            return Ok(rx.recv().ok());
        };
        loop {
            let due = lock(&self.flow).ping_due(after);
            let Some(due) = due else {
                return Ok(rx.recv().ok());
            };
            match rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(m) => return Ok(Some(m)),
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
                Err(RecvTimeoutError::Timeout) => self.ping(after)?,
            }
        }
    }

    /// Sends the current pause's ping if it is due: a NOP-In with a target
    /// transfer tag, which the initiator answers with a NOP-Out. It does
    /// not advance StatSN (RFC 7143, 11.19).
    fn ping(&mut self, after: Duration) -> io::Result<()> {
        let ttt = {
            let mut f = lock(&self.flow);
            match f.ping_due(after) {
                Some(due) if Instant::now() >= due => {}
                _ => return Ok(()),
            }
            self.pings = self.pings.wrapping_add(1);
            let mut ttt = PING_TTT | (self.pings & !PING_TTT);
            if ttt == RESERVED_TAG {
                self.pings = self.pings.wrapping_add(1);
                ttt = PING_TTT | (self.pings & !PING_TTT);
            }
            f.pinged = true;
            f.ping = Some(Ping { ttt, sent: Instant::now(), answered: false, commanded: false });
            ttt
        };
        let mut h = self.header(op::NOP_IN, 0x80, RESERVED_TAG, false);
        h.set_u32(20, ttt);
        pdu::write_pdu(&mut self.w, &h, &[])?;
        self.w.flush()?;
        self.target.counters.wire.pings.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Sends one message, timing how long a SCSI response waited for the
    /// writer.
    fn send_timed(&mut self, msg: Out, ready: &mut Vec<Instant>) -> io::Result<bool> {
        if let Out::Scsi { times, .. } = &msg {
            self.target.counters.wire.writer_wait.record(times.queued.elapsed());
            ready.push(times.ready);
        }
        self.send(msg)
    }

    fn next_stat_sn(&mut self) -> u32 {
        let s = self.stat_sn;
        self.stat_sn = self.stat_sn.wrapping_add(1);
        s
    }

    fn header(&mut self, opcode: u8, flags: u8, itt: u32, advance: bool) -> Bhs {
        let mut h = Bhs::new(opcode);
        h.set_flags(flags);
        h.set_itt(itt);
        let sn = if advance { self.next_stat_sn() } else { self.stat_sn };
        h.set_u32(24, sn);
        h.set_u32(28, self.seq.exp());
        h.set_u32(32, self.seq.max());
        h
    }

    /// Sends one message. Returns true when the connection should close.
    fn send(&mut self, msg: Out) -> io::Result<bool> {
        if !matches!(msg, Out::Skip { .. }) {
            self.written += 1;
        }
        match msg {
            Out::Skip { .. } => {}
            Out::Scsi { itt, lun, status, sense, data, is_read, edtl, residual, times: _ } => {
                self.scsi(itt, lun, status, sense, data, is_read, edtl, residual)?;
            }
            Out::R2t { itt, lun, ttt, r2tsn, offset, len } => {
                let mut h = self.header(op::R2T, 0x80, itt, false);
                h.set_lun(lun);
                h.set_u32(20, ttt);
                h.set_u32(36, r2tsn);
                h.set_u32(40, offset);
                h.set_u32(44, len);
                pdu::write_pdu(&mut self.w, &h, &[])?;
            }
            Out::NopIn { itt, lun, data } => {
                let mut h = self.header(op::NOP_IN, 0x80, itt, true);
                h.set_lun(lun);
                h.set_u32(20, RESERVED_TAG);
                let n = data.len().min(self.mrdsl);
                h.set_data_len(n);
                pdu::write_pdu(&mut self.w, &h, &data[..n])?;
            }
            Out::Tmf { itt, response, close } => {
                let mut h = self.header(op::TMF_RSP, 0x80, itt, true);
                h.set_u8(2, response);
                pdu::write_pdu(&mut self.w, &h, &[])?;
                return Ok(close);
            }
            Out::Text { itt, ttt, fin, data } => {
                let mut h = self.header(op::TEXT_RSP, if fin { 0x80 } else { 0 }, itt, true);
                h.set_u32(20, ttt);
                h.set_data_len(data.len());
                pdu::write_pdu(&mut self.w, &h, &data)?;
            }
            Out::Logout { itt, response } => {
                let mut h = self.header(op::LOGOUT_RSP, 0x80, itt, true);
                h.set_u8(2, response);
                pdu::write_pdu(&mut self.w, &h, &[])?;
                return Ok(true);
            }
            Out::Reject { reason, header } => {
                let mut h = self.header(op::REJECT, 0x80, RESERVED_TAG, true);
                h.set_u8(2, reason);
                h.set_data_len(header.len());
                pdu::write_pdu(&mut self.w, &h, &header)?;
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn scsi(
        &mut self,
        itt: u32,
        lun: u64,
        status: u8,
        sense: Option<Sense>,
        data: Vec<u8>,
        is_read: bool,
        edtl: u32,
        residual: (u8, u32),
    ) -> io::Result<()> {
        let (mut res_flags, mut res_count) = residual;
        let mut send_len = 0usize;
        if is_read {
            let have = data.len() as u64;
            let want = edtl as u64;
            if status != status::GOOD {
                if want > 0 {
                    res_flags = 0x02;
                    res_count = want as u32;
                }
            } else if have < want {
                res_flags = 0x02;
                res_count = (want - have) as u32;
                send_len = have as usize;
            } else if have > want {
                res_flags = 0x04;
                res_count = (have - want) as u32;
                send_len = want as usize;
            } else {
                res_flags = 0;
                res_count = 0;
                send_len = have as usize;
            }
        }

        if status == status::GOOD && send_len > 0 {
            // Data-In PDUs; the last one carries the status.
            let mut offset = 0usize;
            let mut data_sn = 0u32;
            let mut burst_left = self.max_burst;
            while offset < send_len {
                let chunk = self.mrdsl.min(send_len - offset).min(burst_left);
                let last = offset + chunk == send_len;
                let end_of_burst = last || chunk == burst_left;
                let mut flags = 0u8;
                if end_of_burst {
                    flags |= 0x80;
                }
                if last {
                    flags |= 0x01 | res_flags;
                }
                let mut h = self.header(op::DATA_IN, flags, itt, last);
                if !last {
                    h.set_u32(24, 0);
                }
                h.set_lun(lun);
                h.set_u32(20, RESERVED_TAG);
                if last {
                    h.set_u8(3, status);
                    h.set_u32(44, res_count);
                }
                h.set_u32(36, data_sn);
                h.set_u32(40, offset as u32);
                h.set_data_len(chunk);
                pdu::write_pdu(&mut self.w, &h, &data[offset..offset + chunk])?;
                data_sn += 1;
                offset += chunk;
                burst_left -= chunk;
                if burst_left == 0 {
                    burst_left = self.max_burst;
                }
            }
            self.pool.put(data);
            return Ok(());
        }
        self.pool.put(data);

        let mut h = self.header(op::SCSI_RSP, 0x80 | res_flags, itt, true);
        h.set_u8(2, 0x00); // command completed at target
        h.set_u8(3, status);
        h.set_u32(44, res_count);
        let mut body = Vec::new();
        if let Some(s) = sense {
            let sb = s.fixed();
            body.extend_from_slice(&(sb.len() as u16).to_be_bytes());
            body.extend_from_slice(&sb);
        }
        h.set_data_len(body.len());
        pdu::write_pdu(&mut self.w, &h, &body)
    }
}

/// The initiator's name for log messages.
fn who(initiator: &Option<String>) -> &str {
    initiator.as_deref().unwrap_or("an initiator that sent no name")
}
