//! A small user-mode iSCSI target (RFC 7143) that serves one block device as
//! LUN 0.
//!
//! nasdisk listens on 127.0.0.1 so that the Windows inbox iSCSI initiator can
//! mount a disk whose blocks come from user mode, with no third-party kernel
//! driver. The target supports what that initiator and Linux use: one
//! connection per session, ErrorRecoveryLevel 0, no digests, immediate and
//! unsolicited data, and the SCSI commands in [`scsi`]. With
//! [`params::Prefs::max_connections`] above 1, initiators may add
//! connections to a session, as an experiment (see [`Joinable`]).

pub mod logging;

pub mod chap;
pub mod conn;
pub mod device;
pub mod exec;
pub mod md5;
pub mod params;
pub mod pdu;
pub mod peer;
pub mod random;
pub mod scsi;
mod sendq;
pub mod text;
pub mod wire;

use std::collections::HashMap;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub use device::{BlockDevice, DeviceFailure};

/// Static configuration of a target.
#[derive(Clone, Debug)]
pub struct TargetConfig {
    /// iSCSI qualified name of the target.
    pub iqn: String,
    /// Alias shown by initiators.
    pub alias: Option<String>,
    /// INQUIRY vendor (8 characters), product (16) and revision (4).
    pub vendor: String,
    pub product: String,
    pub revision: String,
    /// Unit serial number; also the source of the device identifier.
    pub serial: String,
    /// Negotiation preferences.
    pub prefs: params::Prefs,
    /// How many commands the initiator may have outstanding (CmdSN window).
    pub cmd_window: u32,
    /// Threads that execute the media commands: this many for the reads
    /// (READ, VERIFY) and as many again for the rest (WRITE, SYNCHRONIZE
    /// CACHE, UNMAP), so that a read never queues behind writes that wait
    /// for the device, as writes wait for room in a full write log. With 0
    /// they all run on the thread that reads the connection.
    pub workers: usize,
    /// When set, normal sessions must authenticate with one-way CHAP.
    /// Discovery sessions may still log in without it.
    pub chap: Option<chap::ChapCredentials>,
    /// When set, only connections whose initiator end belongs to one of
    /// these processes, or to the process of one of
    /// `allowed_peer_services`, are accepted (Windows only).
    pub allowed_peer_pids: Option<Vec<u32>>,
    /// Windows services whose process may connect when
    /// `allowed_peer_pids` is set. The Microsoft iSCSI initiator's
    /// connections belong to the process of its service, MSiSCSI.
    pub allowed_peer_services: Vec<String>,
    /// The sockets' send buffer size; `None` leaves it to the system.
    pub send_buffer: Option<usize>,
    /// The most a send call carries: whole PDUs up to this many bytes (a
    /// longer PDU goes alone). Windows' initiator slows down a lot when one
    /// send call hands it megabytes of large reads; 256 KiB is about what
    /// a 256 KiB buffered writer sends at a time.
    pub send_chunk: usize,
    /// Once a response is ready, wait up to this long (spinning) for the
    /// responses of the other commands then running, and send them all
    /// with one send call; `None`: send what is ready at once. A batch that
    /// already holds 256 KiB goes at once: large reads keep the connection
    /// busy anyway, and waiting would leave it idle. (Windows' initiator
    /// stalls when small responses arrive microseconds apart.)
    pub coalesce: Option<std::time::Duration>,
}

impl TargetConfig {
    pub fn new(iqn: impl Into<String>, serial: impl Into<String>) -> Self {
        TargetConfig {
            iqn: iqn.into(),
            alias: None,
            vendor: "NASDISK".into(),
            product: "nasdisk".into(),
            revision: "0001".into(),
            serial: serial.into(),
            prefs: params::Prefs::default(),
            cmd_window: 128,
            workers: 8,
            chap: None,
            allowed_peer_pids: None,
            allowed_peer_services: Vec::new(),
            send_buffer: None,
            send_chunk: 256 * 1024,
            coalesce: None,
        }
    }
}

/// Counters of the commands run on the worker pools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TargetStats {
    /// Commands run.
    pub commands: u64,
    /// Time from handing each command to the pool to queueing its
    /// response, summed, in nanoseconds.
    pub command_ns: u64,
    /// The part of `command_ns` spent waiting for a free worker.
    pub queued_ns: u64,
    /// Of `commands`, the reads, which have workers of their own.
    pub reads: u64,
    /// The part of `queued_ns` that reads spent waiting.
    pub read_queued_ns: u64,
}

impl TargetStats {
    /// The growth since `earlier`.
    pub fn since(&self, earlier: &TargetStats) -> TargetStats {
        TargetStats {
            commands: self.commands.wrapping_sub(earlier.commands),
            command_ns: self.command_ns.wrapping_sub(earlier.command_ns),
            queued_ns: self.queued_ns.wrapping_sub(earlier.queued_ns),
            reads: self.reads.wrapping_sub(earlier.reads),
            read_queued_ns: self.read_queued_ns.wrapping_sub(earlier.read_queued_ns),
        }
    }
}

#[derive(Default)]
pub(crate) struct Counters {
    pub commands: AtomicU64,
    pub command_ns: AtomicU64,
    pub queued_ns: AtomicU64,
    pub reads: AtomicU64,
    pub read_queued_ns: AtomicU64,
    pub wire: wire::WireCounters,
}

/// A target with one logical unit.
pub struct Target {
    pub config: TargetConfig,
    pub lun: scsi::LogicalUnit,
    /// Workers for the media commands other than reads.
    pub(crate) workers: Option<exec::Pool>,
    /// Workers for the reads.
    pub(crate) readers: Option<exec::Pool>,
    pub(crate) counters: Counters,
    next_tsih: AtomicU16,
    /// Open connections, so they can be closed at shutdown.
    conns: Mutex<HashMap<u64, TcpStream>>,
    next_conn: AtomicU64,
    /// Each open connection's TCP statistics at the last report.
    tcp_last: Mutex<HashMap<u64, wire::TcpInfo>>,
    /// Normal sessions that more connections may join, by TSIH.
    pub(crate) sessions: Mutex<HashMap<u16, Joinable>>,
}

/// A normal session that negotiated MaxConnections above 1, while its
/// leading connection is open. A connection that joins it serves the same
/// disk with the session's parameters, but keeps its own command window and
/// StatSN, so commands, their data and their status stay on the connection
/// that carried them. Task management sees only that connection's tasks.
/// Good enough to see how an initiator spreads its commands; not the full
/// multiple-connection session of RFC 7143.
#[derive(Clone, Debug)]
pub(crate) struct Joinable {
    pub initiator: String,
    pub isid: [u8; 6],
    pub params: params::Params,
    /// Connections in the session now, the leading one included.
    pub connections: u32,
}

impl Target {
    pub fn new(config: TargetConfig, device: Arc<dyn BlockDevice>) -> Arc<Self> {
        let id = scsi::Identity {
            vendor: config.vendor.clone(),
            product: config.product.clone(),
            revision: config.revision.clone(),
            serial: config.serial.clone(),
        };
        let workers = (config.workers > 0).then(|| exec::Pool::new(config.workers, "iscsi-exec"));
        let readers = (config.workers > 0).then(|| exec::Pool::new(config.workers, "iscsi-read"));
        Arc::new(Target {
            lun: scsi::LogicalUnit::new(device, &id),
            config,
            workers,
            readers,
            counters: Counters::default(),
            next_tsih: AtomicU16::new(1),
            conns: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            tcp_last: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
        })
    }

    /// Closes every connection. Their threads finish the commands in flight
    /// and exit; [`Target::connections`] drops to zero when they have.
    pub fn disconnect_all(&self) {
        for s in self.conns.lock().unwrap_or_else(|e| e.into_inner()).values() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// The counters of the commands run on the worker pools.
    pub fn stats(&self) -> TargetStats {
        TargetStats {
            commands: self.counters.commands.load(Ordering::Relaxed),
            command_ns: self.counters.command_ns.load(Ordering::Relaxed),
            queued_ns: self.counters.queued_ns.load(Ordering::Relaxed),
            reads: self.counters.reads.load(Ordering::Relaxed),
            read_queued_ns: self.counters.read_queued_ns.load(Ordering::Relaxed),
        }
    }

    /// Where the connections' time went: pauses, waits for the writer,
    /// sends. The maxima cover the time since the previous call, so only
    /// one caller (the statistics line) should use this.
    pub fn wire_stats(&self) -> wire::WireStats {
        self.counters.wire.snapshot()
    }

    /// For each open connection, what its TCP stack reports, with what
    /// grew since the previous call (Windows; empty elsewhere).
    pub fn tcp_report(&self) -> Vec<String> {
        let conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        let mut last = self.tcp_last.lock().unwrap_or_else(|e| e.into_inner());
        last.retain(|id, _| conns.contains_key(id));
        let mut out = Vec::new();
        for (id, s) in conns.iter() {
            if let Ok(info) = wire::tcp_info(s) {
                let peer = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                out.push(format!("{} {}", peer, info.describe(last.get(id))));
                last.insert(*id, info);
            }
        }
        out
    }

    /// Connections whose threads are still running.
    pub fn connections(&self) -> usize {
        self.conns.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Ends a connection's part in a session that several connections may
    /// share: the leading connection closes the session to new ones; an
    /// added connection frees its place.
    pub(crate) fn leave_session(&self, tsih: u16, leading: bool) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if leading {
            sessions.remove(&tsih);
        } else if let Some(s) = sessions.get_mut(&tsih) {
            s.connections = s.connections.saturating_sub(1);
        }
    }

    /// A new nonzero target session identifying handle.
    pub fn alloc_tsih(&self) -> u16 {
        loop {
            let t = self.next_tsih.fetch_add(1, Ordering::Relaxed);
            if t != 0 {
                return t;
            }
        }
    }

    /// The largest Expected Data Transfer Length a valid command can carry.
    pub fn max_edtl(&self) -> usize {
        let bs = self.lun.device().block_size() as usize;
        (self.lun.max_transfer_blocks as usize * bs).max(1 << 20)
    }
}

/// Accepts connections until the listener fails, one thread per connection.
pub fn serve(listener: TcpListener, target: Arc<Target>) -> std::io::Result<()> {
    serve_until(listener, target, Arc::new(AtomicBool::new(false)))
}

/// Like [`serve`], but returns once `stop` is set. The flag is checked
/// after each accepted connection, so connect to the listener to wake it.
pub fn serve_until(listener: TcpListener, target: Arc<Target>, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                warn!("accept failed: {}", e);
                continue;
            }
        };
        let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
        // Which process owns the other end (Windows only).
        let owner = peer::remote_owner_pid(&stream);
        match &owner {
            Ok(pid) => info!("connection from {} (process {})", peer, pid),
            Err(_) => debug!("connection from {}", peer),
        }
        if let Some(pids) = &target.config.allowed_peer_pids {
            let verdict = match owner {
                Ok(pid) => peer::check_owner(pid, pids, &target.config.allowed_peer_services),
                Err(e) => Err(format!("cannot tell which process owns it: {}", e)),
            };
            match verdict {
                Ok(why) => debug!("accepting the connection from {}: {}", peer, why),
                Err(why) => {
                    warn!("refusing the connection from {}: {}", peer, why);
                    continue;
                }
            }
        }
        let id = target.next_conn.fetch_add(1, Ordering::Relaxed);
        if let Ok(c) = stream.try_clone() {
            target.conns.lock().unwrap_or_else(|e| e.into_inner()).insert(id, c);
        }
        let registered = Registered { target: target.clone(), id };
        std::thread::Builder::new().name("iscsi-conn".into()).spawn(move || {
            if let Err(e) = conn::run(stream, registered.target.clone()) {
                info!("{}: connection ended: {}", peer, e);
            }
            drop(registered);
        })?;
    }
    Ok(())
}

/// Removes a connection from [`Target::connections`] when its thread ends,
/// even by a panic.
struct Registered {
    target: Arc<Target>,
    id: u64,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.target.conns.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
    }
}
