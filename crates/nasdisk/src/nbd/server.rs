//! Serves the kernel's NBD requests (include/uapi/linux/nbd.h, simple
//! replies) from the engine, over one Unix socket.
//!
//! One thread reads requests, with the data of writes; reads go to workers
//! of their own and everything else to the others, so a read never waits
//! behind writes that wait for room in the write log. Replies go out as
//! requests finish, in any order. A request that fails because the NAS is
//! away for now (the engine's NasWaiting) is held and tried again, the way
//! Windows retries the iSCSI path's NOT READY, until the engine gives up on
//! the NAS (NasDown) and it fails: the kernel turns any error reply into an
//! I/O error for the file system above, with no retry of its own.

use iscsi_target::pdu::write_all_vectored;
use iscsi_target::{debug, warn, TargetStats};
use nasdisk_engine::align::{AlignedBuf, BufPool};
use nasdisk_engine::{fault_of, Engine, Fault};
use std::collections::VecDeque;
use std::io::{self, BufReader, IoSlice, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(crate) const REQUEST_MAGIC: u32 = 0x2560_9513;
pub(crate) const REPLY_MAGIC: u32 = 0x6744_6698;
pub(crate) const REQUEST_LEN: usize = 28;
pub(crate) const REPLY_LEN: usize = 16;

pub(crate) const CMD_READ: u16 = 0;
pub(crate) const CMD_WRITE: u16 = 1;
pub(crate) const CMD_DISC: u16 = 2;
pub(crate) const CMD_FLUSH: u16 = 3;
pub(crate) const CMD_TRIM: u16 = 4;
pub(crate) const CMD_FLAG_FUA: u16 = 1;

pub(crate) const FLAG_HAS_FLAGS: u64 = 1 << 0;
pub(crate) const FLAG_SEND_FLUSH: u64 = 1 << 2;
pub(crate) const FLAG_SEND_FUA: u64 = 1 << 3;
pub(crate) const FLAG_SEND_TRIM: u64 = 1 << 5;

const EIO: u32 = 5;
const EINVAL: u32 = 22;

/// The largest piece of a request handed to the engine at once.
const MAX_ENGINE_IO: usize = 8 << 20;

/// The largest read or write taken; the kernel sends at most 32 MiB. A trim
/// can be up to 4 GiB: it carries no data.
const MAX_REQUEST: u32 = 64 << 20;

/// Write data the reader may hold before it waits for the workers.
const MAX_QUEUED_BYTES: usize = 256 << 20;

/// How long a held request waits before it is tried again (the engine has
/// already waited `nas_wait` for the NAS by then).
const HOLD_RETRY: Duration = Duration::from_millis(100);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Request {
    cmd: u16,
    flags: u16,
    cookie: [u8; 8],
    from: u64,
    len: u32,
    /// A write's data.
    data: Option<AlignedBuf>,
    received: Instant,
}

/// A queue of requests for one group of workers.
struct Queue {
    q: Mutex<(VecDeque<Request>, bool)>,
    cv: Condvar,
}

impl Queue {
    fn new() -> Queue {
        Queue { q: Mutex::new((VecDeque::new(), false)), cv: Condvar::new() }
    }

    fn push(&self, r: Request) {
        lock(&self.q).0.push_back(r);
        self.cv.notify_one();
    }

    /// The next request, or `None` once closed and empty.
    fn pop(&self) -> Option<Request> {
        let mut g = lock(&self.q);
        loop {
            if let Some(r) = g.0.pop_front() {
                return Some(r);
            }
            if g.1 {
                return None;
            }
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close(&self) {
        lock(&self.q).1 = true;
        self.cv.notify_all();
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
    holds: AtomicU64,
}

struct Shared {
    engine: Arc<Engine>,
    sock: UnixStream,
    /// Serializes replies.
    writer: Mutex<()>,
    reads: Queue,
    others: Queue,
    /// Requests taken and not yet answered.
    in_flight: AtomicUsize,
    /// Of those, the ones waiting for the NAS.
    held: AtomicUsize,
    /// Bytes of write data waiting for a worker, and its condition.
    queued: Mutex<usize>,
    queued_cv: Condvar,
    /// Why the connection ended, once it has.
    ended: Mutex<Option<String>>,
    bufs: BufPool,
    n: Counters,
}

/// The server of one connection.
pub(crate) struct Server {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Server {
    /// Serves `sock` with `workers` threads for reads and as many for the
    /// other requests.
    pub(crate) fn start(engine: Arc<Engine>, sock: UnixStream, workers: usize) -> io::Result<Server> {
        let shared = Arc::new(Shared {
            engine,
            sock: sock.try_clone()?,
            writer: Mutex::new(()),
            reads: Queue::new(),
            others: Queue::new(),
            in_flight: AtomicUsize::new(0),
            held: AtomicUsize::new(0),
            queued: Mutex::new(0),
            queued_cv: Condvar::new(),
            ended: Mutex::new(None),
            bufs: BufPool::new(256, 8 << 20),
            n: Counters::default(),
        });
        let mut threads = Vec::new();
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| thread::Builder::new().name(name.into()).spawn(f);
        let sh = shared.clone();
        threads.push(spawn("nbd-rx", Box::new(move || receive(&sh, sock)))?);
        for i in 0..workers.max(1) * 2 {
            let sh = shared.clone();
            let (name, reads) = if i % 2 == 0 { ("nbd-read", true) } else { ("nbd-exec", false) };
            threads.push(spawn(name, Box::new(move || work(&sh, if reads { &sh.reads } else { &sh.others })))?);
        }
        Ok(Server { shared, threads })
    }

    /// Why the connection ended, once it has.
    pub(crate) fn ended(&self) -> Option<String> {
        lock(&self.shared.ended).clone()
    }

    /// Requests taken and not yet answered, and how many of them wait for
    /// the NAS.
    pub(crate) fn in_flight(&self) -> (usize, usize) {
        (self.shared.in_flight.load(Relaxed), self.shared.held.load(Relaxed))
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

    /// Requests that failed, and requests that waited for the NAS.
    pub(crate) fn errors_and_holds(&self) -> (u64, u64) {
        (self.shared.n.errors.load(Relaxed), self.shared.n.holds.load(Relaxed))
    }

    /// Ends the connection on our side and waits for the threads. Requests
    /// still in flight are not answered: the kernel sends them again on the
    /// next connection.
    pub(crate) fn stop(mut self, why: &str) {
        self.shared.end(why);
        let _ = self.shared.sock.shutdown(Shutdown::Both);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Shared {
    fn end(&self, why: &str) {
        let mut e = lock(&self.ended);
        if e.is_none() {
            debug!("NBD connection ended: {why}");
            *e = Some(why.to_string());
        }
        drop(e);
        self.reads.close();
        self.others.close();
        self.queued_cv.notify_all();
    }

    fn reply(&self, cookie: &[u8; 8], error: u32, data: Option<&[u8]>) -> io::Result<()> {
        let mut h = [0u8; REPLY_LEN];
        h[0..4].copy_from_slice(&REPLY_MAGIC.to_be_bytes());
        h[4..8].copy_from_slice(&error.to_be_bytes());
        h[8..16].copy_from_slice(cookie);
        let _g = lock(&self.writer);
        let mut w = &self.sock;
        match data {
            Some(d) => write_all_vectored(&mut w, &mut [IoSlice::new(&h), IoSlice::new(d)]),
            None => w.write_all(&h),
        }
    }

    /// Runs `op`, holding the request while the NAS is away for now.
    fn held<R>(&self, mut op: impl FnMut() -> io::Result<R>) -> io::Result<R> {
        let mut holding = false;
        let r = loop {
            match op() {
                Err(e) if fault_of(&e) == Some(Fault::NasWaiting) && lock(&self.ended).is_none() => {
                    if !holding {
                        holding = true;
                        self.held.fetch_add(1, Relaxed);
                        self.n.holds.fetch_add(1, Relaxed);
                    }
                    thread::sleep(HOLD_RETRY);
                }
                r => break r,
            }
        };
        if holding {
            self.held.fetch_sub(1, Relaxed);
        }
        r
    }

    fn execute(&self, r: &Request, read_buf: &mut AlignedBuf) -> io::Result<()> {
        let (from, len) = (r.from, r.len as usize);
        match r.cmd {
            CMD_READ => {
                read_buf.set_len(len);
                let mut done = 0;
                while done < len {
                    let n = MAX_ENGINE_IO.min(len - done);
                    let at = from + done as u64;
                    self.held(|| self.engine.read(at, &mut read_buf[done..done + n]))?;
                    done += n;
                }
                Ok(())
            }
            CMD_WRITE => {
                let data = r.data.as_deref().unwrap_or(&[]);
                let fua = r.flags & CMD_FLAG_FUA != 0;
                let mut done = 0;
                while done < len {
                    let n = MAX_ENGINE_IO.min(len - done);
                    let at = from + done as u64;
                    self.held(|| self.engine.write(at, &data[done..done + n], fua))?;
                    done += n;
                }
                Ok(())
            }
            CMD_FLUSH => self.held(|| self.engine.flush()),
            CMD_TRIM => self.held(|| self.engine.unmap(from, len as u64)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("unknown NBD command {}", r.cmd))),
        }
    }
}

fn errno(e: &io::Error) -> u32 {
    match (fault_of(e), e.kind()) {
        (None, io::ErrorKind::InvalidInput) => EINVAL,
        _ => EIO,
    }
}

fn name(cmd: u16) -> &'static str {
    match cmd {
        CMD_READ => "read",
        CMD_WRITE => "write",
        CMD_FLUSH => "flush",
        CMD_TRIM => "trim",
        _ => "request",
    }
}

/// Reads requests until the kernel closes the connection or sends DISC.
fn receive(sh: &Shared, sock: UnixStream) {
    let mut rd = BufReader::with_capacity(64 << 10, sock);
    let why = loop {
        let mut h = [0u8; REQUEST_LEN];
        if let Err(e) = rd.read_exact(&mut h) {
            break if e.kind() == io::ErrorKind::UnexpectedEof {
                "the kernel closed the connection".to_string()
            } else {
                format!("reading a request failed: {e}")
            };
        }
        let word = |at: usize| u32::from_be_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]);
        let magic = word(0);
        if magic != REQUEST_MAGIC {
            break format!("a request with magic {magic:#x}");
        }
        let ty = word(4);
        let mut cookie = [0u8; 8];
        cookie.copy_from_slice(&h[8..16]);
        let from = u64::from_be_bytes([h[16], h[17], h[18], h[19], h[20], h[21], h[22], h[23]]);
        let len = word(24);
        let (cmd, flags) = ((ty & 0xffff) as u16, (ty >> 16) as u16);
        if cmd == CMD_DISC {
            break "the kernel disconnected the device".to_string();
        }
        if len > MAX_REQUEST && (cmd == CMD_READ || cmd == CMD_WRITE) {
            break format!("a {} of {len} bytes", name(cmd));
        }
        let mut req = Request { cmd, flags, cookie, from, len, data: None, received: Instant::now() };
        if cmd == CMD_WRITE {
            // Wait while the workers have much write data to get through.
            {
                let mut q = lock(&sh.queued);
                while *q > MAX_QUEUED_BYTES && lock(&sh.ended).is_none() {
                    q = sh.queued_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                }
                *q += len as usize;
            }
            let mut b = sh.bufs.take(len as usize);
            if let Err(e) = rd.read_exact(&mut b) {
                break format!("reading a write's data failed: {e}");
            }
            req.data = Some(b);
            req.received = Instant::now();
        }
        sh.in_flight.fetch_add(1, Relaxed);
        if cmd == CMD_READ {
            sh.reads.push(req);
        } else {
            sh.others.push(req);
        }
    };
    sh.end(&why);
}

fn work(sh: &Shared, q: &Queue) {
    let mut read_buf = AlignedBuf::default();
    while let Some(mut r) = q.pop() {
        let picked = Instant::now();
        let queued = (picked - r.received).as_nanos() as u64;
        let result = sh.execute(&r, &mut read_buf);
        if let Some(d) = r.data.take() {
            let n = d.len();
            sh.bufs.put(d);
            *lock(&sh.queued) -= n;
            sh.queued_cv.notify_all();
        }
        // Counted before the reply goes out, so the counters include every
        // request the kernel has an answer to.
        let n = &sh.n;
        n.commands.fetch_add(1, Relaxed);
        n.command_ns.fetch_add(r.received.elapsed().as_nanos() as u64, Relaxed);
        n.queued_ns.fetch_add(queued, Relaxed);
        if r.cmd == CMD_READ {
            n.reads.fetch_add(1, Relaxed);
            n.read_queued_ns.fetch_add(queued, Relaxed);
        }
        let sent = match &result {
            Ok(()) if r.cmd == CMD_READ => sh.reply(&r.cookie, 0, Some(&read_buf)),
            Ok(()) => sh.reply(&r.cookie, 0, None),
            Err(e) => {
                n.errors.fetch_add(1, Relaxed);
                warn!("NBD {} of {} bytes at {} failed: {e}", name(r.cmd), r.len, r.from);
                sh.reply(&r.cookie, errno(e), None)
            }
        };
        // A large read buffer goes back to the pool rather than staying
        // with this thread.
        if read_buf.capacity() > 1 << 20 {
            sh.bufs.put(std::mem::take(&mut read_buf));
        }
        // In flight until the kernel has its answer.
        sh.in_flight.fetch_sub(1, Relaxed);
        if let Err(e) = sent {
            sh.end(&format!("sending a reply failed: {e}"));
            let _ = sh.sock.shutdown(Shutdown::Both);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasdisk_engine::{FixedNas, ImageParams, MemStorage, Options, Storage, Uuid};
    use std::sync::atomic::Ordering::SeqCst;

    const SIZE: u64 = 64 << 20;

    /// An engine on a NAS and a cache in memory (write-back, 16 MiB log).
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

    /// Plays the kernel: sends requests, reads replies.
    struct Kernel {
        s: UnixStream,
    }

    impl Kernel {
        fn send(&mut self, cmd: u16, flags: u16, cookie: u64, from: u64, data: &[u8], len: u32) {
            let mut h = [0u8; REQUEST_LEN];
            h[0..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
            h[4..8].copy_from_slice(&(((flags as u32) << 16) | cmd as u32).to_be_bytes());
            h[8..16].copy_from_slice(&cookie.to_be_bytes());
            h[16..24].copy_from_slice(&from.to_be_bytes());
            h[24..28].copy_from_slice(&len.to_be_bytes());
            self.s.write_all(&h).unwrap();
            self.s.write_all(data).unwrap();
        }

        /// The next reply: cookie, error, and `data_len` bytes of data if it
        /// succeeded.
        fn reply(&mut self, data_len: usize) -> (u64, u32, Vec<u8>) {
            let mut h = [0u8; REPLY_LEN];
            self.s.read_exact(&mut h).unwrap();
            assert_eq!(u32::from_be_bytes(h[0..4].try_into().unwrap()), REPLY_MAGIC);
            let error = u32::from_be_bytes(h[4..8].try_into().unwrap());
            let cookie = u64::from_be_bytes(h[8..16].try_into().unwrap());
            let mut d = vec![0u8; if error == 0 { data_len } else { 0 }];
            self.s.read_exact(&mut d).unwrap();
            (cookie, error, d)
        }
    }

    fn setup(opts: Options) -> (Kernel, Server, Arc<Engine>, Arc<MemStorage>) {
        let (e, nas) = engine(opts);
        let (k, ours) = UnixStream::pair().unwrap();
        let s = Server::start(e.clone(), ours, 2).unwrap();
        (Kernel { s: k }, s, e, nas)
    }

    #[test]
    fn reads_writes_flushes_and_trims() {
        let (mut k, s, _e, _nas) = setup(Options::default());
        let data: Vec<u8> = (0..(3 << 20)).map(|i| (i % 251) as u8).collect();
        k.send(CMD_WRITE, CMD_FLAG_FUA, 1, 1 << 20, &data, data.len() as u32);
        assert_eq!(k.reply(0), (1, 0, vec![]));
        k.send(CMD_FLUSH, 0, 2, 0, &[], 0);
        assert_eq!(k.reply(0).1, 0);
        k.send(CMD_READ, 0, 3, 1 << 20, &[], data.len() as u32);
        let (c, err, back) = k.reply(data.len());
        assert_eq!((c, err), (3, 0));
        assert!(back == data);
        k.send(CMD_TRIM, 0, 4, 1 << 20, &[], 1 << 20);
        assert_eq!(k.reply(0).1, 0);
        k.send(CMD_READ, 0, 5, 1 << 20, &[], 4096);
        assert!(k.reply(4096).2.iter().all(|&b| b == 0));
        // A trim of the whole disk, as mkfs sends: far larger than any read
        // or write.
        k.send(CMD_TRIM, 0, 40, 0, &[], SIZE as u32);
        assert_eq!(k.reply(0).1, 0);
        // Past the end, and an unknown command: errors, and the connection
        // goes on.
        k.send(CMD_READ, 0, 6, _e.virtual_size(), &[], 4096);
        assert_eq!(k.reply(4096).1, EINVAL);
        k.send(9, 0, 7, 0, &[], 0);
        assert_eq!(k.reply(0).1, EINVAL);
        k.send(CMD_READ, 0, 8, 0, &[], 512);
        assert_eq!(k.reply(512).1, 0);
        assert_eq!(s.stats().commands, 9);
        assert_eq!(s.errors_and_holds().0, 2);
        // DISC ends the connection.
        k.send(CMD_DISC, 0, 9, 0, &[], 0);
        let t = Instant::now();
        while s.ended().is_none() && t.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(s.ended().as_deref(), Some("the kernel disconnected the device"));
        s.stop("test over");
    }

    #[test]
    fn many_requests_at_once_answer_out_of_order() {
        let (mut k, s, _e, _nas) = setup(Options::default());
        let mut expect = std::collections::HashMap::new();
        for i in 0..64u64 {
            let block = vec![i as u8 + 1; 64 << 10];
            k.send(CMD_WRITE, 0, 1000 + i, i * (64 << 10), &block, block.len() as u32);
            expect.insert(1000 + i, ());
        }
        for _ in 0..64 {
            let (c, err, _) = k.reply(0);
            assert_eq!(err, 0);
            assert!(expect.remove(&c).is_some(), "cookie {c} twice or unknown");
        }
        for i in 0..64u64 {
            k.send(CMD_READ, 0, 2000 + i, i * (64 << 10), &[], 64 << 10);
        }
        let mut seen = 0;
        for _ in 0..64 {
            let (c, err, d) = k.reply(64 << 10);
            assert_eq!(err, 0);
            let i = c - 2000;
            assert!(d.iter().all(|&b| b == i as u8 + 1), "read {i}");
            seen += 1;
        }
        assert_eq!(seen, 64);
        // A worker counts its request done just after the reply went out.
        let t = Instant::now();
        while s.in_flight() != (0, 0) && t.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(s.in_flight(), (0, 0));
        s.stop("test over");
    }

    #[test]
    fn requests_are_held_while_the_nas_is_away_for_now() {
        let opts = Options {
            nas_wait: Duration::from_millis(300),
            nas_fail_fast: Duration::from_secs(30),
            nas_probe_interval: Duration::from_millis(50),
            ..Options::default()
        };
        let (mut k, s, _e, nas) = setup(opts);
        // Nothing is cached: reads need the NAS, which fails for 1.5 s.
        nas.faults.fail_reads.store(true, SeqCst);
        k.send(CMD_READ, 0, 1, 8 << 20, &[], 4096);
        let t = Instant::now();
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(s.in_flight(), (1, 1), "the read is held");
        nas.faults.fail_reads.store(false, SeqCst);
        let (c, err, _) = k.reply(4096);
        assert_eq!((c, err), (1, 0), "the held read succeeded once the NAS was back");
        assert!(t.elapsed() >= Duration::from_millis(1500));
        assert_eq!(s.errors_and_holds(), (0, 1));
        s.stop("test over");
    }

    #[test]
    fn a_nas_that_stays_away_fails_held_requests() {
        let opts = Options {
            nas_wait: Duration::from_millis(200),
            nas_fail_fast: Duration::from_millis(1200),
            nas_probe_interval: Duration::from_millis(50),
            ..Options::default()
        };
        let (mut k, s, _e, nas) = setup(opts);
        nas.faults.fail_reads.store(true, SeqCst);
        k.send(CMD_READ, 0, 1, 8 << 20, &[], 4096);
        let t = Instant::now();
        let (c, err, _) = k.reply(4096);
        assert_eq!((c, err), (1, EIO));
        assert!(t.elapsed() >= Duration::from_millis(1000), "{:?}", t.elapsed());
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
        s.stop("test over");
    }
}
