//! Serves the engine's disk to the operating system's own NFS client as one
//! file in one directory: NFSv3 (RFC 1813) and its MOUNT protocol, over ONC
//! RPC (RFC 5531) on a stream socket, a Unix socket that only root can open.
//!
//! The file, `disk.img`, is the disk: its size is the disk's size, and its
//! bytes are the disk's bytes. Nothing can be made, removed or renamed, and
//! only root (AUTH_SYS uid 0) may read or write the file. The attributes
//! never change, not even the times, so the client keeps what it has cached
//! across a restart of this server.
//!
//! Reads go to workers of their own and writes and commits to others, as in
//! the NBD server; every other request is answered by the thread that read
//! it, so the client always hears back at once. A request that finds the NAS
//! away for now (the engine's NasWaiting, after `nas_wait`) is answered "try
//! later" (NFS3ERR_JUKEBOX): the client sends it again after 4 seconds, then
//! after up to 30, and with the `mutejukebox` mount option it never calls the
//! server unresponsive (holding the request instead would, after 30 seconds
//! without an answer, and could put up a dialog that offers to disconnect).
//! Once the engine gives up on the NAS (NasDown) the request fails (EIO).
//!
//! Unstable writes are answered once they are in the write log, which keeps
//! them through a crash of this program: the write verifier stays the same
//! for as long as the machine runs with the same volume and cache, so a
//! serve started after a crash takes over the mount, and the client need
//! not send again the writes it had not committed yet.

use super::xdr::{pad, Dec, Enc, Short};
use iscsi_target::pdu::write_all_vectored;
use iscsi_target::{debug, warn, TargetStats};
use nasdisk_engine::align::{AlignedBuf, BufPool};
use nasdisk_engine::{fault_of, Engine, Fault};
use std::collections::{BTreeSet, VecDeque};
use std::io::{self, BufReader, IoSlice, Read};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

pub(crate) const NFS_PROG: u32 = 100_003;
pub(crate) const MOUNT_PROG: u32 = 100_005;

/// The one file, in the one exported directory.
pub(crate) const FILE_NAME: &str = "disk.img";
/// The exported directory, as the mount names it.
pub(crate) const EXPORT: &str = "/nasdisk";

/// The largest read or write, as FSINFO tells the client (the most Apple's
/// client uses).
pub(crate) const MAX_IO: u32 = 1 << 20;

/// The write size FSINFO prefers, which caps the client's writes: Apple's
/// client builds each write in the kernel's scarce 16 KB network buffers
/// (see the mount options in mac.rs).
pub(crate) const WRITE_PREF: u32 = 128 << 10;

/// The largest RPC record taken: a write of MAX_IO with its header.
const MAX_RECORD: usize = MAX_IO as usize + (64 << 10);

/// Records up to this size come from the small buffer pool.
const SMALL_RECORD: usize = 64 << 10;

/// Write data the readers may hold before they wait for the workers.
const MAX_QUEUED_BYTES: usize = 256 << 20;

const SECTOR: u64 = 512;

const NFS3_OK: u32 = 0;
const NFS3ERR_NOENT: u32 = 2;
const NFS3ERR_IO: u32 = 5;
const NFS3ERR_ACCES: u32 = 13;
const NFS3ERR_NOTDIR: u32 = 20;
const NFS3ERR_ISDIR: u32 = 21;
const NFS3ERR_INVAL: u32 = 22;
const NFS3ERR_FBIG: u32 = 27;
const NFS3ERR_STALE: u32 = 70;
const NFS3ERR_BADHANDLE: u32 = 10_001;
const NFS3ERR_JUKEBOX: u32 = 10_008;

const UNSTABLE: u32 = 0;
const FILE_SYNC: u32 = 2;

const PROC_GETATTR: u32 = 1;
const PROC_SETATTR: u32 = 2;
const PROC_LOOKUP: u32 = 3;
const PROC_ACCESS: u32 = 4;
const PROC_READLINK: u32 = 5;
const PROC_READ: u32 = 6;
const PROC_WRITE: u32 = 7;
const PROC_RENAME: u32 = 14;
const PROC_LINK: u32 = 15;
const PROC_READDIR: u32 = 16;
const PROC_READDIRPLUS: u32 = 17;
const PROC_FSSTAT: u32 = 18;
const PROC_FSINFO: u32 = 19;
const PROC_PATHCONF: u32 = 20;
const PROC_COMMIT: u32 = 21;

const ACCESS_READ: u32 = 0x01;
const ACCESS_LOOKUP: u32 = 0x02;
const ACCESS_MODIFY: u32 = 0x04;
const ACCESS_EXTEND: u32 = 0x08;
const ACCESS_EXECUTE: u32 = 0x20;

const AUTH_NONE: u32 = 0;
const AUTH_SYS: u32 = 1;
const AUTH_TOOWEAK: u32 = 5;

const ROOT_ID: u64 = 1;
const FILE_ID: u64 = 2;

/// 2026-01-01, the time of every attribute.
const TIME: u32 = 1_767_225_600;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the client knows the disk by: its file handles, its file system id
/// and its write verifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    /// The first half of every file handle: a handle of another volume is
    /// stale here.
    pub key: [u8; 8],
    pub fsid: u64,
    /// Changes when writes the client was told are in may have been lost.
    pub verifier: [u8; 8],
}

impl Identity {
    /// The identity of a volume served from a cache, while the machine runs
    /// the boot that `boot` names.
    pub(crate) fn new(volume: &[u8; 16], cache: &[u8; 16], boot: &[u8]) -> Identity {
        let mut key = [0u8; 8];
        key.copy_from_slice(&volume[..8]);
        let mut h = Fnv::new();
        h.add(b"nasdisk write verifier");
        h.add(boot);
        h.add(volume);
        h.add(cache);
        Identity { key, fsid: u64::from_be_bytes(volume[8..].try_into().unwrap()), verifier: h.0.to_be_bytes() }
    }
}

/// FNV-1a, 64 bits.
struct Fnv(u64);

impl Fnv {
    fn new() -> Fnv {
        Fnv(0xcbf2_9ce4_8422_2325)
    }

    fn add(&mut self, b: &[u8]) {
        for &x in b {
            self.0 = (self.0 ^ x as u64).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// A data request, decoded by the reader for a worker.
enum Op {
    Read {
        off: u64,
        count: u32,
    },
    /// The data is `rec[at..at + len]`.
    Write {
        off: u64,
        stable: u32,
        at: usize,
        len: usize,
    },
    Commit,
}

struct Call {
    conn: Arc<Conn>,
    xid: u32,
    op: Op,
    /// The record, which holds a write's data.
    rec: AlignedBuf,
    received: Instant,
}

/// A queue of calls for one group of workers.
struct Queue {
    q: Mutex<(VecDeque<Call>, bool)>,
    cv: Condvar,
}

impl Queue {
    fn new() -> Queue {
        Queue { q: Mutex::new((VecDeque::new(), false)), cv: Condvar::new() }
    }

    fn push(&self, c: Call) {
        lock(&self.q).0.push_back(c);
        self.cv.notify_one();
    }

    /// The next call, or `None` once closed and empty.
    fn pop(&self) -> Option<Call> {
        let mut g = lock(&self.q);
        loop {
            if let Some(c) = g.0.pop_front() {
                return Some(c);
            }
            if g.1 {
                return None;
            }
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close(&self) {
        let mut g = lock(&self.q);
        g.1 = true;
        // Calls not taken yet are not answered: the client sends them
        // again on its next connection.
        g.0.clear();
        drop(g);
        self.cv.notify_all();
    }
}

/// One client connection.
struct Conn {
    sock: UnixStream,
    /// Serializes replies.
    writer: Mutex<()>,
}

impl Conn {
    fn send(&self, parts: &mut [IoSlice<'_>]) -> io::Result<()> {
        let _g = lock(&self.writer);
        let mut w = &self.sock;
        write_all_vectored(&mut w, parts)
    }
}

#[derive(Default)]
struct Counters {
    commands: AtomicU64,
    command_ns: AtomicU64,
    queued_ns: AtomicU64,
    reads: AtomicU64,
    read_queued_ns: AtomicU64,
    errors: AtomicU64,
    jukebox: AtomicU64,
    connections: AtomicU64,
}

struct Shared {
    engine: Arc<Engine>,
    size: u64,
    id: Identity,
    reads: Queue,
    others: Queue,
    /// Data requests taken and not yet answered.
    in_flight: AtomicUsize,
    /// Bytes of write records waiting for a worker, and its condition.
    queued: Mutex<usize>,
    queued_cv: Condvar,
    stopping: AtomicBool,
    conns: Mutex<Vec<Arc<Conn>>>,
    small: BufPool,
    large: BufPool,
    /// A write that does not cover whole sectors reads, merges and writes
    /// them, with every other write kept out meanwhile.
    order: RwLock<()>,
    /// Users refused so far, each logged once.
    refused: Mutex<BTreeSet<u32>>,
    n: Counters,
}

/// The NFS server of one disk.
pub(crate) struct Server {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    /// The listener's thread and socket path, when it listens.
    listener: Option<(JoinHandle<()>, PathBuf)>,
    readers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl Server {
    /// Serves the engine's disk with `workers` threads for reads and as many
    /// for writes and commits. Connections come from [`Server::listen`] or
    /// [`Server::connection`].
    pub(crate) fn start(engine: Arc<Engine>, id: Identity, workers: usize) -> io::Result<Server> {
        let shared = Arc::new(Shared {
            size: engine.virtual_size(),
            engine,
            id,
            reads: Queue::new(),
            others: Queue::new(),
            in_flight: AtomicUsize::new(0),
            queued: Mutex::new(0),
            queued_cv: Condvar::new(),
            stopping: AtomicBool::new(false),
            conns: Mutex::new(Vec::new()),
            small: BufPool::new(256, SMALL_RECORD),
            large: BufPool::new(64, MAX_RECORD),
            order: RwLock::new(()),
            refused: Mutex::new(BTreeSet::new()),
            n: Counters::default(),
        });
        let mut threads = Vec::new();
        for i in 0..workers.max(1) * 2 {
            let sh = shared.clone();
            let (name, reads) = if i % 2 == 0 { ("nfs-read", true) } else { ("nfs-exec", false) };
            threads.push(
                thread::Builder::new()
                    .name(name.into())
                    .spawn(move || work(&sh, if reads { &sh.reads } else { &sh.others }))?,
            );
        }
        Ok(Server { shared, workers: threads, listener: None, readers: Arc::new(Mutex::new(Vec::new())) })
    }

    /// Accepts connections on `listener`, bound at `path`.
    pub(crate) fn listen(&mut self, listener: UnixListener, path: PathBuf) -> io::Result<()> {
        let (sh, readers) = (self.shared.clone(), self.readers.clone());
        let t = thread::Builder::new().name("nfs-accept".into()).spawn(move || {
            for s in listener.incoming() {
                if sh.stopping.load(Relaxed) {
                    break;
                }
                match s {
                    Ok(s) => match start_reader(&sh, s) {
                        Ok(t) => lock(&readers).push(t),
                        Err(e) => warn!("cannot serve an NFS connection: {e}"),
                    },
                    Err(e) => {
                        warn!("accepting an NFS connection failed: {e}");
                        thread::sleep(std::time::Duration::from_millis(100));
                    }
                }
            }
        })?;
        self.listener = Some((t, path));
        Ok(())
    }

    /// Serves one connection made elsewhere (the tests' socket pairs).
    #[cfg(test)]
    pub(crate) fn connection(&self, s: UnixStream) -> io::Result<()> {
        let t = start_reader(&self.shared, s)?;
        lock(&self.readers).push(t);
        Ok(())
    }

    pub(crate) fn stats(&self) -> TargetStats {
        let n = &self.shared.n;
        TargetStats {
            commands: n.commands.load(Relaxed),
            command_ns: n.command_ns.load(Relaxed),
            queued_ns: n.queued_ns.load(Relaxed),
            reads: n.reads.load(Relaxed),
            read_queued_ns: n.read_queued_ns.load(Relaxed),
        }
    }

    /// Data requests taken and not yet answered.
    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> usize {
        self.shared.in_flight.load(Relaxed)
    }

    /// Requests that failed, and requests answered "try later" because the
    /// NAS was away.
    pub(crate) fn errors_and_retries(&self) -> (u64, u64) {
        (self.shared.n.errors.load(Relaxed), self.shared.n.jukebox.load(Relaxed))
    }

    /// Connections made so far.
    pub(crate) fn connections(&self) -> u64 {
        self.shared.n.connections.load(Relaxed)
    }

    /// Stops serving: closes every connection, and waits for the threads.
    /// Requests not answered yet stay unanswered; a client that is still
    /// mounted sends them again to the next server. Dropping the server
    /// does the same.
    pub(crate) fn stop(self) {}

    fn shut(&mut self) {
        let sh = &self.shared;
        sh.stopping.store(true, Relaxed);
        if let Some((t, path)) = self.listener.take() {
            // Wakes the accepting thread, which then sees the flag.
            let _ = UnixStream::connect(&path);
            let _ = t.join();
        }
        for c in lock(&sh.conns).drain(..) {
            let _ = c.sock.shutdown(Shutdown::Both);
        }
        sh.reads.close();
        sh.others.close();
        sh.queued_cv.notify_all();
        let readers: Vec<_> = lock(&self.readers).drain(..).collect();
        for t in readers.into_iter().chain(self.workers.drain(..)) {
            let _ = t.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shut();
    }
}

/// Socket buffers for each connection: macOS gives local sockets 8 KiB,
/// so a 1 MiB read or write would move in 128 steps, and a reply would
/// wait whenever the client had not yet read the ones before it.
const SOCKET_BUFFER: i32 = 4 << 20;

fn big_buffers(s: &UnixStream) {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const std::ffi::c_void, len: u32) -> i32;
    }
    #[cfg(target_os = "linux")]
    const OPTS: (i32, [i32; 2]) = (1, [7, 8]);
    #[cfg(not(target_os = "linux"))]
    const OPTS: (i32, [i32; 2]) = (0xffff, [0x1001, 0x1002]);
    for name in OPTS.1 {
        // SAFETY: an open descriptor and a pointer to an int of the length
        // given. A smaller limit than asked for is fine.
        unsafe { setsockopt(s.as_raw_fd(), OPTS.0, name, (&SOCKET_BUFFER as *const i32).cast(), 4) };
    }
}

fn start_reader(sh: &Arc<Shared>, s: UnixStream) -> io::Result<JoinHandle<()>> {
    big_buffers(&s);
    let conn = Arc::new(Conn { sock: s.try_clone()?, writer: Mutex::new(()) });
    sh.n.connections.fetch_add(1, Relaxed);
    lock(&sh.conns).push(conn.clone());
    if sh.stopping.load(Relaxed) {
        let _ = conn.sock.shutdown(Shutdown::Both);
    }
    let sh = sh.clone();
    thread::Builder::new().name("nfs-rx".into()).spawn(move || {
        let why = receive(&sh, &conn, s);
        debug!("NFS connection ended: {why}");
        let _ = conn.sock.shutdown(Shutdown::Both);
        lock(&sh.conns).retain(|c| !Arc::ptr_eq(c, &conn));
    })
}

/// Reads and handles calls until the connection ends; returns why it did.
fn receive(sh: &Arc<Shared>, conn: &Arc<Conn>, s: UnixStream) -> String {
    let mut rd = BufReader::with_capacity(64 << 10, s);
    loop {
        let rec = match read_record(&mut rd, sh) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return "the client closed it".into(),
            Err(e) => return format!("reading a call failed: {e}"),
        };
        if sh.stopping.load(Relaxed) {
            return "the server is stopping".into();
        }
        if let Err(e) = sh.handle(conn, rec) {
            return e.to_string();
        }
    }
}

/// One RPC record, from its fragments (RFC 5531, record marking).
fn read_record(rd: &mut impl Read, sh: &Shared) -> io::Result<AlignedBuf> {
    let mut out: Option<AlignedBuf> = None;
    loop {
        let mut h = [0u8; 4];
        rd.read_exact(&mut h)?;
        let h = u32::from_be_bytes(h);
        let len = (h & 0x7fff_ffff) as usize;
        let have = out.as_ref().map_or(0, |b| b.len());
        if have + len > MAX_RECORD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("an RPC record of {} bytes", have + len)));
        }
        match &mut out {
            None => {
                let mut b = if len <= SMALL_RECORD { sh.small.take(len) } else { sh.large.take(len) };
                rd.read_exact(&mut b)?;
                out = Some(b);
            }
            Some(b) => {
                b.set_len(have + len);
                rd.read_exact(&mut b[have..])?;
            }
        }
        if h & 0x8000_0000 != 0 {
            return Ok(out.unwrap_or_default());
        }
    }
}

/// The start of a reply: record mark (set by [`finish`]), xid, an accepted
/// reply with no verifier, and `stat`.
fn accepted(xid: u32, stat: u32) -> Enc {
    let mut e = Enc::new();
    e.u32(0).u32(xid).u32(1).u32(0).u32(AUTH_NONE).u32(0).u32(stat);
    e
}

/// Sets the record mark of a reply whose `data` (padded) follows `head`.
fn finish(head: &mut Enc, data: usize) {
    let len = head.buf.len() - 4 + data + pad(data).len();
    head.buf[..4].copy_from_slice(&(0x8000_0000 | len as u32).to_be_bytes());
}

fn send(conn: &Conn, mut head: Enc, data: &[u8]) -> io::Result<()> {
    finish(&mut head, data.len());
    if data.is_empty() {
        conn.send(&mut [IoSlice::new(&head.buf)])
    } else {
        conn.send(&mut [IoSlice::new(&head.buf), IoSlice::new(data), IoSlice::new(pad(data.len()))])
    }
}

/// A call's header.
struct Head {
    xid: u32,
    prog: u32,
    vers: u32,
    procedure: u32,
    /// AUTH_SYS's uid; none for AUTH_NONE.
    uid: Option<u32>,
    /// Where the arguments start.
    args: usize,
}

enum Header {
    Call(Head),
    /// Refused before the program saw it; the reply is ready.
    Refused(Enc),
    /// Not a call (a reply, say): ignored.
    Other,
}

fn parse_head(rec: &[u8]) -> Result<Header, Short> {
    let mut d = Dec::new(rec);
    let xid = d.u32()?;
    if d.u32()? != 0 {
        return Ok(Header::Other);
    }
    if d.u32()? != 2 {
        // MSG_DENIED, RPC_MISMATCH, versions 2 to 2.
        let mut e = Enc::new();
        e.u32(0).u32(xid).u32(1).u32(1).u32(0).u32(2).u32(2);
        return Ok(Header::Refused(e));
    }
    let (prog, vers, procedure) = (d.u32()?, d.u32()?, d.u32()?);
    let flavor = d.u32()?;
    let body = d.opaque(400)?;
    d.u32()?;
    d.opaque(400)?;
    let uid = match flavor {
        AUTH_NONE => None,
        AUTH_SYS => {
            let mut b = Dec::new(body);
            b.u32()?; // stamp
            b.opaque(255)?; // machine name
            Some(b.u32()?)
        }
        _ => {
            // MSG_DENIED, AUTH_ERROR.
            let mut e = Enc::new();
            e.u32(0).u32(xid).u32(1).u32(1).u32(1).u32(AUTH_TOOWEAK);
            return Ok(Header::Refused(e));
        }
    };
    Ok(Header::Call(Head { xid, prog, vers, procedure, uid, args: d.pos() }))
}

/// The NFS status for an error of the engine.
fn status_of(e: &io::Error) -> u32 {
    match (fault_of(e), e.kind()) {
        (Some(Fault::NasWaiting), _) => NFS3ERR_JUKEBOX,
        (None, io::ErrorKind::InvalidInput) => NFS3ERR_INVAL,
        _ => NFS3ERR_IO,
    }
}

impl Shared {
    fn handle(&self, conn: &Arc<Conn>, rec: AlignedBuf) -> io::Result<()> {
        let head = match parse_head(&rec) {
            Ok(Header::Call(h)) => h,
            Ok(Header::Refused(e)) => {
                self.recycle(rec);
                return send(conn, e, &[]);
            }
            Ok(Header::Other) => {
                self.recycle(rec);
                return Ok(());
            }
            Err(Short) => return Err(io::Error::new(io::ErrorKind::InvalidData, "a call with a broken header")),
        };
        let xid = head.xid;
        let reply = match (head.prog, head.vers) {
            (NFS_PROG, 3) if matches!(head.procedure, PROC_READ | PROC_WRITE | PROC_COMMIT) => {
                return self.take_data_call(conn, &head, rec);
            }
            (NFS_PROG, 3) => self.nfs(head.procedure, &rec[head.args..], head.uid),
            (MOUNT_PROG, 3) => self.mount(head.procedure, &rec[head.args..], head.uid),
            (NFS_PROG, _) | (MOUNT_PROG, _) => {
                self.recycle(rec);
                let mut e = accepted(xid, 2); // PROG_MISMATCH, versions 3 to 3
                e.u32(3).u32(3);
                return send(conn, e, &[]);
            }
            _ => {
                self.recycle(rec);
                return send(conn, accepted(xid, 1), &[]); // PROG_UNAVAIL
            }
        };
        self.recycle(rec);
        let e = match reply {
            Ok(Some(body)) => {
                let mut e = accepted(xid, 0);
                e.buf.extend_from_slice(&body.buf);
                e
            }
            Ok(None) => accepted(xid, 3), // PROC_UNAVAIL
            Err(Short) => {
                self.n.errors.fetch_add(1, Relaxed);
                accepted(xid, 4) // GARBAGE_ARGS
            }
        };
        send(conn, e, &[])
    }

    fn recycle(&self, rec: AlignedBuf) {
        if rec.capacity() <= SMALL_RECORD {
            self.small.put(rec);
        } else {
            self.large.put(rec);
        }
    }

    /// Whether `uid` may use the disk (root only); logs each other user once.
    fn allowed(&self, uid: Option<u32>) -> bool {
        if uid == Some(0) {
            return true;
        }
        let who = uid.unwrap_or(u32::MAX);
        if lock(&self.refused).insert(who) {
            match uid {
                Some(u) => warn!("refused the disk to uid {u}: only root may use it"),
                None => warn!("refused the disk to a call without credentials: only root may use it"),
            }
        }
        false
    }

    fn handle_of(&self, id: u64) -> [u8; 16] {
        let mut h = [0u8; 16];
        h[..8].copy_from_slice(&self.id.key);
        h[8..].copy_from_slice(&id.to_be_bytes());
        h
    }

    /// The object a file handle names, or the status that says why none.
    fn id_of(&self, fh: &[u8]) -> Result<u64, u32> {
        if fh.len() != 16 {
            return Err(NFS3ERR_BADHANDLE);
        }
        let id = u64::from_be_bytes(fh[8..].try_into().unwrap());
        if fh[..8] != self.id.key || !(id == ROOT_ID || id == FILE_ID) {
            return Err(NFS3ERR_STALE);
        }
        Ok(id)
    }

    // ----- attributes -----------------------------------------------------

    fn fattr(&self, e: &mut Enc, id: u64) {
        let dir = id == ROOT_ID;
        let size = if dir { 4096 } else { self.size };
        e.u32(if dir { 2 } else { 1 }) // NF3DIR or NF3REG
            .u32(if dir { 0o700 } else { 0o600 })
            .u32(if dir { 2 } else { 1 })
            .u32(0) // uid root
            .u32(0) // gid wheel
            .u64(size)
            .u64(size)
            .u32(0)
            .u32(0)
            .u64(self.id.fsid)
            .u64(id);
        for _ in 0..3 {
            e.u32(TIME).u32(0);
        }
    }

    fn post_attr(&self, e: &mut Enc, id: Option<u64>) {
        match id {
            Some(id) => {
                e.bool(true);
                self.fattr(e, id);
            }
            None => {
                e.bool(false);
            }
        }
    }

    /// wcc_data: the attributes before and after, which never differ.
    fn wcc(&self, e: &mut Enc, id: Option<u64>) {
        match id {
            Some(id) => {
                let size = if id == ROOT_ID { 4096 } else { self.size };
                e.bool(true).u64(size).u32(TIME).u32(0).u32(TIME).u32(0);
            }
            None => {
                e.bool(false);
            }
        }
        self.post_attr(e, id);
    }

    // ----- MOUNT ----------------------------------------------------------

    fn mount(&self, p: u32, args: &[u8], uid: Option<u32>) -> Result<Option<Enc>, Short> {
        let mut d = Dec::new(args);
        let mut r = Enc::new();
        match p {
            0 => {}
            1 => {
                // MNT(dirpath): the one export, whatever the path.
                d.opaque(1024)?;
                if self.allowed(uid) {
                    r.u32(0).opaque(&self.handle_of(ROOT_ID)).u32(1).u32(AUTH_SYS);
                } else {
                    r.u32(NFS3ERR_ACCES);
                }
            }
            2 => {
                r.bool(false); // DUMP: nobody is listed
            }
            3 => {
                d.opaque(1024)?; // UMNT
            }
            4 => {} // UMNTALL
            5 => {
                // EXPORT: one directory, no groups.
                r.bool(true).opaque(EXPORT.as_bytes()).bool(false).bool(false);
            }
            _ => return Ok(None),
        }
        Ok(Some(r))
    }

    // ----- NFS, everything but the data -----------------------------------

    fn nfs(&self, p: u32, args: &[u8], uid: Option<u32>) -> Result<Option<Enc>, Short> {
        let mut d = Dec::new(args);
        let mut r = Enc::new();
        match p {
            0 => {}
            PROC_GETATTR => match self.id_of(d.opaque(64)?) {
                Ok(id) => {
                    r.u32(NFS3_OK);
                    self.fattr(&mut r, id);
                }
                Err(s) => {
                    r.u32(s);
                }
            },
            PROC_SETATTR => {
                // SETATTR(fh, sattr3, guard): only the size can matter, and
                // it cannot change; mode, owner and times are ignored.
                let id = self.id_of(d.opaque(64)?);
                let size = sattr_size(&mut d)?;
                if d.bool()? {
                    d.u32()?;
                    d.u32()?;
                }
                let status = match id {
                    Err(s) => s,
                    Ok(_) if !self.allowed(uid) => NFS3ERR_ACCES,
                    Ok(id) if size.is_some_and(|s| id != FILE_ID || s != self.size) => NFS3ERR_INVAL,
                    Ok(_) => NFS3_OK,
                };
                r.u32(status);
                self.wcc(&mut r, id.ok());
            }
            PROC_LOOKUP => {
                let dir = self.id_of(d.opaque(64)?);
                let name = d.opaque(255)?;
                match dir {
                    Ok(ROOT_ID) => {
                        let found = match name {
                            b"." | b".." => Some(ROOT_ID),
                            n if n == FILE_NAME.as_bytes() => Some(FILE_ID),
                            _ => None,
                        };
                        match found {
                            Some(id) => {
                                r.u32(NFS3_OK).opaque(&self.handle_of(id));
                                self.post_attr(&mut r, Some(id));
                                self.post_attr(&mut r, Some(ROOT_ID));
                            }
                            None => {
                                r.u32(NFS3ERR_NOENT);
                                self.post_attr(&mut r, Some(ROOT_ID));
                            }
                        }
                    }
                    Ok(id) => {
                        r.u32(NFS3ERR_NOTDIR);
                        self.post_attr(&mut r, Some(id));
                    }
                    Err(s) => {
                        r.u32(s);
                        self.post_attr(&mut r, None);
                    }
                }
            }
            PROC_ACCESS => {
                let id = self.id_of(d.opaque(64)?);
                let want = d.u32()?;
                match id {
                    Ok(id) => {
                        let allowed = match (self.allowed(uid), id) {
                            (false, _) => 0,
                            (true, ROOT_ID) => ACCESS_READ | ACCESS_LOOKUP | ACCESS_EXECUTE,
                            (true, _) => ACCESS_READ | ACCESS_MODIFY | ACCESS_EXTEND,
                        };
                        r.u32(NFS3_OK);
                        self.post_attr(&mut r, Some(id));
                        r.u32(want & allowed);
                    }
                    Err(s) => {
                        r.u32(s);
                        self.post_attr(&mut r, None);
                    }
                }
            }
            PROC_READLINK => {
                // Nothing here is a link.
                let id = self.id_of(d.opaque(64)?);
                r.u32(id.map_or_else(|s| s, |_| NFS3ERR_INVAL));
                self.post_attr(&mut r, id.ok());
            }
            8..=13 => {
                // CREATE, MKDIR, SYMLINK, MKNOD, REMOVE, RMDIR: refused, with
                // the directory's wcc_data.
                r.u32(NFS3ERR_ACCES);
                self.wcc(&mut r, None);
            }
            PROC_RENAME => {
                r.u32(NFS3ERR_ACCES);
                self.wcc(&mut r, None);
                self.wcc(&mut r, None);
            }
            PROC_LINK => {
                r.u32(NFS3ERR_ACCES);
                self.post_attr(&mut r, None);
                self.wcc(&mut r, None);
            }
            PROC_READDIR | PROC_READDIRPLUS => {
                let dir = self.id_of(d.opaque(64)?);
                let cookie = d.u64()?;
                d.fixed(8)?;
                let plus = p == PROC_READDIRPLUS;
                match dir {
                    Ok(ROOT_ID) => {
                        r.u32(NFS3_OK);
                        self.post_attr(&mut r, Some(ROOT_ID));
                        r.fixed(&[0u8; 8]);
                        let entries: [(u64, &[u8], u64); 3] =
                            [(ROOT_ID, b".", 1), (ROOT_ID, b"..", 2), (FILE_ID, FILE_NAME.as_bytes(), 3)];
                        for (id, name, ck) in entries {
                            if ck <= cookie {
                                continue;
                            }
                            r.bool(true).u64(id).opaque(name).u64(ck);
                            if plus {
                                self.post_attr(&mut r, Some(id));
                                r.bool(true).opaque(&self.handle_of(id));
                            }
                        }
                        r.bool(false).bool(true); // no more entries; eof
                    }
                    Ok(id) => {
                        r.u32(NFS3ERR_NOTDIR);
                        self.post_attr(&mut r, Some(id));
                    }
                    Err(s) => {
                        r.u32(s);
                        self.post_attr(&mut r, None);
                    }
                }
            }
            PROC_FSSTAT | PROC_FSINFO | PROC_PATHCONF => {
                let id = self.id_of(d.opaque(64)?);
                if let Err(s) = id {
                    r.u32(s);
                    self.post_attr(&mut r, None);
                    return Ok(Some(r));
                }
                r.u32(NFS3_OK);
                self.post_attr(&mut r, id.ok());
                match p {
                    // Bytes total, free and available; files likewise; the
                    // attributes never change by themselves.
                    PROC_FSSTAT => {
                        r.u64(self.size * 2).u64(self.size).u64(self.size).u64(16).u64(0).u64(0).u32(0);
                    }
                    PROC_FSINFO => {
                        r.u32(MAX_IO).u32(MAX_IO).u32(4096); // rtmax, rtpref, rtmult
                        r.u32(MAX_IO).u32(WRITE_PREF).u32(4096); // wtmax, wtpref, wtmult
                        r.u32(8192).u64(self.size).u32(0).u32(1); // dtpref, maxfilesize, time_delta
                        r.u32(0x08 | 0x10); // FSF3_HOMOGENEOUS | FSF3_CANSETTIME
                    }
                    _ => {
                        // linkmax, name_max, no_trunc, chown_restricted,
                        // case_insensitive, case_preserving
                        r.u32(1).u32(255).bool(true).bool(true).bool(false).bool(true);
                    }
                }
            }
            _ => return Ok(None),
        }
        Ok(Some(r))
    }

    // ----- NFS data -------------------------------------------------------

    /// Decodes a READ, WRITE or COMMIT and queues it for a worker, or
    /// answers it at once when it cannot be done.
    fn take_data_call(&self, conn: &Arc<Conn>, head: &Head, rec: AlignedBuf) -> io::Result<()> {
        let xid = head.xid;
        let decoded = (|| -> Result<Result<Op, (u32, Option<u64>)>, Short> {
            let mut d = Dec::new(&rec[head.args..]);
            let id = self.id_of(d.opaque(64)?);
            let op = match head.procedure {
                PROC_READ => Op::Read { off: d.u64()?, count: d.u32()? },
                PROC_WRITE => {
                    let off = d.u64()?;
                    let _count = d.u32()?;
                    let stable = d.u32()?;
                    let len = d.u32()? as usize;
                    let at = head.args + d.pos();
                    if len > MAX_IO as usize {
                        return Err(Short);
                    }
                    d.fixed(len)?;
                    Op::Write { off, stable, at, len }
                }
                _ => {
                    d.u64()?;
                    d.u32()?;
                    Op::Commit
                }
            };
            Ok(match id {
                Err(s) => Err((s, None)),
                Ok(id) if !self.allowed(head.uid) => Err((NFS3ERR_ACCES, Some(id))),
                Ok(ROOT_ID) => Err((NFS3ERR_ISDIR, Some(ROOT_ID))),
                Ok(id) => match op {
                    Op::Write { off, len, .. } if !off.checked_add(len as u64).is_some_and(|e| e <= self.size) => {
                        Err((NFS3ERR_FBIG, Some(id)))
                    }
                    op => Ok(op),
                },
            })
        })();
        let op = match decoded {
            Ok(Ok(op)) => op,
            Ok(Err((status, id))) => {
                self.recycle(rec);
                let mut e = accepted(xid, 0);
                e.u32(status);
                if head.procedure == PROC_READ {
                    self.post_attr(&mut e, id);
                } else {
                    self.wcc(&mut e, id);
                }
                return send(conn, e, &[]);
            }
            Err(Short) => {
                self.recycle(rec);
                self.n.errors.fetch_add(1, Relaxed);
                return send(conn, accepted(xid, 4), &[]);
            }
        };
        let call = Call { conn: conn.clone(), xid, op, rec, received: Instant::now() };
        if let Op::Write { len, .. } = call.op {
            // Wait while the workers have much write data to get through.
            let mut q = lock(&self.queued);
            while *q > MAX_QUEUED_BYTES && !self.stopping.load(Relaxed) {
                q = self.queued_cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            *q += len;
        }
        self.in_flight.fetch_add(1, Relaxed);
        if matches!(call.op, Op::Read { .. }) {
            self.reads.push(call);
        } else {
            self.others.push(call);
        }
        Ok(())
    }

    /// Reads `n` bytes at `off` into `buf`, which need not be sector-aligned.
    fn read_at(&self, off: u64, n: usize, buf: &mut AlignedBuf) -> io::Result<()> {
        buf.set_len(n);
        if n == 0 {
            return Ok(());
        }
        let end = off + n as u64;
        if off % SECTOR == 0 && end % SECTOR == 0 {
            return self.engine.read(off, buf);
        }
        let (a0, a1) = (off / SECTOR * SECTOR, end.div_ceil(SECTOR) * SECTOR);
        let mut t = self.large.take((a1 - a0) as usize);
        let r = self.engine.read(a0, &mut t);
        if r.is_ok() {
            buf.copy_from_slice(&t[(off - a0) as usize..(end - a0) as usize]);
        }
        self.large.put(t);
        r
    }

    /// Writes `data` at `off`, which need not be sector-aligned.
    fn write_at(&self, off: u64, data: &[u8], fua: bool) -> io::Result<()> {
        let end = off + data.len() as u64;
        if off % SECTOR == 0 && end % SECTOR == 0 {
            let _shared = self.order.read().unwrap_or_else(|e| e.into_inner());
            return self.engine.write(off, data, fua);
        }
        let _alone = self.order.write().unwrap_or_else(|e| e.into_inner());
        let (a0, a1) = (off / SECTOR * SECTOR, end.div_ceil(SECTOR) * SECTOR);
        let mut t = self.large.take((a1 - a0) as usize);
        // Only the first and last sectors hold bytes that stay.
        let r = (|| {
            self.engine.read(a0, &mut t[..SECTOR as usize])?;
            let last = (a1 - a0 - SECTOR) as usize;
            if last > 0 {
                self.engine.read(a1 - SECTOR, &mut t[last..])?;
            }
            t[(off - a0) as usize..(end - a0) as usize].copy_from_slice(data);
            self.engine.write(a0, &t, fua)
        })();
        self.large.put(t);
        r
    }

    /// Runs a data call; returns its reply, and whether the worker's read
    /// buffer is the reply's data.
    fn execute(&self, c: &Call, read_buf: &mut AlignedBuf) -> (Enc, bool) {
        let mut e = accepted(c.xid, 0);
        match c.op {
            Op::Read { off, count } => {
                let n = if off >= self.size { 0 } else { (count.min(MAX_IO) as u64).min(self.size - off) as usize };
                match self.read_at(off, n, read_buf) {
                    Ok(()) => {
                        e.u32(NFS3_OK);
                        self.post_attr(&mut e, Some(FILE_ID));
                        e.u32(n as u32).bool(off + n as u64 >= self.size).u32(n as u32);
                        return (e, true);
                    }
                    Err(err) => {
                        e.u32(self.failed("read", n, off, &err));
                        self.post_attr(&mut e, Some(FILE_ID));
                    }
                }
            }
            Op::Write { off, stable, at, len } => {
                let fua = stable != UNSTABLE;
                match self.write_at(off, &c.rec[at..at + len], fua) {
                    Ok(()) => {
                        e.u32(NFS3_OK);
                        self.wcc(&mut e, Some(FILE_ID));
                        e.u32(len as u32).u32(if fua { FILE_SYNC } else { UNSTABLE }).fixed(&self.id.verifier);
                    }
                    Err(err) => {
                        e.u32(self.failed("write", len, off, &err));
                        self.wcc(&mut e, Some(FILE_ID));
                    }
                }
            }
            Op::Commit => match self.engine.flush() {
                Ok(()) => {
                    e.u32(NFS3_OK);
                    self.wcc(&mut e, Some(FILE_ID));
                    e.fixed(&self.id.verifier);
                }
                Err(err) => {
                    e.u32(self.failed("commit", 0, 0, &err));
                    self.wcc(&mut e, Some(FILE_ID));
                }
            },
        }
        (e, false)
    }

    /// Counts and logs a failed data call; returns its status.
    fn failed(&self, what: &str, len: usize, off: u64, e: &io::Error) -> u32 {
        let s = status_of(e);
        if s == NFS3ERR_JUKEBOX {
            self.n.jukebox.fetch_add(1, Relaxed);
            debug!("NFS {what} of {len} bytes at {off}: the NAS is away, the client tries again later ({e})");
        } else {
            self.n.errors.fetch_add(1, Relaxed);
            warn!("NFS {what} of {len} bytes at {off} failed: {e}");
        }
        s
    }
}

/// The size field of a sattr3, if set; the other fields are skipped.
fn sattr_size(d: &mut Dec) -> Result<Option<u64>, Short> {
    for _ in 0..3 {
        // mode, uid, gid
        if d.bool()? {
            d.u32()?;
        }
    }
    let size = if d.bool()? { Some(d.u64()?) } else { None };
    for _ in 0..2 {
        // atime, mtime: DONT_CHANGE, SET_TO_SERVER_TIME, or SET_TO_CLIENT_TIME and a time
        if d.u32()? == 2 {
            d.u32()?;
            d.u32()?;
        }
    }
    Ok(size)
}

fn work(sh: &Shared, q: &Queue) {
    let mut read_buf = AlignedBuf::default();
    while let Some(mut c) = q.pop() {
        let picked = Instant::now();
        let queued = (picked - c.received).as_nanos() as u64;
        let (e, data) = sh.execute(&c, &mut read_buf);
        let is_read = matches!(c.op, Op::Read { .. });
        if let Op::Write { len, .. } = c.op {
            *lock(&sh.queued) -= len;
            sh.queued_cv.notify_all();
        }
        sh.recycle(std::mem::take(&mut c.rec));
        let n = &sh.n;
        n.commands.fetch_add(1, Relaxed);
        n.command_ns.fetch_add(c.received.elapsed().as_nanos() as u64, Relaxed);
        n.queued_ns.fetch_add(queued, Relaxed);
        if is_read {
            n.reads.fetch_add(1, Relaxed);
            n.read_queued_ns.fetch_add(queued, Relaxed);
        }
        let sent = send(&c.conn, e, if data { &read_buf } else { &[] });
        if read_buf.capacity() > 1 << 20 {
            sh.large.put(std::mem::take(&mut read_buf));
        }
        sh.in_flight.fetch_sub(1, Relaxed);
        if let Err(e) = sent {
            debug!("cannot send an NFS reply: {e}");
            let _ = c.conn.sock.shutdown(Shutdown::Both);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasdisk_engine::{FixedNas, ImageParams, MemStorage, Options, Storage, Uuid};
    use std::io::Write;
    use std::sync::atomic::Ordering::SeqCst;
    use std::time::Duration;

    const SIZE: u64 = 64 << 20;

    fn engine(opts: Options) -> (Arc<Engine>, Arc<MemStorage>) {
        let nas = Arc::new(MemStorage::new(SIZE + (1 << 20), 4096));
        let ssd = Arc::new(MemStorage::new(128 << 20, 4096));
        let p = ImageParams {
            image_uuid: Uuid::from_random([7; 16]),
            virtual_size: None,
            label: "t".into(),
            discard: false,
        };
        nasdisk_engine::format_image(&*nas, &p).unwrap();
        nasdisk_engine::create_cache_with_log(&*ssd, Uuid::from_random([9; 16]), 16 << 20).unwrap();
        let (e, _) = Engine::open_device(Arc::new(FixedNas(nas.clone() as Arc<dyn Storage>)), ssd, opts).unwrap();
        let e = Arc::new(e);
        e.start().unwrap();
        (e, nas)
    }

    /// A minimal RPC client, playing the NFS client.
    struct Client {
        s: UnixStream,
        xid: u32,
        uid: Option<u32>,
    }

    impl Client {
        fn send(&mut self, prog: u32, vers: u32, procedure: u32, args: &[u8]) -> u32 {
            self.xid += 1;
            let mut e = Enc::new();
            e.u32(0).u32(self.xid).u32(0).u32(2).u32(prog).u32(vers).u32(procedure);
            match self.uid {
                Some(uid) => {
                    let mut body = Enc::new();
                    body.u32(1).opaque(b"mac").u32(uid).u32(0).u32(0);
                    e.u32(AUTH_SYS).opaque(&body.buf);
                }
                None => {
                    e.u32(AUTH_NONE).opaque(&[]);
                }
            }
            e.u32(AUTH_NONE).opaque(&[]);
            e.buf.extend_from_slice(args);
            finish(&mut e, 0);
            self.s.write_all(&e.buf).unwrap();
            self.xid
        }

        /// The next reply: xid, accept status, and the rest.
        fn reply(&mut self) -> (u32, u32, Vec<u8>) {
            let mut h = [0u8; 4];
            self.s.read_exact(&mut h).unwrap();
            let len = (u32::from_be_bytes(h) & 0x7fff_ffff) as usize;
            let mut rec = vec![0u8; len];
            self.s.read_exact(&mut rec).unwrap();
            let mut d = Dec::new(&rec);
            let xid = d.u32().unwrap();
            assert_eq!(d.u32().unwrap(), 1, "REPLY");
            assert_eq!(d.u32().unwrap(), 0, "MSG_ACCEPTED");
            d.u32().unwrap();
            d.opaque(400).unwrap();
            let accept = d.u32().unwrap();
            let at = d.pos();
            (xid, accept, rec[at..].to_vec())
        }

        fn call(&mut self, prog: u32, vers: u32, procedure: u32, args: &[u8]) -> (u32, Vec<u8>) {
            let xid = self.send(prog, vers, procedure, args);
            let (x, accept, body) = self.reply();
            assert_eq!(x, xid);
            (accept, body)
        }
    }

    fn setup(opts: Options) -> (Server, Client, Arc<Engine>, Arc<MemStorage>) {
        let (e, nas) = engine(opts);
        let id = Identity::new(&e.image().image_uuid.0, &e.image().cache_uuid.0, b"boot-1");
        let srv = Server::start(e.clone(), id, 2).unwrap();
        let client = connect(&srv);
        (srv, client, e, nas)
    }

    fn connect(srv: &Server) -> Client {
        let (a, b) = UnixStream::pair().unwrap();
        // As the kernel's NFS client does: room for many replies at once.
        big_buffers(&a);
        srv.connection(b).unwrap();
        Client { s: a, xid: 0, uid: Some(0) }
    }

    fn fh(h: &[u8]) -> Enc {
        let mut e = Enc::new();
        e.opaque(h);
        e
    }

    fn file(srv: &Server) -> [u8; 16] {
        srv.shared.handle_of(FILE_ID)
    }

    fn write_args(h: &[u8], off: u64, data: &[u8], stable: u32) -> Vec<u8> {
        let mut a = fh(h);
        a.u64(off).u32(data.len() as u32).u32(stable).opaque(data);
        a.buf
    }

    /// Skips wcc_data: attributes before (24 bytes) and after (84 bytes),
    /// each there or not; a successful call has both.
    fn skip_wcc(d: &mut Dec, status: u32) {
        let before = d.bool().unwrap();
        if before {
            d.fixed(24).unwrap();
        }
        let after = d.bool().unwrap();
        if after {
            d.fixed(84).unwrap();
        }
        assert!(status != NFS3_OK || (before && after), "a success carries the attributes");
    }

    /// WRITE: status, and (on success) committed and verifier.
    fn write(c: &mut Client, h: &[u8], off: u64, data: &[u8], stable: u32) -> (u32, u32, [u8; 8]) {
        let (acc, body) = c.call(NFS_PROG, 3, PROC_WRITE, &write_args(h, off, data, stable));
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        let status = d.u32().unwrap();
        skip_wcc(&mut d, status);
        if status != NFS3_OK {
            return (status, 0, [0; 8]);
        }
        assert_eq!(d.u32().unwrap() as usize, data.len());
        let committed = d.u32().unwrap();
        (status, committed, d.fixed(8).unwrap().try_into().unwrap())
    }

    /// READ: status, data, eof.
    fn read(c: &mut Client, h: &[u8], off: u64, count: u32) -> (u32, Vec<u8>, bool) {
        let mut a = fh(h);
        a.u64(off).u32(count);
        let (acc, body) = c.call(NFS_PROG, 3, PROC_READ, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        let status = d.u32().unwrap();
        let has = d.bool().unwrap();
        if has {
            d.fixed(84).unwrap();
        }
        if status != NFS3_OK {
            return (status, vec![], false);
        }
        let n = d.u32().unwrap();
        let eof = d.bool().unwrap();
        let data = d.opaque(MAX_IO as usize).unwrap().to_vec();
        assert_eq!(n as usize, data.len());
        (status, data, eof)
    }

    fn commit(c: &mut Client, h: &[u8]) -> (u32, [u8; 8]) {
        let mut a = fh(h);
        a.u64(0).u32(0);
        let (acc, body) = c.call(NFS_PROG, 3, PROC_COMMIT, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        let status = d.u32().unwrap();
        skip_wcc(&mut d, status);
        if status != NFS3_OK {
            return (status, [0; 8]);
        }
        (status, d.fixed(8).unwrap().try_into().unwrap())
    }

    fn lookup(c: &mut Client, dir: &[u8], name: &[u8]) -> (u32, Vec<u8>) {
        let mut a = fh(dir);
        a.opaque(name);
        let (acc, body) = c.call(NFS_PROG, 3, PROC_LOOKUP, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        let status = d.u32().unwrap();
        let h = if status == NFS3_OK { d.opaque(64).unwrap().to_vec() } else { vec![] };
        (status, h)
    }

    fn access(c: &mut Client, h: &[u8], want: u32) -> u32 {
        let mut a = fh(h);
        a.u32(want);
        let (_, body) = c.call(NFS_PROG, 3, PROC_ACCESS, &a.buf);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        d.u32().unwrap()
    }

    #[test]
    fn mount_lookup_attributes_and_listing() {
        let (srv, mut c, e, _nas) = setup(Options::default());
        assert_eq!(c.call(NFS_PROG, 3, 0, &[]).0, 0, "NULL");
        let mut a = Enc::new();
        a.opaque(EXPORT.as_bytes());
        let (acc, body) = c.call(MOUNT_PROG, 3, 1, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), 0);
        let root = d.opaque(64).unwrap().to_vec();
        assert_eq!(root, srv.shared.handle_of(ROOT_ID));
        assert_eq!(&root[..8], &e.image().image_uuid.0[..8], "handles name the volume");

        let (status, f) = lookup(&mut c, &root, FILE_NAME.as_bytes());
        assert_eq!(status, NFS3_OK);
        assert_eq!(f, file(&srv));
        assert_eq!(lookup(&mut c, &root, b"other").0, NFS3ERR_NOENT);
        assert_eq!(lookup(&mut c, &f, b"x").0, NFS3ERR_NOTDIR);

        let (acc, body) = c.call(NFS_PROG, 3, PROC_GETATTR, &fh(&f).buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert_eq!(d.u32().unwrap(), 1, "a regular file");
        assert_eq!(d.u32().unwrap(), 0o600);
        d.u32().unwrap();
        assert_eq!((d.u32().unwrap(), d.u32().unwrap()), (0, 0), "owned by root");
        assert_eq!(d.u64().unwrap(), e.virtual_size(), "the disk's size");

        // READDIRPLUS lists ., .. and the file.
        let mut a = fh(&root);
        a.u64(0).fixed(&[0u8; 8]).u32(4096).u32(65536);
        let (acc, body) = c.call(NFS_PROG, 3, PROC_READDIRPLUS, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        d.fixed(8).unwrap();
        let mut names = vec![];
        while d.bool().unwrap() {
            d.u64().unwrap();
            names.push(String::from_utf8(d.opaque(255).unwrap().to_vec()).unwrap());
            d.u64().unwrap();
            assert!(d.bool().unwrap());
            d.fixed(84).unwrap();
            assert!(d.bool().unwrap());
            d.opaque(64).unwrap();
        }
        assert!(d.bool().unwrap(), "eof");
        assert_eq!(names, [".", "..", FILE_NAME]);

        // FSINFO offers 1 MiB transfers, and prefers writes of 128 KiB.
        let (_, body) = c.call(NFS_PROG, 3, PROC_FSINFO, &fh(&root).buf);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        assert_eq!(
            [d.u32(), d.u32(), d.u32(), d.u32(), d.u32()].map(Result::unwrap),
            [MAX_IO, MAX_IO, 4096, MAX_IO, WRITE_PREF]
        );

        // Nothing can be made or removed.
        let mut a = fh(&root);
        a.opaque(b"new").u32(0);
        let (_, body) = c.call(NFS_PROG, 3, 8, &a.buf);
        assert_eq!(Dec::new(&body).u32().unwrap(), NFS3ERR_ACCES, "CREATE");

        // A handle of another volume is stale; a short one is bad.
        let mut other = file(&srv);
        other[0] ^= 1;
        assert_eq!(Dec::new(&c.call(NFS_PROG, 3, PROC_GETATTR, &fh(&other).buf).1).u32().unwrap(), NFS3ERR_STALE);
        assert_eq!(Dec::new(&c.call(NFS_PROG, 3, PROC_GETATTR, &fh(&[1, 2]).buf).1).u32().unwrap(), NFS3ERR_BADHANDLE);

        // Unknown procedure, program and version.
        assert_eq!(c.call(NFS_PROG, 3, 99, &[]).0, 3);
        assert_eq!(c.call(100_021, 4, 0, &[]).0, 1, "no lock manager: the mount uses local locks");
        assert_eq!(c.call(NFS_PROG, 4, 0, &[]).0, 2);
        // Truncated arguments.
        assert_eq!(c.call(NFS_PROG, 3, PROC_LOOKUP, &[0, 0]).0, 4);
        srv.stop();
    }

    #[test]
    fn writes_reads_and_commits_reach_the_engine() {
        let (srv, mut c, e, _nas) = setup(Options::default());
        let f = file(&srv);
        let data: Vec<u8> = (0..(1 << 20)).map(|i| (i % 251) as u8).collect();
        let (status, committed, verf) = write(&mut c, &f, 4 << 20, &data, UNSTABLE);
        assert_eq!((status, committed), (NFS3_OK, UNSTABLE));
        assert_eq!(verf, srv.shared.id.verifier);
        let (status, back, eof) = read(&mut c, &f, 4 << 20, 1 << 20);
        assert_eq!(status, NFS3_OK);
        assert!(back == data && !eof);
        assert_eq!(commit(&mut c, &f), (NFS3_OK, verf));
        // A stable write is durable when answered.
        let (status, committed, _) = write(&mut c, &f, 0, &[5u8; 4096], FILE_SYNC);
        assert_eq!((status, committed), (NFS3_OK, FILE_SYNC));
        let mut direct = vec![0u8; 4096];
        e.read(0, &mut direct).unwrap();
        assert!(direct.iter().all(|&b| b == 5));
        // Reads stop at the end of the disk, and say so.
        let size = e.virtual_size();
        let (status, tail, eof) = read(&mut c, &f, size - 1024, 4096);
        assert_eq!((status, tail.len(), eof), (NFS3_OK, 1024, true));
        let (status, none, eof) = read(&mut c, &f, size, 4096);
        assert_eq!((status, none.len(), eof), (NFS3_OK, 0, true));
        // Writes past the end are refused.
        assert_eq!(write(&mut c, &f, size - 512, &[1u8; 1024], UNSTABLE).0, NFS3ERR_FBIG);
        // The directory is not a file.
        let root = srv.shared.handle_of(ROOT_ID);
        assert_eq!(read(&mut c, &root, 0, 512).0, NFS3ERR_ISDIR);
        // Six reached the workers; the refused two were answered at once.
        assert_eq!(srv.stats().commands, 6);
        srv.stop();
    }

    #[test]
    fn unaligned_reads_and_writes_keep_the_bytes_around_them() {
        let (srv, mut c, _e, _nas) = setup(Options::default());
        let f = file(&srv);
        write(&mut c, &f, 0, &[0xaa; 8192], UNSTABLE);
        write(&mut c, &f, 100, &[0x11; 1000], UNSTABLE);
        write(&mut c, &f, 4095, &[0x22; 2], FILE_SYNC);
        let (_, back, _) = read(&mut c, &f, 0, 8192);
        let mut expect = vec![0xaau8; 8192];
        expect[100..1100].fill(0x11);
        expect[4095..4097].fill(0x22);
        assert!(back == expect);
        let (status, part, _) = read(&mut c, &f, 99, 3);
        assert_eq!((status, part), (NFS3_OK, vec![0xaa, 0x11, 0x11]));
        srv.stop();
    }

    #[test]
    fn many_calls_at_once_are_answered_out_of_order() {
        let (srv, mut c, _e, _nas) = setup(Options::default());
        let f = file(&srv);
        let mut sent = std::collections::HashMap::new();
        for i in 0..64u64 {
            let x = c.send(NFS_PROG, 3, PROC_WRITE, &write_args(&f, i * (64 << 10), &vec![i as u8 + 1; 64 << 10], 0));
            sent.insert(x, ());
            // Metadata calls in between are answered at once.
            let x = c.send(NFS_PROG, 3, PROC_GETATTR, &fh(&f).buf);
            sent.insert(x, ());
        }
        for _ in 0..128 {
            let (x, acc, _) = c.reply();
            assert_eq!(acc, 0);
            assert!(sent.remove(&x).is_some(), "xid {x} twice or unknown");
        }
        for i in 0..64u64 {
            let (_, d, _) = read(&mut c, &f, i * (64 << 10), 64 << 10);
            assert!(d.iter().all(|&b| b == i as u8 + 1), "block {i}");
        }
        let t = Instant::now();
        while srv.in_flight() != 0 && t.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(srv.in_flight(), 0);
        srv.stop();
    }

    #[test]
    fn only_root_may_use_the_disk() {
        let (srv, mut c, _e, _nas) = setup(Options::default());
        let f = file(&srv);
        let root = srv.shared.handle_of(ROOT_ID);
        assert_eq!(access(&mut c, &f, 0x3f), ACCESS_READ | ACCESS_MODIFY | ACCESS_EXTEND);
        c.uid = Some(501);
        assert_eq!(access(&mut c, &f, 0x3f), 0);
        assert_eq!(access(&mut c, &root, 0x3f), 0);
        assert_eq!(read(&mut c, &f, 0, 512).0, NFS3ERR_ACCES);
        assert_eq!(write(&mut c, &f, 0, &[1u8; 512], UNSTABLE).0, NFS3ERR_ACCES);
        assert_eq!(commit(&mut c, &f).0, NFS3ERR_ACCES);
        let mut a = Enc::new();
        a.opaque(EXPORT.as_bytes());
        assert_eq!(Dec::new(&c.call(MOUNT_PROG, 3, 1, &a.buf).1).u32().unwrap(), NFS3ERR_ACCES);
        c.uid = None;
        assert_eq!(read(&mut c, &f, 0, 512).0, NFS3ERR_ACCES);
        // Credentials of another kind are refused before anything else.
        c.xid += 1;
        let mut e = Enc::new();
        e.u32(0).u32(c.xid).u32(0).u32(2).u32(NFS_PROG).u32(3).u32(0).u32(6).opaque(&[0; 8]).u32(0).opaque(&[]);
        finish(&mut e, 0);
        c.s.write_all(&e.buf).unwrap();
        let mut rec = [0u8; 24];
        c.s.read_exact(&mut rec).unwrap();
        assert_eq!(u32::from_be_bytes(rec[..4].try_into().unwrap()), 0x8000_0000 | 20);
        let mut d = Dec::new(&rec[4..]);
        assert_eq!((d.u32().unwrap(), d.u32().unwrap(), d.u32().unwrap()), (c.xid, 1, 1), "MSG_DENIED");
        assert_eq!((d.u32().unwrap(), d.u32().unwrap()), (1, AUTH_TOOWEAK));
        srv.stop();
    }

    #[test]
    fn the_nas_away_for_now_means_try_later() {
        let opts = Options {
            nas_wait: Duration::from_millis(200),
            nas_fail_fast: Duration::from_secs(30),
            nas_probe_interval: Duration::from_millis(50),
            ..Options::default()
        };
        let (srv, mut c, _e, nas) = setup(opts);
        let f = file(&srv);
        // Nothing is cached: reads need the NAS, which fails for now.
        nas.faults.fail_reads.store(true, SeqCst);
        let t = Instant::now();
        assert_eq!(read(&mut c, &f, 8 << 20, 4096).0, NFS3ERR_JUKEBOX);
        assert!(t.elapsed() >= Duration::from_millis(150), "{:?}", t.elapsed());
        // Metadata needs no NAS.
        assert_eq!(lookup(&mut c, &srv.shared.handle_of(ROOT_ID), FILE_NAME.as_bytes()).0, NFS3_OK);
        nas.faults.fail_reads.store(false, SeqCst);
        let t = Instant::now();
        loop {
            let (status, _, _) = read(&mut c, &f, 8 << 20, 4096);
            if status == NFS3_OK {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "the NAS did not come back");
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(srv.errors_and_retries().0, 0);
        assert!(srv.errors_and_retries().1 >= 1);
        srv.stop();
    }

    #[test]
    fn a_nas_that_stays_away_fails_calls() {
        let opts = Options {
            nas_wait: Duration::from_millis(200),
            nas_fail_fast: Duration::from_millis(800),
            nas_probe_interval: Duration::from_millis(50),
            ..Options::default()
        };
        let (srv, mut c, _e, nas) = setup(opts);
        let f = file(&srv);
        nas.faults.fail_reads.store(true, SeqCst);
        let t = Instant::now();
        let status = loop {
            let s = read(&mut c, &f, 8 << 20, 4096).0;
            if s != NFS3ERR_JUKEBOX {
                break s;
            }
            assert!(t.elapsed() < Duration::from_secs(10));
        };
        assert_eq!(status, NFS3ERR_IO);
        assert!(srv.errors_and_retries().0 >= 1);
        srv.stop();
    }

    #[test]
    fn the_verifier_lasts_as_long_as_the_boot_and_the_cache() {
        let (v, c) = ([1u8; 16], [2u8; 16]);
        let a = Identity::new(&v, &c, b"boot-1");
        assert_eq!(a, Identity::new(&v, &c, b"boot-1"), "a restarted serve keeps it");
        assert_ne!(a.verifier, Identity::new(&v, &c, b"boot-2").verifier);
        assert_ne!(a.verifier, Identity::new(&v, &[3u8; 16], b"boot-1").verifier);
        assert_eq!(a.key, [1u8; 8]);
    }

    #[test]
    fn a_new_server_takes_over_a_mount() {
        let (srv, mut c, e, _nas) = setup(Options::default());
        let f = file(&srv);
        let (_, _, verf) = write(&mut c, &f, 0, &[9u8; 4096], UNSTABLE);
        srv.stop();
        // The client's connection is gone.
        let mut b = [0u8; 4];
        assert_eq!(c.s.read(&mut b).unwrap(), 0);
        let id = Identity::new(&e.image().image_uuid.0, &e.image().cache_uuid.0, b"boot-1");
        let srv = Server::start(e.clone(), id, 2).unwrap();
        let mut c = connect(&srv);
        assert_eq!(file(&srv), f, "the same handles");
        let (_, back, _) = read(&mut c, &f, 0, 4096);
        assert!(back.iter().all(|&b| b == 9));
        assert_eq!(commit(&mut c, &f), (NFS3_OK, verf), "the same verifier: nothing to send again");
        srv.stop();
    }

    #[test]
    fn records_in_fragments_and_oversized_records() {
        let (srv, mut c, _e, _nas) = setup(Options::default());
        // A NULL call in two fragments.
        let mut e = Enc::new();
        e.u32(77).u32(0).u32(2).u32(NFS_PROG).u32(3).u32(0).u32(0).opaque(&[]).u32(0).opaque(&[]);
        let (one, two) = e.buf.split_at(10);
        let mut w = Vec::new();
        w.extend_from_slice(&(one.len() as u32).to_be_bytes());
        w.extend_from_slice(one);
        w.extend_from_slice(&(0x8000_0000u32 | two.len() as u32).to_be_bytes());
        w.extend_from_slice(two);
        c.s.write_all(&w).unwrap();
        let (xid, acc, _) = c.reply();
        assert_eq!((xid, acc), (77, 0));
        // A record larger than any call ends the connection.
        c.s.write_all(&(0x8000_0000u32 | (MAX_RECORD as u32 + 1)).to_be_bytes()).unwrap();
        let mut b = [0u8; 4];
        assert_eq!(c.s.read(&mut b).unwrap_or(0), 0);
        srv.stop();
    }
}
