//! One iSCSI session with one connection (RFC 7143), ErrorRecoveryLevel 0.
//!
//! Login runs on the caller's thread. After it, three threads serve the
//! connection: a reader takes every PDU the target sends (Data-In, SCSI
//! Response, R2T, NOP-In, Async Message, Reject, Logout Response); a sender
//! writes every PDU in the order commands were numbered, so that the reader
//! never blocks on a write and CmdSN order always matches wire order; and a
//! watchdog pings the target when commands wait on a quiet connection.
//!
//! Commands run from any number of threads at once, within the command
//! window the target grants. The connection ends (and every waiting command
//! fails) when the target closes it, a PDU makes no sense, the target asks
//! for a logout or drops the connection, a ping goes unanswered for
//! `ping_timeout`, or a command for `command_timeout`.

use iscsi_target::pdu::{self, op, Bhs, PduReader, RESERVED_TAG};
use iscsi_target::{chap, text};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// What to log in to, as whom, and how long to wait for things.
#[derive(Clone)]
pub struct LoginOptions {
    /// `host`, `host:port`, `[v6]:port` or a bare IPv6 address; the port
    /// defaults to 3260.
    pub portal: String,
    pub target: String,
    /// Our iSCSI name. A target that admits only known initiators answers
    /// "target not found" or "authorization failure" to any other.
    pub initiator: String,
    /// The initiator session ID. A login with the ISID of a live session of
    /// the same initiator name reinstates it: the target ends the old one.
    pub isid: [u8; 6],
    /// One-way CHAP: our CHAP name and the target's secret for it.
    pub chap: Option<(String, Vec<u8>)>,
    pub lun: u16,
    /// Our MaxRecvDataSegmentLength: the largest Data-In segment we take.
    pub max_recv: u32,
    pub max_burst: u32,
    pub first_burst: u32,
    /// Limit for the TCP connect and for each login exchange.
    pub login_timeout: Duration,
    /// A command with no answer for this long ends the connection.
    pub command_timeout: Duration,
    /// Commands that have waited this long on a connection that brought
    /// nothing in make the watchdog ping the target...
    pub ping_after: Duration,
    /// ...and a ping with no answer for this long ends the connection.
    pub ping_timeout: Duration,
}

impl fmt::Debug for LoginOptions {
    // By hand, so that the CHAP secret never reaches a log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginOptions")
            .field("portal", &self.portal)
            .field("target", &self.target)
            .field("initiator", &self.initiator)
            .field("isid", &format_isid(&self.isid))
            .field("chap_user", &self.chap.as_ref().map(|c| &c.0))
            .field("lun", &self.lun)
            .finish_non_exhaustive()
    }
}

impl LoginOptions {
    /// Options with a random ISID and the usual limits: 256 KiB Data-In
    /// segments, 1 MiB bursts, 10 s to log in, 90 s per command, a ping
    /// after 5 quiet seconds that must be answered within 10.
    pub fn new(portal: impl Into<String>, target: impl Into<String>, initiator: impl Into<String>) -> LoginOptions {
        LoginOptions {
            portal: portal.into(),
            target: target.into(),
            initiator: initiator.into(),
            isid: random_isid(),
            chap: None,
            lun: 0,
            max_recv: 256 << 10,
            max_burst: 1 << 20,
            first_burst: 256 << 10,
            login_timeout: Duration::from_secs(10),
            command_timeout: Duration::from_secs(90),
            ping_after: Duration::from_secs(5),
            ping_timeout: Duration::from_secs(10),
        }
    }
}

/// A random-format ISID (RFC 7143, 10.12.5, type 10b): 24 random bits and a
/// 16-bit qualifier, here random too.
pub fn random_isid() -> [u8; 6] {
    let mut r = [0u8; 5];
    let _ = iscsi_target::random::fill(&mut r);
    isid_from_seed(&r)
}

/// The random-format ISID made from the first five bytes of `seed`, such as
/// a random ID the caller keeps for the life of its volume, so that every
/// login of that caller reinstates its previous session.
pub fn isid_from_seed(seed: &[u8]) -> [u8; 6] {
    let mut isid = [0x80u8, 0, 0, 0, 0, 0];
    for (i, b) in seed.iter().take(5).enumerate() {
        isid[i + 1] = *b;
    }
    isid
}

fn format_isid(isid: &[u8; 6]) -> String {
    isid.iter().map(|b| format!("{b:02x}")).collect()
}

/// The operational values the login settled on.
#[derive(Clone, Debug, Default)]
pub struct Negotiated {
    pub tsih: u16,
    /// "CHAP" or "None".
    pub auth: String,
    /// The target's MaxRecvDataSegmentLength: our largest data segment.
    pub target_max_recv: u32,
    pub first_burst: u32,
    pub max_burst: u32,
    pub immediate_data: bool,
    pub initial_r2t: bool,
    pub max_outstanding_r2t: u32,
    pub target_alias: Option<String>,
    /// Every key the target sent, in order (no secrets: CHAP_C and CHAP_I
    /// are a challenge).
    pub target_keys: Vec<(String, String)>,
    pub login_time: Duration,
    /// MaxCmdSN - ExpCmdSN + 1 after login: commands we may have in flight.
    /// The target widens it as commands complete.
    pub cmd_window: u32,
}

#[derive(Debug)]
pub enum LoginError {
    /// Connecting, or a login exchange, failed or timed out.
    Io(io::Error),
    /// The target answered with a non-zero status class (RFC 7143, 11.13.5).
    Refused {
        class: u8,
        detail: u8,
    },
    Protocol(String),
}

impl LoginError {
    /// Whether trying again later may work: the network or the target was
    /// not ready, as opposed to a setting that is wrong.
    pub fn is_transient(&self) -> bool {
        match self {
            LoginError::Io(_) => true,
            LoginError::Refused { class, .. } => *class == 3 || *class == 1,
            LoginError::Protocol(_) => false,
        }
    }
}

impl fmt::Display for LoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoginError::Io(e) => write!(f, "{e}"),
            LoginError::Refused { class, detail } => write!(
                f,
                "the target refused the login: {} (status {class:#04x}{detail:02x})",
                login_status(*class, *detail)
            ),
            LoginError::Protocol(m) => write!(f, "login protocol error: {m}"),
        }
    }
}

impl std::error::Error for LoginError {}

impl From<io::Error> for LoginError {
    fn from(e: io::Error) -> Self {
        LoginError::Io(e)
    }
}

/// The meaning of a login status (RFC 7143, 11.13.5).
pub fn login_status(class: u8, detail: u8) -> &'static str {
    match (class, detail) {
        (1, 1) => "target moved temporarily",
        (1, 2) => "target moved permanently",
        (2, 0) => "initiator error",
        (2, 1) => "authentication failure",
        (2, 2) => "authorization failure (this initiator name may not use the target)",
        (2, 3) => "target not found (or this initiator name is not on its list)",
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
    /// Bytes the target did not transfer (underflow, positive) or could not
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

/// Why a command has no completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandError {
    /// The connection ended before the answer came: the command may or may
    /// not have run. Log in again with the same ISID to be sure it is over.
    Closed(String),
    /// No answer within the command timeout; the connection was ended.
    TimedOut(Duration),
    /// The target rejected the PDU (RFC 7143, 11.17.1 reason code).
    Rejected(u8),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::Closed(why) => write!(f, "{why}"),
            CommandError::TimedOut(d) => write!(f, "no answer within {} s; the connection was ended", d.as_secs()),
            CommandError::Rejected(r) => write!(f, "the target rejected the request (reason {r:#04x})"),
        }
    }
}

impl std::error::Error for CommandError {}

/// An Async Message from the target (RFC 7143, 11.9).
#[derive(Clone, Debug)]
pub struct AsyncEvent {
    pub event: u8,
    pub params: [u16; 3],
}

impl AsyncEvent {
    pub fn describe(&self) -> String {
        let what = match self.event {
            0 => "SCSI asynchronous event",
            1 => "the target asks for a logout",
            2 => "the target will drop this connection",
            3 => "the target will drop every connection of the session",
            4 => "the target asks for a renegotiation",
            _ => "vendor-specific event",
        };
        format!("{what} (event {}, parameters {:?})", self.event, self.params)
    }
}

/// Counters a caller or a test can read.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub commands: u64,
    pub r2ts: u64,
    pub data_out_pdus: u64,
    /// NOP-Ins the target sent unasked (its keep-alive pings).
    pub target_pings: u64,
    /// Pings the watchdog sent.
    pub pings: u64,
    pub async_events: Vec<AsyncEvent>,
    pub rejects: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Command,
    /// A NOP-Out ping, or a logout: does not count as a waiting command.
    Control,
}

struct Task {
    kind: Kind,
    /// Read buffer, filled by Data-In.
    buf: Mutex<Vec<u8>>,
    write: Option<Arc<Vec<u8>>>,
    done: Mutex<Option<Result<Completion, CommandError>>>,
    cv: Condvar,
}

impl Task {
    fn new(kind: Kind, read_len: usize, write: Option<Arc<Vec<u8>>>) -> Arc<Task> {
        Arc::new(Task { kind, buf: Mutex::new(vec![0u8; read_len]), write, done: Mutex::new(None), cv: Condvar::new() })
    }

    fn finish(&self, r: Result<Completion, CommandError>) {
        let mut d = lock(&self.done);
        if d.is_none() {
            *d = Some(r);
            self.cv.notify_all();
        }
    }

    /// The result, or `None` after `timeout`.
    fn wait(&self, timeout: Duration) -> Option<Result<Completion, CommandError>> {
        let deadline = Instant::now() + timeout;
        let mut d = lock(&self.done);
        loop {
            if let Some(r) = d.take() {
                return Some(r);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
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
    /// Tasks of kind `Command` in `tasks`.
    commands: usize,
    /// When `commands` last went from 0 to 1.
    busy_since: Instant,
    /// The watchdog's ping that has not been answered yet.
    ping: Option<(u32, Instant)>,
    closed: Option<String>,
}

impl State {
    fn new_itt(&mut self) -> u32 {
        let mut itt = self.next_itt;
        while itt == RESERVED_TAG || self.tasks.contains_key(&itt) {
            itt = itt.wrapping_add(1);
        }
        self.next_itt = itt.wrapping_add(1);
        itt
    }

    fn insert(&mut self, itt: u32, t: Arc<Task>) {
        if t.kind == Kind::Command {
            if self.commands == 0 {
                self.busy_since = Instant::now();
            }
            self.commands += 1;
        }
        self.tasks.insert(itt, t);
    }

    fn remove(&mut self, itt: u32) -> Option<Arc<Task>> {
        let t = self.tasks.remove(&itt)?;
        if t.kind == Kind::Command {
            self.commands -= 1;
        }
        Some(t)
    }
}

#[allow(clippy::enum_variant_names)]
enum Out {
    Cmd { bhs: Bhs, data: Option<Arc<Vec<u8>>>, imm: usize },
    DataOut { itt: u32, ttt: u32, lun: u64, off: usize, len: usize, data: Arc<Vec<u8>> },
    Pdu { bhs: Bhs, data: Vec<u8> },
}

struct Timing {
    command: Duration,
    ping_after: Duration,
    ping_timeout: Duration,
}

struct Inner {
    stream: TcpStream,
    lun: u64,
    neg: Negotiated,
    timing: Timing,
    started: Instant,
    state: Mutex<State>,
    /// Signalled when the command window opens and when the connection
    /// ends (which the watchdog waits for).
    window: Condvar,
    exp_stat_sn: AtomicU32,
    out: Mutex<Option<mpsc::Sender<Out>>>,
    /// When the last PDU came in, in ms since `started`.
    last_rx_ms: AtomicU64,
    commands: AtomicU64,
    r2ts: AtomicU64,
    data_out_pdus: AtomicU64,
    target_pings: AtomicU64,
    pings: AtomicU64,
    rejects: AtomicU64,
    events: Mutex<Vec<AsyncEvent>>,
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
        // Only the reader thread raises it.
        let cur = self.exp_stat_sn.load(Relaxed);
        if sn_lt(cur, v) {
            self.exp_stat_sn.store(v, Relaxed);
        }
    }

    fn task(&self, itt: u32) -> Option<Arc<Task>> {
        lock(&self.state).tasks.get(&itt).cloned()
    }

    fn complete(&self, itt: u32, r: Result<Completion, CommandError>) {
        let t = lock(&self.state).remove(itt);
        if let Some(t) = t {
            t.finish(r);
        }
    }

    fn send(&self, o: Out) -> Result<(), CommandError> {
        match lock(&self.out).as_ref() {
            Some(tx) => tx.send(o).map_err(|_| self.closed_error()),
            None => Err(self.closed_error()),
        }
    }

    fn closed_error(&self) -> CommandError {
        CommandError::Closed(lock(&self.state).closed.clone().unwrap_or_else(|| "the connection is closed".into()))
    }

    /// Ends the connection: every waiting command fails with `why`. Only the
    /// first reason is kept.
    fn close(&self, why: String) {
        let tasks: Vec<Arc<Task>> = {
            let mut st = lock(&self.state);
            if st.closed.is_none() {
                st.closed = Some(why);
            }
            self.window.notify_all();
            st.commands = 0;
            st.ping = None;
            st.tasks.drain().map(|(_, t)| t).collect()
        };
        let why = self.closed_error();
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

    fn ms_since_start(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// A NOP-Out ping (immediate, so it uses no CmdSN), for task `itt`.
    fn ping_pdu(&self, itt: u32, cmd_sn: u32) -> Out {
        let mut b = self.header(op::NOP_OUT, itt);
        b.0[0] |= 0x40;
        b.set_flags(0x80);
        b.set_u32(20, RESERVED_TAG);
        b.set_u32(24, cmd_sn);
        Out::Pdu { bhs: b, data: Vec::new() }
    }
}

/// A logged-in session. Dropping it ends the connection, with a logout if
/// [`Session::logout_on_drop`] asked for one.
pub struct Session {
    inner: Arc<Inner>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    neg: Negotiated,
    isid: [u8; 6],
    portal: String,
    /// How long a logout at drop may take, in ms; 0: no logout.
    logout_ms: AtomicU64,
}

/// The 8-byte LUN field for a LUN below 16384 (SAM peripheral or flat
/// addressing).
pub(crate) fn lun_field(lun: u16) -> u64 {
    if lun < 256 {
        (lun as u64) << 48
    } else {
        ((0x4000 | lun as u64) & 0x7fff) << 48
    }
}

/// `host:port`, with port 3260 when none is given.
pub(crate) fn with_port(p: &str) -> String {
    if p.starts_with('[') {
        if p.contains("]:") {
            p.to_string()
        } else {
            format!("{p}:3260")
        }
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

/// The answer to a key the target offers on its own during the operational
/// stage: accept it (the first choice of a list, or None if it is one),
/// unless it answers one of `ours`, or is a refusal.
fn answer_offer(ours: &[(String, String)], k: &str, v: &str) -> Option<(String, String)> {
    let offered_by_us = ours.iter().any(|(ok, _)| ok == k);
    let special = matches!(v, "Reject" | "Irrelevant" | "NotUnderstood");
    if offered_by_us || special {
        return None;
    }
    let answer = if v.contains(',') {
        if v.split(',').any(|x| x == "None") {
            "None".to_string()
        } else {
            v.split(',').next().unwrap_or("").to_string()
        }
    } else {
        v.to_string()
    };
    Some((k.to_string(), answer))
}

/// A target that a portal offers, as a discovery session's SendTargets
/// answer names it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredTarget {
    pub name: String,
    /// Where the target says it can be reached: `address:port`, an IPv6
    /// address in brackets, without the portal group tag. Often addresses
    /// of the NAS that this computer cannot reach; the portal that was
    /// asked works.
    pub addresses: Vec<String>,
}

/// Asks the portal in `o` which targets it offers (RFC 7143, 4.3): a
/// discovery session with `o`'s initiator name and CHAP (`o.target` is not
/// used), one `SendTargets=All`, then a logout.
pub fn discover(o: &LoginOptions) -> Result<Vec<DiscoveredTarget>, LoginError> {
    let mut s = connect(&o.portal, o.login_timeout)?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(o.login_timeout))?;
    s.set_write_timeout(Some(o.login_timeout))?;
    let mut l = Login { s: &mut s, isid: o.isid, cmd_sn: 1, exp_stat_sn: 0, exp_cmd_sn: 1, max_cmd_sn: 1, tsih: 0 };
    let mut neg = Negotiated::default();
    l.security(o, None, &mut neg)?;

    // Operational stage: only the keys a discovery session uses.
    let ours: Vec<(String, String)> = vec![
        ("HeaderDigest".into(), "None".into()),
        ("DataDigest".into(), "None".into()),
        ("MaxRecvDataSegmentLength".into(), o.max_recv.to_string()),
    ];
    let mut send = ours.clone();
    let mut rounds = 0;
    loop {
        rounds += 1;
        if rounds > 6 {
            return Err(LoginError::Protocol("operational negotiation did not finish".into()));
        }
        let (f, got) = l.exchange(1, 3, true, &send)?;
        send = Vec::new();
        for (k, v) in &got {
            match k.as_str() {
                "HeaderDigest" | "DataDigest" if v != "None" => {
                    return Err(LoginError::Protocol(format!("the target insists on {k} {v}")))
                }
                "HeaderDigest" | "DataDigest" | "MaxRecvDataSegmentLength" => {}
                _ => send.extend(answer_offer(&ours, k, v)),
            }
        }
        if f & 0x80 != 0 && f & 3 == 3 {
            break;
        }
    }
    l.cmd_sn = l.exp_cmd_sn;
    let keys = l.text(&[("SendTargets".to_string(), "All".to_string())])?;
    l.logout();
    Ok(parse_send_targets(&keys))
}

/// The targets in a SendTargets answer: each `TargetName` with the
/// `TargetAddress` keys that follow it.
fn parse_send_targets(keys: &[(String, String)]) -> Vec<DiscoveredTarget> {
    let mut out: Vec<DiscoveredTarget> = Vec::new();
    for (k, v) in keys {
        match k.as_str() {
            "TargetName" => out.push(DiscoveredTarget { name: v.clone(), addresses: Vec::new() }),
            "TargetAddress" => {
                if let Some(t) = out.last_mut() {
                    // `address[:port][,tag]`; an IPv6 address is in brackets.
                    let address = match v.rfind(',') {
                        Some(i) if !v[i..].contains(']') => &v[..i],
                        _ => v.as_str(),
                    };
                    if !address.is_empty() {
                        t.addresses.push(with_port(address));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Connects to the first address of `portal` that answers.
fn connect(portal: &str, timeout: Duration) -> Result<TcpStream, LoginError> {
    let addr_text = with_port(portal);
    let addrs: Vec<_> = addr_text.to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(LoginError::Protocol(format!("{addr_text} has no address")));
    }
    let mut last = None;
    for a in addrs {
        match TcpStream::connect_timeout(&a, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(io::Error::new(e.kind(), format!("cannot connect to {a}: {e}"))),
        }
    }
    Err(LoginError::Io(last.expect("at least one address was tried")))
}

impl Session {
    /// Connects and logs in: security stage (CHAP or none), then the
    /// operational stage, then full feature phase.
    pub fn login(o: &LoginOptions) -> Result<Session, LoginError> {
        let started = Instant::now();
        let mut s = connect(&o.portal, o.login_timeout)?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(o.login_timeout))?;
        s.set_write_timeout(Some(o.login_timeout))?;

        let mut l = Login { s: &mut s, isid: o.isid, cmd_sn: 1, exp_stat_sn: 0, exp_cmd_sn: 1, max_cmd_sn: 1, tsih: 0 };
        let mut neg = Negotiated::default();

        l.security(o, Some(&o.target), &mut neg)?;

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
        // RFC 7143 defaults, for keys the target leaves out. Declarative
        // keys (MaxRecvDataSegmentLength) keep the default if not sent.
        neg.target_max_recv = 8192;
        neg.first_burst = o.first_burst.min(65536);
        neg.max_burst = o.max_burst.min(262_144);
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
                    "MaxRecvDataSegmentLength" => neg.target_max_recv = num().unwrap_or(8192).clamp(512, 16_777_215),
                    // Negotiated as the smaller of both offers.
                    "FirstBurstLength" => neg.first_burst = num().map_or(neg.first_burst, |n| n.min(o.first_burst)),
                    "MaxBurstLength" => neg.max_burst = num().map_or(neg.max_burst, |n| n.min(o.max_burst)),
                    "MaxOutstandingR2T" => neg.max_outstanding_r2t = num().unwrap_or(1).max(1),
                    "ImmediateData" => neg.immediate_data = v == "Yes",
                    "InitialR2T" => neg.initial_r2t = v != "No",
                    "HeaderDigest" | "DataDigest" if v != "None" => {
                        return Err(LoginError::Protocol(format!("the target insists on {k} {v}")))
                    }
                    "ErrorRecoveryLevel" if v != "0" => {
                        return Err(LoginError::Protocol(format!("the target insists on ErrorRecoveryLevel {v}")))
                    }
                    "TargetAlias" => neg.target_alias = Some(v.clone()),
                    "TargetAddress" | "TargetPortalGroupTag" | "TargetName" => {}
                    _ => send.extend(answer_offer(&ours, k, v)),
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

        // Full feature phase: the reader blocks for as long as it takes; a
        // write that cannot go out for a minute means the target is gone.
        s.set_read_timeout(None)?;
        s.set_write_timeout(Some(o.command_timeout.max(Duration::from_secs(10))))?;
        let (tx, rx) = mpsc::channel();
        let inner = Arc::new(Inner {
            stream: s.try_clone()?,
            lun: lun_field(o.lun),
            neg: neg.clone(),
            timing: Timing { command: o.command_timeout, ping_after: o.ping_after, ping_timeout: o.ping_timeout },
            started: Instant::now(),
            state: Mutex::new(State {
                cmd_sn,
                exp_cmd_sn,
                max_cmd_sn,
                next_itt: 1,
                tasks: HashMap::new(),
                commands: 0,
                busy_since: Instant::now(),
                ping: None,
                closed: None,
            }),
            window: Condvar::new(),
            exp_stat_sn: AtomicU32::new(exp_stat_sn),
            out: Mutex::new(Some(tx)),
            last_rx_ms: AtomicU64::new(0),
            commands: AtomicU64::new(0),
            r2ts: AtomicU64::new(0),
            data_out_pdus: AtomicU64::new(0),
            target_pings: AtomicU64::new(0),
            pings: AtomicU64::new(0),
            rejects: AtomicU64::new(0),
            events: Mutex::new(Vec::new()),
        });
        let mut threads = Vec::new();
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| thread::Builder::new().name(name.into()).spawn(f);
        {
            let inner = inner.clone();
            let r = PduReader::new(s.try_clone()?, 256 * 1024);
            threads.push(spawn("iscsi-rx", Box::new(move || reader(inner, r)))?);
        }
        {
            let inner = inner.clone();
            threads.push(spawn("iscsi-tx", Box::new(move || sender(inner, s, rx)))?);
        }
        {
            let inner = inner.clone();
            threads.push(spawn("iscsi-watchdog", Box::new(move || watchdog(inner)))?);
        }
        Ok(Session {
            inner,
            threads: Mutex::new(threads),
            neg,
            isid: o.isid,
            portal: with_port(&o.portal),
            logout_ms: AtomicU64::new(0),
        })
    }

    pub fn negotiated(&self) -> &Negotiated {
        &self.neg
    }

    pub fn isid(&self) -> [u8; 6] {
        self.isid
    }

    /// The portal as `host:port`.
    pub fn portal(&self) -> &str {
        &self.portal
    }

    /// Runs one SCSI command and waits for its end, at most the command
    /// timeout; past it the connection is ended.
    pub fn command(&self, cdb: &[u8], dir: Dir) -> Result<Completion, CommandError> {
        assert!(cdb.len() <= 16, "CDBs longer than 16 bytes need an AHS");
        let (read_len, write, edtl, flags) = match dir {
            Dir::None => (0, None, 0, 0x80u8),
            Dir::Read(n) => (n, None, n, 0x80 | 0x40),
            Dir::Write(d) => {
                let n = d.len();
                (0, Some(d), n, 0x80 | 0x20)
            }
        };
        let timeout = self.inner.timing.command;
        let deadline = Instant::now() + timeout;
        let task = Task::new(Kind::Command, read_len, write.clone());
        {
            let mut st = lock(&self.inner.state);
            loop {
                if st.closed.is_some() {
                    drop(st);
                    return Err(self.inner.closed_error());
                }
                if sn_le(st.cmd_sn, st.max_cmd_sn) {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    drop(st);
                    self.inner.close(format!("the target's command window stayed closed for {} s", timeout.as_secs()));
                    return Err(CommandError::TimedOut(timeout));
                }
                st = self.inner.window.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
            }
            let itt = st.new_itt();
            let cmd_sn = st.cmd_sn;
            st.cmd_sn = cmd_sn.wrapping_add(1);
            st.insert(itt, task.clone());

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
            // Sent while the state is locked, so wire order is CmdSN order.
            if let Err(e) = self.inner.send(Out::Cmd { bhs: b, data: write, imm }) {
                st.remove(itt);
                return Err(e);
            }
        }
        self.inner.commands.fetch_add(1, Relaxed);
        let left = deadline.saturating_duration_since(Instant::now());
        let mut c = match task.wait(left) {
            Some(r) => r?,
            None => {
                self.inner.close(format!("a command had no answer for {} s", timeout.as_secs()));
                return Err(CommandError::TimedOut(timeout));
            }
        };
        if read_len > 0 {
            c.data = std::mem::take(&mut *lock(&task.buf));
        }
        Ok(c)
    }

    /// Sends a NOP-Out ping and waits up to `timeout` for the target's
    /// NOP-In; returns the round trip time. A ping that goes unanswered
    /// does not end the connection.
    pub fn ping(&self, timeout: Duration) -> Result<Duration, CommandError> {
        let task = Task::new(Kind::Control, 0, None);
        let started = Instant::now();
        let itt = {
            let mut st = lock(&self.inner.state);
            if st.closed.is_some() {
                drop(st);
                return Err(self.inner.closed_error());
            }
            let itt = st.new_itt();
            st.insert(itt, task.clone());
            let cmd_sn = st.cmd_sn;
            if let Err(e) = self.inner.send(self.inner.ping_pdu(itt, cmd_sn)) {
                st.remove(itt);
                return Err(e);
            }
            itt
        };
        match task.wait(timeout) {
            Some(r) => r.map(|_| started.elapsed()),
            None => {
                lock(&self.inner.state).remove(itt);
                Err(CommandError::TimedOut(timeout))
            }
        }
    }

    /// Logs out (closes the session at the target) and ends the connection.
    /// Returns the logout response code (0: closed successfully).
    pub fn logout(&self, timeout: Duration) -> Result<u8, CommandError> {
        let task = Task::new(Kind::Control, 0, None);
        {
            let mut st = lock(&self.inner.state);
            if st.closed.is_some() {
                drop(st);
                return Err(self.inner.closed_error());
            }
            let itt = st.new_itt();
            st.insert(itt, task.clone());
            let mut b = Bhs::new(op::LOGOUT_REQ);
            b.0[0] |= 0x40;
            b.set_flags(0x80); // reason 0: close the session
            b.set_itt(itt);
            b.set_u32(24, st.cmd_sn);
            if let Err(e) = self.inner.send(Out::Pdu { bhs: b, data: Vec::new() }) {
                st.remove(itt);
                return Err(e);
            }
        }
        let r = task.wait(timeout);
        self.inner.close("logged out".into());
        match r {
            Some(r) => r.map(|c| c.response),
            None => Err(CommandError::TimedOut(timeout)),
        }
    }

    /// Makes dropping the session log out first, waiting up to `timeout`
    /// for the target's answer, so the target ends the session at once.
    pub fn logout_on_drop(&self, timeout: Duration) {
        self.logout_ms.store(timeout.as_millis().max(1) as u64, Relaxed);
    }

    /// Ends the connection with no logout, as a crash would; waiting
    /// commands fail with `why`.
    pub fn close(&self, why: &str) {
        self.inner.close(why.to_string());
    }

    /// Why the connection ended, if it has.
    pub fn closed(&self) -> Option<String> {
        lock(&self.inner.state).closed.clone()
    }

    pub fn stats(&self) -> Stats {
        Stats {
            commands: self.inner.commands.load(Relaxed),
            r2ts: self.inner.r2ts.load(Relaxed),
            data_out_pdus: self.inner.data_out_pdus.load(Relaxed),
            target_pings: self.inner.target_pings.load(Relaxed),
            pings: self.inner.pings.load(Relaxed),
            async_events: lock(&self.inner.events).clone(),
            rejects: self.inner.rejects.load(Relaxed),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let ms = self.logout_ms.load(Relaxed);
        if ms > 0 && self.closed().is_none() {
            let _ = self.logout(Duration::from_millis(ms));
        }
        self.inner.close("the session was dropped".into());
        for t in lock(&self.threads).drain(..) {
            if t.thread().id() != thread::current().id() {
                let _ = t.join();
            }
        }
    }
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
    /// The security stage: CHAP or none, until the target lets the login
    /// move on to the operational stage. A normal session names its
    /// target; a discovery session (`target` None) names none.
    fn security(&mut self, o: &LoginOptions, target: Option<&str>, neg: &mut Negotiated) -> Result<(), LoginError> {
        let mut keys: Vec<(String, String)> = vec![
            ("InitiatorName".into(), o.initiator.clone()),
            ("SessionType".into(), if target.is_some() { "Normal".into() } else { "Discovery".into() }),
        ];
        if let Some(t) = target {
            keys.push(("TargetName".into(), t.to_string()));
        }
        keys.push(("AuthMethod".into(), if o.chap.is_some() { "CHAP,None".into() } else { "None".into() }));
        let (mut flags, got) = self.exchange(0, 1, o.chap.is_none(), &keys)?;
        neg.target_keys.extend(got.iter().cloned());
        let method = get(&got, "AuthMethod").unwrap_or("None").to_string();
        neg.auth = method.clone();
        match method.as_str() {
            "CHAP" => {
                let Some((user, secret)) = &o.chap else {
                    return Err(LoginError::Protocol("the target wants CHAP and no CHAP secret was given".into()));
                };
                let (_, got) = self.exchange(0, 1, false, &[("CHAP_A".to_string(), "5".to_string())])?;
                neg.target_keys.extend(got.iter().cloned());
                if get(&got, "CHAP_A") != Some("5") {
                    return Err(LoginError::Protocol(format!(
                        "the target chose CHAP algorithm {:?}, not MD5",
                        get(&got, "CHAP_A")
                    )));
                }
                let id: u8 = get(&got, "CHAP_I")
                    .and_then(|v| v.trim().parse().ok())
                    .ok_or_else(|| LoginError::Protocol("no usable CHAP_I".into()))?;
                let challenge = get(&got, "CHAP_C")
                    .and_then(chap::decode_binary)
                    .ok_or_else(|| LoginError::Protocol("no usable CHAP_C".into()))?;
                let answer = chap::response(id, secret, &challenge);
                keys = vec![("CHAP_N".into(), user.clone()), ("CHAP_R".into(), chap::encode_hex(&answer))];
                let (f, got) = self.exchange(0, 1, true, &keys)?;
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
            let (f, got) = self.exchange(0, 1, true, &[])?;
            neg.target_keys.extend(got.iter().cloned());
            flags = f;
        }
        Ok(())
    }

    /// One text exchange in full feature phase, before any reader thread:
    /// a Text Request, and more empty ones for as long as the target has
    /// more to say (RFC 7143, 11.10 and 11.11).
    fn text(&mut self, keys: &[(String, String)]) -> Result<Vec<(String, String)>, LoginError> {
        const ITT: u32 = 1;
        let mut data = text::encode(keys);
        let mut ttt = RESERVED_TAG;
        let mut collected = Vec::new();
        for _ in 0..256 {
            let mut b = Bhs::new(op::TEXT_REQ);
            b.set_flags(0x80);
            b.set_data_len(data.len());
            b.set_itt(ITT);
            b.set_u32(20, ttt);
            b.set_u32(24, self.cmd_sn);
            b.set_u32(28, self.exp_stat_sn);
            pdu::write_pdu(self.s, &b, &data)?;
            self.cmd_sn = self.cmd_sn.wrapping_add(1);
            let r = loop {
                let r = pdu::read_bhs(self.s)?;
                pdu::skip(self.s, r.ahs_len())?;
                if r.data_len() > 1 << 20 {
                    return Err(LoginError::Protocol(format!("a text response of {} bytes", r.data_len())));
                }
                let mut d = vec![0u8; r.data_len()];
                pdu::read_data(self.s, &mut d)?;
                match r.opcode() {
                    op::TEXT_RSP if r.itt() == ITT => {
                        collected.extend_from_slice(&d);
                        break r;
                    }
                    // A ping that wants no answer, or an event: nothing to do
                    // in the moment a discovery session lasts.
                    op::NOP_IN | op::ASYNC_MSG => continue,
                    op::REJECT => {
                        return Err(LoginError::Protocol(format!(
                            "the target rejected the text request ({:#04x})",
                            r.flags()
                        )))
                    }
                    other => {
                        return Err(LoginError::Protocol(format!("expected a text response, got opcode {other:#04x}")))
                    }
                }
            };
            self.exp_stat_sn = r.u32_at(24).wrapping_add(1);
            if r.flags() & 0x80 != 0 {
                return Ok(text::parse(&collected));
            }
            // More to come: ask for it with an empty request.
            ttt = r.u32_at(20);
            data = Vec::new();
        }
        Err(LoginError::Protocol("the target's text response never ended".into()))
    }

    /// Closes the session (best effort: the connection closes anyway).
    fn logout(&mut self) {
        let mut b = Bhs::new(op::LOGOUT_REQ);
        b.0[0] |= 0x40;
        b.set_flags(0x80);
        b.set_itt(2);
        b.set_u32(24, self.cmd_sn);
        b.set_u32(28, self.exp_stat_sn);
        if pdu::write_pdu(self.s, &b, &[]).is_ok() {
            if let Ok(r) = pdu::read_bhs(self.s) {
                let _ = pdu::skip(self.s, r.ahs_len() + r.data_len());
            }
        }
        let _ = self.s.shutdown(Shutdown::Both);
    }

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
            if r.data_len() > 1 << 20 {
                return Err(LoginError::Protocol(format!("a login response of {} bytes", r.data_len())));
            }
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
        inner.last_rx_ms.store(inner.ms_since_start(), Relaxed);
    };
    let why = if why.kind() == io::ErrorKind::UnexpectedEof {
        "the target closed the connection".to_string()
    } else {
        format!("connection lost: {why}")
    };
    inner.close(why);
}

fn bad(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

fn read_one(inner: &Inner, r: &mut PduReader<TcpStream>) -> io::Result<()> {
    let b = pdu::read_bhs(r)?;
    if b.ahs_len() > 0 {
        pdu::skip(r, b.ahs_len())?;
    }
    let dlen = b.data_len();
    if dlen > 16 << 20 {
        return Err(bad(format!("a PDU with {dlen} bytes of data")));
    }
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
                        return Err(bad("Data-In past the end of the read buffer"));
                    }
                    pdu::read_data(r, &mut buf[off..off + dlen])?;
                }
                None => pdu::skip_data(r, dlen)?,
            }
            if has_status {
                let c = Completion { status: b.u8_at(3), residual: residual(&b), ..Default::default() };
                inner.complete(itt, Ok(c));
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
            let c = Completion {
                response: b.u8_at(2),
                status: b.u8_at(3),
                sense,
                residual: residual(&b),
                data: Vec::new(),
            };
            inner.complete(itt, Ok(c));
        }
        op::R2T => {
            inner.update_sn(&b, Stat::Peek);
            pdu::skip_data(r, dlen)?;
            inner.r2ts.fetch_add(1, Relaxed);
            let (ttt, off, len) = (b.u32_at(20), b.u32_at(40) as usize, b.u32_at(44) as usize);
            if let Some(t) = inner.task(itt) {
                let Some(data) = &t.write else { return Err(bad("an R2T for a command that writes nothing")) };
                if off.checked_add(len).map_or(true, |end| end > data.len()) {
                    return Err(bad("an R2T past the end of the write"));
                }
                let _ = inner.send(Out::DataOut { itt, ttt, lun: b.lun(), off, len, data: data.clone() });
            }
        }
        op::NOP_IN => {
            let mut d = vec![0u8; dlen];
            pdu::read_data(r, &mut d)?;
            if itt == RESERVED_TAG {
                // The target's own ping. Its StatSN is not used up.
                inner.update_sn(&b, Stat::Peek);
                inner.target_pings.fetch_add(1, Relaxed);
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
            let ev = AsyncEvent { event: b.u8_at(36), params: [b.u16_at(38), b.u16_at(40), b.u16_at(42)] };
            let ends = matches!(ev.event, 1..=3);
            let what = ev.describe();
            lock(&inner.events).push(ev);
            if ends {
                // ERL 0: the session cannot outlive its only connection, so
                // end it now; the owner logs in again.
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, what));
            }
        }
        op::REJECT => {
            inner.update_sn(&b, Stat::Advance);
            let mut d = vec![0u8; dlen];
            pdu::read_data(r, &mut d)?;
            inner.rejects.fetch_add(1, Relaxed);
            let reason = b.u8_at(2);
            // The data segment holds the rejected PDU's header.
            let rejected_itt =
                if d.len() >= 20 { u32::from_be_bytes([d[16], d[17], d[18], d[19]]) } else { RESERVED_TAG };
            if rejected_itt == RESERVED_TAG || inner.task(rejected_itt).is_none() {
                return Err(bad(format!("the target rejected a PDU (reason {reason:#04x})")));
            }
            inner.complete(rejected_itt, Err(CommandError::Rejected(reason)));
        }
        op::LOGOUT_RSP | op::TMF_RSP | op::TEXT_RSP => {
            inner.update_sn(&b, Stat::Advance);
            pdu::skip_data(r, dlen)?;
            inner.complete(itt, Ok(Completion { response: b.u8_at(2), ..Default::default() }));
        }
        other => return Err(bad(format!("unexpected PDU opcode {other:#04x}"))),
    }
    Ok(())
}

fn sender(inner: Arc<Inner>, mut w: TcpStream, rx: mpsc::Receiver<Out>) {
    for o in rx {
        let exp_stat = inner.exp_stat_sn.load(Relaxed);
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
                    b.set_u32(28, inner.exp_stat_sn.load(Relaxed));
                    b.set_u32(36, data_sn);
                    b.set_u32(40, (off + sent) as u32);
                    b.set_data_len(n);
                    res = pdu::write_pdu(&mut w, &b, &data[off + sent..off + sent + n]);
                    if res.is_err() {
                        break;
                    }
                    inner.data_out_pdus.fetch_add(1, Relaxed);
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
            inner.close(format!("sending to the target failed: {e}"));
            break;
        }
    }
}

/// Pings the target when commands wait on a connection that has brought
/// nothing in for `ping_after`, and ends the connection when a ping goes
/// unanswered for `ping_timeout`.
fn watchdog(inner: Arc<Inner>) {
    let tick = Duration::from_millis(200).min(inner.timing.ping_after / 2).max(Duration::from_millis(10));
    let mut st = lock(&inner.state);
    loop {
        if st.closed.is_some() {
            return;
        }
        st = inner.window.wait_timeout(st, tick).unwrap_or_else(|e| e.into_inner()).0;
        if st.closed.is_some() {
            return;
        }
        let now = Instant::now();
        if let Some((itt, sent)) = st.ping {
            if !st.tasks.contains_key(&itt) {
                st.ping = None;
            } else if now - sent >= inner.timing.ping_timeout {
                drop(st);
                inner.close(format!(
                    "the target did not answer a ping within {} s",
                    inner.timing.ping_timeout.as_secs_f64()
                ));
                return;
            }
            continue;
        }
        // Quiet: nothing came in since the commands started waiting.
        let rx_quiet = Duration::from_millis(inner.ms_since_start().saturating_sub(inner.last_rx_ms.load(Relaxed)));
        let quiet = rx_quiet.min(now - st.busy_since);
        if st.commands > 0 && quiet >= inner.timing.ping_after {
            let itt = st.new_itt();
            st.insert(itt, Task::new(Kind::Control, 0, None));
            let cmd_sn = st.cmd_sn;
            if inner.send(inner.ping_pdu(itt, cmd_sn)).is_err() {
                st.remove(itt);
                continue;
            }
            inner.pings.fetch_add(1, Relaxed);
            st.ping = Some((itt, now));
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
        assert!(!sn_le(6, 5));
    }

    #[test]
    fn lun_fields() {
        assert_eq!(lun_field(0), 0);
        assert_eq!(lun_field(1), 0x0001_0000_0000_0000);
        assert_eq!(lun_field(300), 0x412c_0000_0000_0000);
        assert_eq!(iscsi_target::pdu::decode_lun(lun_field(300)), Some(300));
    }

    #[test]
    fn portals_get_the_default_port() {
        assert_eq!(with_port("192.0.2.1"), "192.0.2.1:3260");
        assert_eq!(with_port("nas.lan:3261"), "nas.lan:3261");
        assert_eq!(with_port("fd00::6"), "[fd00::6]:3260");
        assert_eq!(with_port("[fd00::6]"), "[fd00::6]:3260");
        assert_eq!(with_port("[fd00::6]:3262"), "[fd00::6]:3262");
    }

    #[test]
    fn send_targets_answers() {
        let keys: Vec<(String, String)> = [
            ("TargetName", "iqn.2005-10.org.freenas.ctl:games"),
            ("TargetAddress", "192.0.2.10:3260,1"),
            ("TargetAddress", "[fd00::6]:3260,1"),
            ("TargetName", "iqn.2005-10.org.freenas.ctl:media"),
            ("TargetAddress", "nas.lan,2"),
            ("TargetName", "iqn.2005-10.org.freenas.ctl:bare"),
            ("TargetAddress", "[fd00::7]"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let t = parse_send_targets(&keys);
        assert_eq!(t.len(), 3);
        assert_eq!(t[0].name, "iqn.2005-10.org.freenas.ctl:games");
        assert_eq!(t[0].addresses, ["192.0.2.10:3260", "[fd00::6]:3260"]);
        assert_eq!(t[1].addresses, ["nas.lan:3260"]);
        assert_eq!(t[2].addresses, ["[fd00::7]:3260"]);
        // An address before any target name belongs to nothing.
        assert!(parse_send_targets(&keys[1..2]).is_empty());
    }

    #[test]
    fn isids_are_random_format() {
        let i = isid_from_seed(&[1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(i, [0x80, 1, 2, 3, 4, 5]);
        assert_eq!(random_isid()[0], 0x80);
        assert_eq!(isid_from_seed(&[9]), [0x80, 9, 0, 0, 0, 0]);
    }

    #[test]
    fn options_never_show_the_secret() {
        let mut o = LoginOptions::new("192.0.2.1", "iqn.x:t", "iqn.x:i");
        o.chap = Some(("me".into(), b"very-secret-123".to_vec()));
        let shown = format!("{o:?}");
        assert!(shown.contains("me") && !shown.contains("very-secret"), "{shown}");
    }
}
