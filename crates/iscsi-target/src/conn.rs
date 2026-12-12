//! One iSCSI connection: login, then the full feature phase.
//!
//! The reading thread parses PDUs, collects Data-Out, executes SCSI commands
//! and hands everything it wants to send to a writer thread. Only the writer
//! assigns StatSN, so status numbers always go out in order. A connection
//! may share its session with others (see the `session` module).

use crate::params::{self, Params};
use crate::pdu::{self, op, reject, Bhs, RESERVED_TAG};
use crate::scsi::{status, Outcome, Sense};
use crate::sendq::{self, SendQueue};
use crate::session::{Fence, Membership, Running, Seq, Session, Sn};
use crate::text;
use crate::wire;
use crate::{debug, info, trace, warn, Target};
use aligned_buf::{AlignedBuf, BufPool};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Login PDUs may carry at most 8192 bytes (RFC 7143, 6.1); allow more.
const LOGIN_MAX_DATA: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionType {
    Normal,
    Discovery,
}

/// How long a connection of a session of several connections waits, after
/// it has closed, for its commands still running before it leaves the
/// session. Until it leaves, a new session for the same initiator waits
/// for it (see `Target::reinstate`).
const DRAIN_WAIT: Duration = Duration::from_secs(60);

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
    /// The connection's CID.
    pub cid: u16,
    /// Whether this connection was added to a session another connection
    /// started.
    pub joined: bool,
    /// The connection's place in a session that may have several
    /// connections.
    pub(crate) member: Option<Membership>,
}

/// This connection's place in a session of several connections.
struct Mcs {
    session: Arc<Session>,
    /// The connection's id among the session's connections.
    id: u64,
    cid: u16,
    /// Set once the connection is logged out (see `Membership`).
    logged_out: Arc<AtomicBool>,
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
        data: AlignedBuf,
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
    /// A logout response; `close` ends the connection after it.
    Logout {
        itt: u32,
        response: u8,
        close: bool,
    },
    Reject {
        reason: u8,
        header: [u8; pdu::BHS_LEN],
    },
}

/// When a command was ready to run (it had arrived with all of its data),
/// and when its response was queued for the writer.
#[derive(Clone, Copy, Debug)]
struct Times {
    ready: Instant,
    queued: Instant,
}

/// What a connection is working on, to time the pauses between commands.
#[derive(Default)]
struct Flow {
    /// Commands ready to run or running whose response has not been sent.
    busy: u32,
    /// When `busy` last dropped to zero; taken when the pause is counted.
    idle_since: Option<Instant>,
}

impl Flow {
    /// `n` responses were sent, or dropped, at `now`.
    fn done(&mut self, n: u32, now: Instant) {
        self.busy = self.busy.saturating_sub(n);
        if self.busy == 0 {
            self.idle_since = Some(now);
        }
    }
}

/// With `coalesce`, a batch holding this many bytes goes without waiting
/// for more responses: sending it keeps the connection busy for a while.
const COALESCE_MAX_BYTES: usize = 256 * 1024;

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

/// Applies the send buffer size to a new connection.
fn tcp_options(stream: &TcpStream, target: &Target, peer: SocketAddr) {
    let c = &target.config;
    if let Some(n) = c.send_buffer {
        if let Err(e) = wire::set_send_buffer(stream, n) {
            warn!("{}: cannot set the send buffer to {} bytes: {}", peer, n, e);
        }
    }
    let buffer = match wire::send_buffer(stream) {
        Ok(n) => format!("{} bytes", n),
        Err(e) => format!("unknown ({})", e),
    };
    if c.send_buffer.is_some() {
        info!("{}: TCP send buffer {}", peer, buffer);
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

    let mut login = match login(&mut rd, &mut wr, &target)? {
        Some(l) => l,
        None => {
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }
    };
    if login.joined {
        info!(
            "{}: connection {} joins session TSIH {} of {}, data segments {}/{}",
            peer, login.cid, login.tsih, login.initiator, login.params.target_mrdsl, login.params.initiator_mrdsl,
        );
    } else {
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
    }
    // In a session of several connections, the connection's place in it;
    // dropped last, once its commands have finished.
    let member = login.member.take();
    let running = Arc::new(Running::default());
    let (seq, mcs) = match &member {
        None => (Arc::new(Seq::new(login.cmd_sn, target.config.cmd_window, false)), None),
        Some(m) => {
            if !login.joined {
                info!("{}: session TSIH {} may have {} connections", peer, login.tsih, login.params.max_connections);
            }
            if !m.attach(stream.try_clone()?, running.clone()) {
                info!("{}: session TSIH {} ended during the login", peer, login.tsih);
                let _ = stream.shutdown(Shutdown::Both);
                return Ok(());
            }
            let mcs =
                Mcs { session: m.session().clone(), id: m.id(), cid: login.cid, logged_out: m.logged_out().clone() };
            (m.session().seq.clone(), Some(mcs))
        }
    };
    let pool = Arc::new(BufPool::new(64, 32 * 1024 * 1024));
    let flow = Arc::new(Mutex::new(Flow::default()));
    let (tx, rx) = mpsc::channel::<Out>();
    let writer = Writer {
        w: SendQueue::new(stream.try_clone()?, target.config.send_chunk),
        stat_sn: login.stat_sn,
        seq: seq.clone(),
        mrdsl: login.params.initiator_mrdsl as usize,
        max_burst: login.params.max_burst_length as usize,
        pool: pool.clone(),
        target: target.clone(),
        flow: flow.clone(),
    };
    let wh = std::thread::Builder::new().name("iscsi-writer".into()).spawn(move || writer.run(rx))?;

    let mut ffp = Ffp {
        target: target.clone(),
        running: running.clone(),
        params: login.params,
        session_type: login.session_type,
        seq,
        pool,
        tx,
        pending: HashMap::new(),
        next_ttt: 1,
        local,
        text_accum: Vec::new(),
        arrived: Instant::now(),
        flow: flow.clone(),
        mcs,
    };
    let res = ffp.run(&mut rd);
    if let Err(e) = &res {
        debug!("{}: reader stopped: {}", peer, e);
        let _ = stream.shutdown(Shutdown::Both);
    }
    // In a session of several connections: whether this one closed between
    // requests, with no write waiting for data and no command running. Its
    // last responses may still be on their way out, which is checked once
    // the writer has finished.
    let quiet = member.is_some() && res.is_ok() && {
        ffp.drop_doomed();
        ffp.pending.is_empty() && running.lock().running.is_empty()
    };
    if let (Some(m), false) = (&member, quiet) {
        // ErrorRecoveryLevel 0: a connection that fails, or ends without a
        // logout while it has tasks, takes its session, and the session's
        // other connections, with it; the initiator then logs in again
        // rather than wait for tasks, or commands, the connection took with
        // it.
        m.end_unless_logged_out();
    }
    drop(ffp); // closes the channel, so the writer finishes and exits
    match wh.join() {
        Ok(Err(e)) => debug!("{}: writer stopped: {}", peer, e),
        Err(_) => warn!("{}: writer thread panicked", peer),
        Ok(Ok(())) => {}
    }
    let _ = stream.shutdown(Shutdown::Both);
    info!("{}: connection closed", peer);
    if let Some(m) = member {
        if quiet {
            if lock(&flow).busy == 0 {
                // Every response went out: nothing is lost with the
                // connection, and the session goes on without it.
                m.logged_out().store(true, Ordering::Release);
            } else {
                m.end_unless_logged_out();
            }
        }
        // The session stays open until the commands still running have
        // finished, so that none of them changes the disk after a new
        // session for the same initiator has started.
        if !running.wait_finished(DRAIN_WAIT) {
            warn!("{}: commands still running after {} s; leaving the session anyway", peer, DRAIN_WAIT.as_secs());
        }
        drop(m);
    }
    if login.session_type == SessionType::Normal {
        info!("{}: commands since the target started: {}", peer, target.lun.stats.summary());
    }
    res
}

struct LoginResponse<'a> {
    req: &'a Bhs,
    flags: u8,
    stat_sn: u32,
    /// ExpCmdSN and MaxCmdSN.
    cmd_sns: (u32, u32),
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
    h.set_u32(28, r.cmd_sns.0);
    h.set_u32(32, r.cmd_sns.1);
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

/// ExpCmdSN and MaxCmdSN for a login response: the session's, for a
/// connection being added to one; else from the login's CmdSN.
fn login_cmd_sns(joining: Option<&Session>, cmd_sn: u32, window: u32) -> (u32, u32) {
    match joining {
        Some(s) => (s.seq.exp(), s.seq.max()),
        None => (cmd_sn, cmd_sn.wrapping_add(window.saturating_sub(1))),
    }
}

/// Runs the login phase. Returns `None` when the login was refused (the
/// refusal has already been sent).
pub fn login<R: Read, W: Write>(rd: &mut R, wr: &mut W, target: &Arc<Target>) -> io::Result<Option<LoginResult>> {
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
    let mut isid = [0u8; 6];
    let mut cid: u16 = 0;
    // The session a connection being added joins.
    let mut joining: Option<Arc<Session>> = None;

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
            isid.copy_from_slice(&bhs.0[8..14]);
            cid = bhs.u16_at(20);
            let tsih = bhs.u16_at(14);
            if tsih != 0 {
                // A connection being added to a session. Refusals: 0x06 too
                // many connections, 0x0a session does not exist.
                let found = target.session(tsih);
                let verdict = match &found {
                    None => Err((0x0a, "no such session open to more connections")),
                    Some(s) => s.may_join(&isid, cid),
                };
                info!(
                    "login adds connection {} to session TSIH {} (ISID {:02x?}): {}",
                    cid,
                    tsih,
                    isid,
                    verdict.map_or_else(|(_, why)| why, |()| "joining")
                );
                match verdict {
                    Ok(()) => joining = found,
                    Err((detail, _)) => fail!(0x02, detail),
                }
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
                    cmd_sns: login_cmd_sns(joining.as_deref(), cmd_sn, window),
                    tsih: joining.as_ref().map_or(0, |s| s.tsih),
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
            if k == "MaxConnections" && prefs.max_connections > 1 {
                info!("login offers MaxConnections={} (this target allows {})", v, prefs.max_connections);
            }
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
        if let Some(s) = &joining {
            if first && (initiator.as_deref() != Some(s.initiator.as_str()) || stype != SessionType::Normal) {
                info!("refusing the added connection: another initiator name or session type");
                fail!(0x02, 0x0a); // session does not exist
            }
        }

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
        let tsih = match &joining {
            Some(s) => s.tsih,
            None if done => target.alloc_tsih(),
            None => 0,
        };
        // At the end of the login, before the last response (after which
        // the initiator may add connections), a connection being added takes
        // a place in its session, and a new normal session replaces an open
        // one of the same initiator and ISID (session reinstatement), then
        // opens itself to more connections if it may have them.
        let mut member = None;
        if done {
            match &joining {
                Some(s) => {
                    match s.join(target, cid) {
                        Ok(m) => member = Some(m),
                        Err(detail) => fail!(0x02, detail),
                    }
                    // The session's values, with what this connection declared.
                    let declared = params.initiator_mrdsl;
                    params = s.params.clone();
                    params.initiator_mrdsl = declared;
                }
                None => {
                    params.finalize();
                    if stype == SessionType::Normal {
                        let name = initiator.clone().unwrap_or_default();
                        target.reinstate(&name, &isid);
                        if params.max_connections > 1 {
                            let seq = Seq::new(cmd_sn, window, true);
                            member = Some(target.open_session(tsih, name, isid, params.clone(), seq, cid));
                        }
                    }
                }
            }
        }
        // A failure here drops `member`, which takes the connection out of
        // its session.
        send_login_response(
            wr,
            LoginResponse {
                req: &bhs,
                flags: resp_flags,
                stat_sn,
                cmd_sns: login_cmd_sns(joining.as_deref(), cmd_sn, window),
                tsih,
                status_class: 0,
                status_detail: 0,
            },
            &text::encode(&resp),
        )?;
        stat_sn = stat_sn.wrapping_add(1);
        first = false;

        if done {
            return Ok(Some(LoginResult {
                session_type: stype,
                params,
                initiator: initiator.unwrap_or_default(),
                stat_sn,
                cmd_sn,
                tsih,
                cid,
                joined: joining.is_some(),
                member,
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
        LoginResponse {
            req,
            flags: 0,
            stat_sn,
            cmd_sns: login_cmd_sns(None, cmd_sn, window),
            tsih: 0,
            status_class: class,
            status_detail: detail,
        },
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
    buf: AlignedBuf,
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
    local: SocketAddr,
    text_accum: Vec<u8>,
    /// When the PDU being handled arrived (its header was read).
    arrived: Instant,
    flow: Arc<Mutex<Flow>>,
    /// Set in a session that may have several connections.
    mcs: Option<Mcs>,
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
            // Ok only for a close between requests, where nothing is lost.
            let Some(bhs) = pdu::next_bhs(rd)? else { return Ok(()) };
            self.arrived = Instant::now();
            if self.running.doomed.load(Ordering::Acquire) {
                self.drop_doomed();
            }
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
    }

    fn reject(&self, reason: u8, bhs: &Bhs) {
        debug!("rejecting {:?} with reason {:#04x}", bhs, reason);
        self.send(Out::Reject { reason, header: bhs.0 });
    }

    /// Checks the CmdSN of a request and advances ExpCmdSN for a
    /// non-immediate one. The request must be silently ignored when its
    /// CmdSN lies outside [ExpCmdSN, MaxCmdSN] (RFC 7143, 4.2.2.1) or, in a
    /// session of several connections, has arrived already. Immediate
    /// requests are always taken.
    fn cmd_sn(&self, bhs: &Bhs) -> Sn {
        if bhs.is_immediate() {
            return Sn::Take;
        }
        let cmd_sn = bhs.u32_at(24);
        let sn = self.seq.accept(cmd_sn);
        if sn == Sn::Ignore {
            debug!(
                "ignoring {:?}: CmdSN {} outside window {}..+{} or received already",
                bhs,
                cmd_sn,
                self.seq.exp(),
                self.seq.window()
            );
        }
        sn
    }

    /// [`Ffp::cmd_sn`] for requests that are not tasks, which task
    /// management does not abort.
    fn accept_cmd_sn(&self, bhs: &Bhs) -> bool {
        self.cmd_sn(bhs) != Sn::Ignore
    }

    /// Drops the writes waiting for Data-Out that task management on
    /// another connection of the session aborted.
    fn drop_doomed(&mut self) {
        let doomed: Vec<u32> = {
            let mut tasks = self.running.lock();
            self.running.doomed.store(false, Ordering::Release);
            tasks.doomed.drain().collect()
        };
        for itt in doomed {
            if let Some(p) = self.pending.remove(&itt) {
                debug!("dropping ITT {:#x}: aborted by task management on another connection", itt);
                self.pool.put(p.buf);
            }
        }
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
        match self.cmd_sn(bhs) {
            Sn::Take => {}
            Sn::Ignore => return pdu::skip_data(rd, imm),
            Sn::Aborted => {
                debug!("dropping ITT {:#x}: task management aborted it before it arrived", bhs.itt());
                return pdu::skip_data(rd, imm);
            }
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
            self.complete(itt, lun, &cdb, AlignedBuf::new(), false, 0, Some(Sense::INVALID_FIELD_IN_CDB));
            return Ok(());
        }
        if !is_write {
            if imm > 0 {
                pdu::skip_data(rd, imm)?;
            }
            self.complete(itt, lun, &cdb, AlignedBuf::new(), is_read, edtl as u32, None);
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
        if self.pending.contains_key(&itt) || self.running.lock().running.contains_key(&itt) {
            // ITTs must be unique among the tasks in flight.
            pdu::skip_data(rd, imm)?;
            return Err(protocol_error(format!("ITT {:#x} is already in use", itt)));
        }
        if self.mcs.is_some() {
            // Task management on another connection looks for it here.
            self.running.lock().waiting.insert(itt);
        }
        // Not zeroed: the task runs only once Data-Out has filled all of it.
        let mut buf = self.pool.take(edtl);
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
                self.complete(itt, p.lun, &p.cdb, AlignedBuf::new(), false, p.edtl as u32, Some(sense));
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
        dout: AlignedBuf,
        is_read: bool,
        edtl: u32,
        fail: Option<Sense>,
    ) {
        let on_pool = fail.is_none() && runs_on_pool(cdb[0]) && self.target.workers.is_some();
        if self.mcs.is_some() {
            let mut tasks = self.running.lock();
            tasks.waiting.remove(&itt);
            if tasks.doomed.remove(&itt) {
                // Aborted by another connection while it waited for its data.
                drop(tasks);
                debug!("dropping ITT {:#x}: aborted by task management on another connection", itt);
                self.pool.put(dout);
                return;
            }
            if on_pool {
                tasks.running.insert(itt, false);
            }
        } else if on_pool {
            self.running.lock().running.insert(itt, false);
        }
        // Every call from here ends in one SCSI response, sent by the writer
        // or dropped for an aborted task; both take the command off `busy`.
        lock(&self.flow).busy += 1;
        let ready = self.arrived;
        if !on_pool {
            let out = execute(&self.target, &self.pool, itt, lun, cdb, &dout, is_read, edtl, fail, ready);
            self.pool.put(dout);
            self.send(out);
            return;
        }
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
                    AlignedBuf::new(),
                    is_read,
                    edtl,
                    (0, 0),
                    ready,
                )
            });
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
            let (aborted, fences) = {
                let mut tasks = running.lock();
                let r = tasks.finished(itt);
                seq.running.fetch_sub(1, Ordering::AcqRel);
                r
            };
            if aborted {
                if let Out::Scsi { data, .. } = out {
                    pool.put(data);
                }
                lock(&flow).done(1, Instant::now());
            } else {
                let _ = tx.send(out);
            }
            // Task management responses that waited for this command last.
            for fence in fences {
                fence.release();
            }
        });
    }

    fn nop_out<R: Read>(&mut self, bhs: &Bhs, rd: &mut R) -> io::Result<()> {
        let mut data = vec![0u8; bhs.data_len()];
        pdu::read_data(rd, &mut data)?;
        let itt = bhs.itt();
        if itt == RESERVED_TAG {
            // The answer to a NOP-In, or a ping that wants no reply.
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
        // TARGET COLD RESET: like a warm reset, then the connection closes
        // after the response (and, in a session of several connections, the
        // session ends).
        let close = function == 7;
        // A response that waits for aborted commands goes out, on this
        // connection, once the last of them has finished.
        let tx = self.tx.clone();
        let fence = Fence::new(move || {
            let _ = tx.send(Out::Tmf { itt, response: 0, close });
        });
        let response = match function {
            1 => self.abort_task(bhs, &fence),
            // ABORT TASK SET, CLEAR TASK SET, LOGICAL UNIT RESET.
            2 | 4 | 5 if !lun_ok => Some(2),
            2 | 4 | 5 | 6 | 7 => {
                // A cold reset ends the session, so the commands still on
                // their way would never come: it does not wait for them
                // (which RFC 7143, 4.2.3.3, allows for target resets).
                self.abort_all(bhs, &fence, function != 7);
                (!fence.waits()).then_some(0)
            }
            8 => Some(4), // task reassignment needs ErrorRecoveryLevel 2
            _ => Some(5), // CLEAR ACA (no ACA support) and anything unknown
        };
        match response {
            None => {
                info!("task management function {}: response once the commands it aborted have finished", function);
                fence.release();
            }
            Some(response) => {
                info!("task management function {} -> response {}", function, response);
                self.send(Out::Tmf { itt, response, close });
            }
        }
        if let (true, Some(m)) = (close, &self.mcs) {
            m.session.end(Some(m.id), "target cold reset");
        }
        Ok(())
    }

    /// ABORT TASK (RFC 7143, 11.5.1). Commands run to completion as they
    /// arrive, so only writes still waiting for Data-Out can be stopped; an
    /// aborted task gets no SCSI Response. In a session of several
    /// connections the task may be on any of them. Returns the response,
    /// or `None` if `fence` waits for the task to finish.
    fn abort_task(&mut self, bhs: &Bhs, fence: &Arc<Fence>) -> Option<u8> {
        let rtt = bhs.u32_at(20);
        if let Some(p) = self.pending.remove(&rtt) {
            self.running.lock().waiting.remove(&rtt);
            self.pool.put(p.buf);
            return Some(0);
        }
        // Running on the pool: it cannot be stopped, but its response can be
        // dropped. Answer once it has finished.
        if self.running.lock().abort([rtt], fence) {
            return None;
        }
        if let Some(m) = &self.mcs {
            for other in m.session.others(m.id) {
                let mut tasks = other.lock();
                if tasks.abort([rtt], fence) {
                    return None;
                }
                if tasks.waiting.remove(&rtt) {
                    // Waiting for its data: its connection drops it.
                    tasks.doomed.insert(rtt);
                    other.doomed.store(true, Ordering::Release);
                    return Some(0);
                }
            }
        }
        // No such task. If its CmdSN is in the window and below this
        // request's, the command never arrived: count it as received and
        // report success. Otherwise it already finished.
        let ref_cmd_sn = bhs.u32_at(32);
        let in_window = self.seq.in_window(ref_cmd_sn);
        let before_us = (ref_cmd_sn.wrapping_sub(bhs.u32_at(24)) as i32) < 0;
        if !(in_window && before_us) {
            return Some(1);
        }
        if self.seq.gaps() {
            // With several connections it may still be on its way on another
            // one; counted as received, it is ignored when it comes.
            self.seq.accept(ref_cmd_sn);
            return Some(0);
        }
        if ref_cmd_sn == self.seq.exp() {
            self.seq.accept(ref_cmd_sn);
        }
        Some(0)
    }

    /// Aborts every task of the session: of this connection and, in a
    /// session of several connections, of the others, along with (if
    /// `missing`) the commands sent before this request that have not
    /// arrived yet. `fence` waits for the commands still running, and for
    /// those yet to arrive.
    fn abort_all(&mut self, bhs: &Bhs, fence: &Arc<Fence>, missing: bool) {
        for (_, p) in self.pending.drain() {
            self.pool.put(p.buf);
        }
        {
            let mut tasks = self.running.lock();
            tasks.waiting.clear();
            tasks.doomed.clear();
            let running: Vec<u32> = tasks.running.keys().copied().collect();
            tasks.abort(running, fence);
        }
        if let Some(m) = &self.mcs {
            for other in m.session.others(m.id) {
                let mut tasks = other.lock();
                if tasks.abort_all(fence) {
                    other.doomed.store(true, Ordering::Release);
                }
            }
            if missing {
                self.seq.abort_below(bhs.u32_at(24), fence);
            }
        }
    }

    /// Returns true when the logout was accepted and this connection
    /// closes.
    fn logout<R: Read>(&mut self, bhs: &Bhs, rd: &mut R) -> io::Result<bool> {
        pdu::skip_data(rd, bhs.data_len())?;
        if !self.accept_cmd_sn(bhs) {
            return Ok(false);
        }
        let reason = bhs.flags() & 0x7f;
        let itt = bhs.itt();
        debug!("logout, reason {}", reason);
        let Some(m) = &self.mcs else {
            let response = if reason == 2 { 2 } else { 0 };
            self.send(Out::Logout { itt, response, close: true });
            return Ok(true);
        };
        let cid = bhs.u16_at(20);
        let response = match reason {
            // Close the session: this connection after the response, the
            // others now.
            0 => {
                m.logged_out.store(true, Ordering::Release);
                m.session.end(Some(m.id), "logout");
                0
            }
            // Close this connection.
            1 if cid == m.cid => {
                m.logged_out.store(true, Ordering::Release);
                0
            }
            // Close another connection; this one stays. 1: CID not found.
            1 => {
                let response = if m.session.close_connection(cid) { 0 } else { 1 };
                self.send(Out::Logout { itt, response, close: false });
                return Ok(false);
            }
            // Recovery needs ErrorRecoveryLevel 2; this connection closes,
            // and with it the session.
            _ => 2,
        };
        self.send(Out::Logout { itt, response, close: true });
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
    let mut din = if is_read { pool.take(edtl as usize) } else { AlignedBuf::new() };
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
    data: AlignedBuf,
    is_read: bool,
    edtl: u32,
    residual: (u8, u32),
    ready: Instant,
) -> Out {
    let times = Times { ready, queued: Instant::now() };
    Out::Scsi { itt, lun, status: outcome.status, sense: outcome.sense, data, is_read, edtl, residual, times }
}

/// Full feature phase, writing side.
struct Writer {
    w: SendQueue<TcpStream>,
    stat_sn: u32,
    seq: Arc<Seq>,
    mrdsl: usize,
    max_burst: usize,
    pool: Arc<BufPool>,
    target: Arc<Target>,
    flow: Arc<Mutex<Flow>>,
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
        while let Ok(msg) = rx.recv() {
            let start = Instant::now();
            let mut close = self.take(msg, &mut ready)?;
            if !close {
                close = self.gather(rx, &mut ready, start)?;
            }
            let pool = &self.pool;
            self.w.send(|b| pool.put(b))?;
            let now = Instant::now();
            let wire = &self.target.counters.wire;
            wire.send.record(now - start);
            if !ready.is_empty() {
                let n = ready.len() as u32;
                for r in ready.drain(..) {
                    wire.turnaround.record(now.saturating_duration_since(r));
                }
                lock(&self.flow).done(n, now);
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
    /// running, up to that long, spinning: the wait is microseconds,
    /// shorter than the system's timers. Returns true when the connection
    /// should close.
    fn gather(&mut self, rx: &Receiver<Out>, ready: &mut Vec<Instant>, start: Instant) -> io::Result<bool> {
        let wait_for = match self.target.config.coalesce {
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
            let Some((until, n)) = wait_for else {
                return Ok(false);
            };
            if ready.len() >= n || Instant::now() >= until || self.w.len() >= COALESCE_MAX_BYTES {
                return Ok(false);
            }
            std::hint::spin_loop();
        }
    }

    /// Takes a message from the reader or a worker into the batch, timing
    /// how long a SCSI response waited for the writer. Returns true when
    /// the connection should close.
    fn take(&mut self, msg: Out, ready: &mut Vec<Instant>) -> io::Result<bool> {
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
        match msg {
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
                self.w.pdu(&h, &[]);
            }
            Out::NopIn { itt, lun, data } => {
                let mut h = self.header(op::NOP_IN, 0x80, itt, true);
                h.set_lun(lun);
                h.set_u32(20, RESERVED_TAG);
                let n = data.len().min(self.mrdsl);
                h.set_data_len(n);
                self.w.pdu(&h, &data[..n]);
            }
            Out::Tmf { itt, response, close } => {
                let mut h = self.header(op::TMF_RSP, 0x80, itt, true);
                h.set_u8(2, response);
                self.w.pdu(&h, &[]);
                return Ok(close);
            }
            Out::Text { itt, ttt, fin, data } => {
                let mut h = self.header(op::TEXT_RSP, if fin { 0x80 } else { 0 }, itt, true);
                h.set_u32(20, ttt);
                h.set_data_len(data.len());
                self.w.pdu(&h, &data);
            }
            Out::Logout { itt, response, close } => {
                let mut h = self.header(op::LOGOUT_RSP, 0x80, itt, true);
                h.set_u8(2, response);
                self.w.pdu(&h, &[]);
                return Ok(close);
            }
            Out::Reject { reason, header } => {
                let mut h = self.header(op::REJECT, 0x80, RESERVED_TAG, true);
                h.set_u8(2, reason);
                h.set_data_len(header.len());
                self.w.pdu(&h, &header);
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
        data: AlignedBuf,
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
            // Data-In PDUs; the last one carries the status. A large read
            // goes out from its own buffer, which the queue keeps until it
            // has been sent; a small one is copied.
            let (mut copy, kept) =
                if send_len >= sendq::DIRECT_MIN { (None, Some(self.w.keep(data))) } else { (Some(data), None) };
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
                match (&copy, kept) {
                    (Some(data), _) => self.w.pdu(&h, &data[offset..offset + chunk]),
                    (None, Some(k)) => self.w.pdu_kept(&h, k, offset, offset + chunk),
                    (None, None) => unreachable!("the data is copied or kept"),
                }
                data_sn += 1;
                offset += chunk;
                burst_left -= chunk;
                if burst_left == 0 {
                    burst_left = self.max_burst;
                }
            }
            if let Some(data) = copy.take() {
                self.pool.put(data);
            }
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
        self.w.pdu(&h, &body);
        Ok(())
    }
}

/// The initiator's name for log messages.
fn who(initiator: &Option<String>) -> &str {
    initiator.as_deref().unwrap_or("an initiator that sent no name")
}
