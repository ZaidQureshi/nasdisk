//! The NAS link. Every NAS request goes through it.
//!
//! Requests run on a pool of threads with buffers of their own, and the
//! caller waits for the result with a deadline, so a NAS that stops
//! answering never holds a request longer than Windows allows. A request
//! past its deadline is abandoned: its thread finishes it whenever the
//! system completes it and drops the result.
//!
//! The link is up, down or fenced. A request that fails or times out takes
//! it down; requests then probe it (at most once per probe interval, and
//! not before every abandoned write has finished, so a late write never
//! lands on top of a newer one): a probe reads the volume header, through a
//! newly opened handle if the old one failed, and brings the link up again
//! if the header is the one this process wrote. A header that is not fences
//! the link: the volume was rolled back, reformatted or attached elsewhere,
//! and nothing is written to it again. See `docs/hardening.md`, section 1.

use crate::align::{AlignedBuf, BufPool};
use crate::format::{self, ImageHeader, ImageState, HEADER_SIZE, IMAGE_HEADER_OFFSETS};
use crate::storage::Storage;
use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The NAS volume, which can go away and come back.
pub trait NasDevice: Send + Sync {
    /// Opens the volume: at start, and again when the open handle fails
    /// (the disk may come back under another number).
    fn open(&self) -> io::Result<Arc<dyn Storage>>;

    /// Names the network connection that carries the volume. It changes
    /// when the connection is made again, as after a NAS reboot. `None`
    /// when it cannot be told.
    fn connection(&self) -> Option<String> {
        None
    }
}

/// A NAS device that is always the same storage.
pub struct FixedNas(pub Arc<dyn Storage>);

impl NasDevice for FixedNas {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        Ok(self.0.clone())
    }
}

/// What a failed request means for the initiator, when it is not an error
/// a device returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The NAS did not answer in time and may come back: retry later.
    NasWaiting,
    /// The NAS has not answered for a long time, or must not be used:
    /// retrying soon will not help.
    NasDown,
    /// The cache device failed.
    CacheDevice,
}

#[derive(Debug)]
struct FaultError {
    fault: Fault,
    msg: String,
}

impl fmt::Display for FaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for FaultError {}

/// An error that carries a [`Fault`].
pub fn fault_error(fault: Fault, msg: impl Into<String>) -> io::Error {
    let kind = match fault {
        Fault::NasWaiting => io::ErrorKind::TimedOut,
        Fault::NasDown => io::ErrorKind::NotConnected,
        Fault::CacheDevice => io::ErrorKind::Other,
    };
    io::Error::new(kind, FaultError { fault, msg: msg.into() })
}

/// The [`Fault`] an error carries, if any.
pub fn fault_of(e: &io::Error) -> Option<Fault> {
    e.get_ref().and_then(|x| x.downcast_ref::<FaultError>()).map(|f| f.fault)
}

/// Runs `f` on a thread of its own and waits up to `wait` for it (inline
/// when `wait` is zero); `None` if it did not finish in time.
pub(crate) fn with_deadline<R: Send + 'static>(wait: Duration, f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
    if wait.is_zero() {
        return Some(f());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("nasdisk-nas".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .ok()?;
    rx.recv_timeout(wait).ok()
}

/// The link's timing.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LinkOptions {
    /// Deadline of a foreground request (one Windows waits for). Zero runs
    /// requests on the caller's thread, without deadlines (tests).
    pub wait: Duration,
    /// Deadline of a writeback request.
    pub writeback_wait: Duration,
    /// After the link has been down this long, foreground requests fail at
    /// once instead of waiting.
    pub fail_fast: Duration,
    /// Least time between two probes while the link is down.
    pub probe_interval: Duration,
    /// Time between two header checks while it is up (background thread).
    pub check_interval: Duration,
    pub write_back: bool,
}

/// What a request is for, which sets how long it may take and whether it
/// waits for the link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// A request Windows waits for: it waits for the link up to its
    /// deadline, unless the link has been down for `fail_fast`.
    Foreground,
    /// Writeback: never waits for the link.
    Writeback,
    /// May be skipped (TRIMs): fails at once when the link is not up, and
    /// its errors do not take the link down.
    Advisory,
}

/// A class and the time by which the request must be answered. One
/// operation that makes several NAS requests shares one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Due {
    pub class: Class,
    pub deadline: Instant,
    /// Fail unless the link's up epoch is still this one: writeback must
    /// not send after the link went down and came back until it has
    /// started again from the verified point.
    pub epoch: Option<u64>,
}

impl Due {
    pub(crate) fn in_epoch(self, epoch: u64) -> Due {
        Due { epoch: Some(epoch), ..self }
    }
}

/// The link's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    Up,
    /// A request failed or timed out; probes look for the NAS.
    Down,
    /// The volume is not the one this process attached: nothing is written
    /// to it again.
    Fenced,
}

/// The link's state, for statistics and alerts.
#[derive(Clone, Debug)]
pub struct LinkStatus {
    pub state: LinkState,
    /// Time in this state.
    pub duration: Duration,
    /// Why the link went down or was fenced.
    pub reason: String,
    /// Times it went down.
    pub outages: u64,
    /// Requests that outlived their deadline and are still running.
    pub abandoned: u64,
    /// Requests that outlived their deadline, in all.
    pub timeouts: u64,
    /// Times the connection identity was read, and the time that took.
    pub connection_checks: u64,
    pub connection_check_time: Duration,
}

struct State {
    state: LinkState,
    since: Instant,
    reason: String,
    outages: u64,
    /// Counts the times the link came up again.
    up_epoch: u64,
    /// Counts new handles and connection changes the probes found. A
    /// request that failed is tried again only if it changed.
    incarnation: u64,
    dev: Arc<dyn Storage>,
    abandoned: u64,
    abandoned_writes: u64,
    probing: bool,
    next_probe: Instant,
    /// The connection as the background thread saw it last.
    conn: Option<String>,
    stop: bool,
}

/// The volume header as this process wrote it.
struct HeaderTrack {
    /// The newest header written successfully, and its copy.
    current: ImageHeader,
    copy: usize,
    /// The newest header a write was started for (it may have landed).
    attempt: ImageHeader,
    /// Sequence of the newest header known to be durable on the NAS.
    durable_seq: u64,
    /// A header write failed: find out which copy is newest before the
    /// next one.
    resync: bool,
    /// Size and sector size the volume must keep.
    min_size: u64,
    sector: u32,
}

/// Header checks a verdict can fail.
fn verdict(found: &ImageHeader, t: &HeaderTrack) -> Result<(), String> {
    let cur = &t.current;
    if found.image_uuid != cur.image_uuid {
        return Err(format!("the NAS disk now holds another volume ({})", found.image_uuid));
    }
    if found.generation > cur.generation || (found.generation == cur.generation && found.cache_uuid != cur.cache_uuid) {
        return Err(format!(
            "the volume was attached by cache {} since (generation {}, this cache attached {})",
            found.cache_uuid, found.generation, cur.generation
        ));
    }
    if found.generation < cur.generation {
        return Err(format!(
            "the volume went back in time: its generation is {}, but this cache attached generation {} \
             (was the zvol rolled back to a snapshot, or restored?)",
            found.generation, cur.generation
        ));
    }
    if found.sequence < t.durable_seq {
        return Err(format!(
            "the volume went back in time: its header is write {} of this attach, but write {} was flushed \
             (was the zvol rolled back to a snapshot, or restored?)",
            found.sequence, t.durable_seq
        ));
    }
    if found.sequence > t.attempt.sequence {
        return Err(format!(
            "the volume header was written by something else (write {}, this process wrote up to {})",
            found.sequence, t.attempt.sequence
        ));
    }
    let same_as = |h: &ImageHeader| found.sequence != h.sequence || found == h;
    if !same_as(cur) || !same_as(&t.attempt) {
        return Err(format!("the volume header (write {}) was changed by something else", found.sequence));
    }
    Ok(())
}

type Job = Box<dyn FnOnce() + Send>;

/// Threads that run NAS requests. A thread stuck in a request that will
/// never finish only costs a thread; more are started as needed, up to a
/// limit, and idle ones exit.
struct Pool {
    q: Mutex<PoolQ>,
    work: Condvar,
    max: usize,
}

struct PoolQ {
    jobs: VecDeque<Job>,
    idle: usize,
    threads: usize,
    stop: bool,
}

const POOL_MAX: usize = 96;
const POOL_KEEP: usize = 4;
const POOL_IDLE: Duration = Duration::from_secs(30);

impl Pool {
    fn new(max: usize) -> Arc<Pool> {
        Arc::new(Pool {
            q: Mutex::new(PoolQ { jobs: VecDeque::new(), idle: 0, threads: 0, stop: false }),
            work: Condvar::new(),
            max,
        })
    }

    fn lock(&self) -> MutexGuard<'_, PoolQ> {
        self.q.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn submit(self: &Arc<Self>, job: Job) {
        let mut q = self.lock();
        q.jobs.push_back(job);
        if q.idle < q.jobs.len() && q.threads < self.max {
            let me = self.clone();
            let spawned = std::thread::Builder::new().name("nasdisk-nas".into()).spawn(move || me.worker());
            if spawned.is_ok() {
                q.threads += 1;
            }
        }
        drop(q);
        self.work.notify_one();
    }

    fn worker(&self) {
        let mut q = self.lock();
        loop {
            if let Some(job) = q.jobs.pop_front() {
                drop(q);
                job();
                q = self.lock();
                continue;
            }
            if q.stop {
                break;
            }
            q.idle += 1;
            let (g, t) = self.work.wait_timeout(q, POOL_IDLE).unwrap_or_else(|e| e.into_inner());
            q = g;
            q.idle -= 1;
            if t.timed_out() && q.jobs.is_empty() && q.threads > POOL_KEEP {
                break;
            }
        }
        q.threads -= 1;
    }

    fn stop(&self) {
        self.lock().stop = true;
        self.work.notify_all();
    }
}

/// Where a request's result goes.
struct Slot<R> {
    m: Mutex<SlotState<R>>,
    done: Condvar,
}

enum SlotState<R> {
    Queued,
    Running,
    Done(io::Result<R>),
    /// The caller gave up before the request started: it never runs.
    Cancelled,
    /// The caller gave up while it ran.
    Abandoned,
}

enum Outcome<R> {
    Done(io::Result<R>),
    TimedOut,
}

struct Inner {
    device: Arc<dyn NasDevice>,
    opts: LinkOptions,
    st: Mutex<State>,
    changed: Condvar,
    header: Mutex<HeaderTrack>,
    /// Serializes header writes and checks.
    header_io: Mutex<()>,
    pool: Option<Arc<Pool>>,
    bufs: BufPool,
    timeouts: AtomicU64,
    probes: AtomicU64,
    conn_checks: AtomicU64,
    conn_ns: AtomicU64,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(p) = &self.pool {
            p.stop();
        }
    }
}

/// The NAS link of one engine.
pub(crate) struct NasLink {
    inner: Arc<Inner>,
    monitor: Mutex<Option<JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

impl NasLink {
    /// A link over `dev`, the volume as `device` opened it. `header` is the
    /// volume's newest header and `copy` the copy that holds it.
    pub(crate) fn new(
        device: Arc<dyn NasDevice>,
        dev: Arc<dyn Storage>,
        header: ImageHeader,
        copy: usize,
        opts: LinkOptions,
    ) -> NasLink {
        let now = Instant::now();
        let min_size = header.data_offset + header.virtual_size;
        let sector = dev.sector_size();
        let inner = Inner {
            device,
            opts,
            st: Mutex::new(State {
                state: LinkState::Up,
                since: now,
                reason: String::new(),
                outages: 0,
                up_epoch: 0,
                incarnation: 0,
                dev,
                abandoned: 0,
                abandoned_writes: 0,
                probing: false,
                next_probe: now,
                conn: None,
                stop: false,
            }),
            changed: Condvar::new(),
            header: Mutex::new(HeaderTrack {
                current: header.clone(),
                copy,
                attempt: header,
                durable_seq: 0,
                resync: false,
                min_size,
                sector,
            }),
            header_io: Mutex::new(()),
            pool: (!opts.wait.is_zero()).then(|| Pool::new(POOL_MAX)),
            bufs: BufPool::new(32, 16 << 20),
            timeouts: AtomicU64::new(0),
            probes: AtomicU64::new(0),
            conn_checks: AtomicU64::new(0),
            conn_ns: AtomicU64::new(0),
        };
        let conn = inner.connection();
        lock(&inner.st).conn = conn;
        NasLink { inner: Arc::new(inner), monitor: Mutex::new(None) }
    }

    pub(crate) fn due(&self, class: Class) -> Due {
        let o = &self.inner.opts;
        let wait = match class {
            Class::Foreground | Class::Advisory => o.wait,
            Class::Writeback => o.writeback_wait,
        };
        Due { class, deadline: Instant::now() + wait, epoch: None }
    }

    /// A deadline a third longer than [`NasLink::due`], for operations that
    /// flush the NAS: a flush waits for everything the NAS holds unflushed.
    pub(crate) fn due_flush(&self, class: Class) -> Due {
        let d = self.due(class);
        let extra = match class {
            Class::Writeback => self.inner.opts.writeback_wait,
            _ => self.inner.opts.wait,
        } / 3;
        Due { deadline: d.deadline + extra, ..d }
    }

    pub(crate) fn state(&self) -> LinkState {
        lock(&self.inner.st).state
    }

    /// Counts the times the link came up again; writeback starts again from
    /// the verified point when it changes.
    pub(crate) fn up_epoch(&self) -> u64 {
        lock(&self.inner.st).up_epoch
    }

    pub(crate) fn status(&self) -> LinkStatus {
        let st = lock(&self.inner.st);
        LinkStatus {
            state: st.state,
            duration: st.since.elapsed(),
            reason: st.reason.clone(),
            outages: st.outages,
            abandoned: st.abandoned,
            timeouts: self.inner.timeouts.load(Relaxed),
            connection_checks: self.inner.conn_checks.load(Relaxed),
            connection_check_time: Duration::from_nanos(self.inner.conn_ns.load(Relaxed)),
        }
    }

    pub(crate) fn read(&self, off: u64, buf: &mut [u8], due: Due) -> io::Result<()> {
        let len = buf.len();
        let inner = self.inner.clone();
        let b = self.inner.request(due, false, || {
            let inner = inner.clone();
            move |dev: &dyn Storage| {
                let mut b = inner.bufs.take(len);
                match dev.read_at(off, &mut b) {
                    Ok(()) => Ok(b),
                    Err(e) => {
                        inner.bufs.put(b);
                        Err(e)
                    }
                }
            }
        })?;
        buf.copy_from_slice(&b);
        self.inner.bufs.put(b);
        Ok(())
    }

    pub(crate) fn write(&self, off: u64, data: &[u8], due: Due) -> io::Result<()> {
        self.inner.write(off, data, due)
    }

    /// Flushes the NAS. A header written before is durable afterwards only
    /// if the connection did not change meanwhile: the caller then calls
    /// [`NasLink::header_durable`].
    pub(crate) fn flush(&self, due: Due) -> io::Result<()> {
        self.inner.request(due, false, || |dev: &dyn Storage| dev.flush())
    }

    pub(crate) fn trim(&self, off: u64, len: u64, due: Due) -> io::Result<()> {
        self.inner.request(due, true, || move |dev: &dyn Storage| dev.trim(off, len))
    }

    /// The connection that carries the volume now (`None` if it cannot be
    /// told within a few seconds).
    pub(crate) fn connection(&self) -> Option<String> {
        self.inner.connection()
    }

    /// Records that the header with sequence `seq` is durable on the NAS.
    pub(crate) fn header_durable(&self, seq: u64) {
        let mut t = lock(&self.inner.header);
        t.durable_seq = t.durable_seq.max(seq);
    }

    /// Writes the header that follows the newest one after `change`, into
    /// the other copy. It is durable after the next NAS flush.
    pub(crate) fn write_header(&self, change: impl FnOnce(&mut ImageHeader), due: Due) -> io::Result<ImageHeader> {
        self.inner.write_header(change, due)
    }

    /// Reads the volume header back and compares it with the one this
    /// process wrote. One that differs fences the link.
    pub(crate) fn check_header(&self, due: Due) -> io::Result<()> {
        self.inner.check_header(due)
    }

    /// Probes the NAS if the link is down and a probe is due; returns the
    /// state afterwards.
    pub(crate) fn probe_if_due(&self) -> LinkState {
        self.inner.probe_if_due()
    }

    /// Fences the link: nothing is written to the volume again.
    #[cfg(test)]
    pub(crate) fn fence(&self, why: &str) {
        self.inner.fence(why.to_string());
    }

    /// Starts the thread that probes while the link is down and checks the
    /// header while it is up.
    pub(crate) fn start_monitor(&self) -> io::Result<()> {
        let mut slot = lock(&self.monitor);
        if slot.is_none() && !self.inner.opts.check_interval.is_zero() {
            let weak = Arc::downgrade(&self.inner);
            *slot = Some(std::thread::Builder::new().name("nasdisk-link".into()).spawn(move || monitor(weak))?);
        }
        Ok(())
    }

    /// Stops the background thread. Requests still work.
    pub(crate) fn stop_monitor(&self) {
        lock(&self.inner.st).stop = true;
        self.inner.changed.notify_all();
        if let Some(h) = lock(&self.monitor).take() {
            let _ = h.join();
        }
    }
}

impl Drop for NasLink {
    fn drop(&mut self) {
        self.stop_monitor();
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.st)
    }

    fn write(self: &Arc<Self>, off: u64, data: &[u8], due: Due) -> io::Result<()> {
        let mut b = self.bufs.take(data.len());
        b.copy_from_slice(data);
        let b = Arc::new(b);
        self.request(due, true, || {
            let b = b.clone();
            move |dev: &dyn Storage| dev.write_at(off, &b)
        })?;
        if let Ok(b) = Arc::try_unwrap(b) {
            self.bufs.put(b);
        }
        Ok(())
    }

    fn write_header(self: &Arc<Self>, change: impl FnOnce(&mut ImageHeader), due: Due) -> io::Result<ImageHeader> {
        let _io = lock(&self.header_io);
        if lock(&self.header).resync {
            // A header write failed and may or may not have landed: find
            // the newest copy, and check that it is ours.
            let (found, copy) = self.read_header(due)?;
            let mut t = lock(&self.header);
            if let Err(why) = verdict(&found, &t) {
                drop(t);
                self.fence(why.clone());
                return Err(fault_error(Fault::NasDown, why));
            }
            t.current = found;
            t.copy = copy;
            t.resync = false;
        }
        let (cur, copy, attempt_seq) = {
            let t = lock(&self.header);
            (t.current.clone(), t.copy, t.attempt.sequence)
        };
        let mut next = format::next_image(&cur, change);
        next.sequence = next.sequence.max(attempt_seq + 1);
        let other = 1 - copy.min(1);
        lock(&self.header).attempt = next.clone();
        let r = self.write(IMAGE_HEADER_OFFSETS[other], &next.encode(), due);
        let mut t = lock(&self.header);
        match r {
            Ok(()) => {
                t.current = next.clone();
                t.copy = other;
                Ok(next)
            }
            Err(e) => {
                t.resync = true;
                Err(e)
            }
        }
    }

    fn check_header(self: &Arc<Self>, due: Due) -> io::Result<()> {
        let _io = lock(&self.header_io);
        let (found, _) = self.read_header(due)?;
        let t = lock(&self.header);
        if let Err(why) = verdict(&found, &t) {
            drop(t);
            self.fence(why.clone());
            return Err(fault_error(Fault::NasDown, why));
        }
        Ok(())
    }

    /// Runs one request: waits for the link as its class allows, runs it
    /// with the deadline, and takes the link down if it fails or times out.
    /// A foreground request that failed waits for the probes' verdict: if
    /// the link comes back through a new handle or connection the request
    /// is tried once more; if it comes back as it was, the error was the
    /// request's own and is returned.
    fn request<R, F>(self: &Arc<Self>, due: Due, changes: bool, make: impl Fn() -> F) -> io::Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&dyn Storage) -> io::Result<R> + Send + 'static,
    {
        let mut retried = false;
        loop {
            let (dev, incarnation) = self.admit(due)?;
            match self.run(make(), dev, due.deadline, changes) {
                Outcome::Done(Ok(r)) => return Ok(r),
                Outcome::Done(Err(e)) => {
                    if due.class == Class::Advisory {
                        return Err(e);
                    }
                    self.go_down(format!("a NAS request failed: {e}"));
                    if due.class != Class::Foreground || retried {
                        return Err(e);
                    }
                    match self.verdict_after_failure(due, incarnation) {
                        Verdict::Same => return Err(e),
                        Verdict::Changed => retried = true,
                        Verdict::Down(f) => return Err(f),
                    }
                }
                Outcome::TimedOut => {
                    let msg = format!("the NAS did not answer within {}", secs(self.wait_of(due.class)));
                    self.go_down(msg.clone());
                    return Err(fault_error(Fault::NasWaiting, msg));
                }
            }
        }
    }

    fn wait_of(&self, class: Class) -> Duration {
        match class {
            Class::Writeback => self.opts.writeback_wait,
            _ => self.opts.wait,
        }
    }

    /// Waits until the link is up (as the class allows) and returns its
    /// handle and incarnation.
    fn admit(&self, due: Due) -> io::Result<(Arc<dyn Storage>, u64)> {
        let mut st = self.lock();
        let mut probed = false;
        loop {
            match st.state {
                LinkState::Up if due.epoch.is_some_and(|e| e != st.up_epoch) => {
                    return Err(fault_error(
                        Fault::NasWaiting,
                        "the NAS was unreachable since writeback last started from its verified point",
                    ))
                }
                LinkState::Up => return Ok((st.dev.clone(), st.incarnation)),
                LinkState::Fenced => {
                    return Err(fault_error(Fault::NasDown, format!("the NAS volume is not used: {}", st.reason)))
                }
                LinkState::Down => {}
            }
            let down_for = st.since.elapsed();
            let fail_fast = due.class == Class::Foreground && down_for >= self.opts.fail_fast;
            if fail_fast {
                return Err(fault_error(
                    Fault::NasDown,
                    format!("the NAS has not answered for {}: {}", secs(down_for), st.reason),
                ));
            }
            let now = Instant::now();
            let may_probe = due.class != Class::Advisory && (self.pool.is_some() || !probed);
            if may_probe && !st.probing && st.abandoned_writes == 0 && now >= st.next_probe {
                drop(st);
                self.probe();
                probed = true;
                st = self.lock();
                continue;
            }
            let not_up = || fault_error(Fault::NasWaiting, format!("the NAS is not reachable: {}", self.lock().reason));
            if due.class != Class::Foreground || self.pool.is_none() || now >= due.deadline {
                drop(st);
                return Err(not_up());
            }
            let until = if st.probing || st.abandoned_writes > 0 { due.deadline } else { st.next_probe };
            let wait = until.min(due.deadline).saturating_duration_since(now).max(Duration::from_millis(1));
            st = self.changed.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// After a foreground request failed and took the link down: waits for
    /// the probes' verdict until the deadline.
    fn verdict_after_failure(&self, due: Due, incarnation: u64) -> Verdict {
        match self.admit(due) {
            Ok((_, now)) if now == incarnation => Verdict::Same,
            Ok(_) => Verdict::Changed,
            Err(e) => Verdict::Down(e),
        }
    }

    /// Runs a request with a deadline: on the pool, or inline without one.
    fn run<R, F>(self: &Arc<Self>, f: F, dev: Arc<dyn Storage>, deadline: Instant, changes: bool) -> Outcome<R>
    where
        R: Send + 'static,
        F: FnOnce(&dyn Storage) -> io::Result<R> + Send + 'static,
    {
        let Some(pool) = &self.pool else { return Outcome::Done(f(&*dev)) };
        let slot = Arc::new(Slot { m: Mutex::new(SlotState::Queued), done: Condvar::new() });
        let (s, me) = (slot.clone(), self.clone());
        pool.submit(Box::new(move || {
            {
                let mut g = lock(&s.m);
                if matches!(*g, SlotState::Cancelled) {
                    return;
                }
                *g = SlotState::Running;
            }
            let r = f(&*dev);
            drop(dev);
            let mut g = lock(&s.m);
            if matches!(*g, SlotState::Abandoned) {
                drop(g);
                me.abandoned_done(changes);
                return;
            }
            *g = SlotState::Done(r);
            drop(g);
            s.done.notify_all();
        }));
        let mut g = lock(&slot.m);
        loop {
            if let SlotState::Done(_) = &*g {
                let SlotState::Done(r) = std::mem::replace(&mut *g, SlotState::Cancelled) else { unreachable!() };
                return Outcome::Done(r);
            }
            let now = Instant::now();
            if now >= deadline {
                if matches!(*g, SlotState::Running) {
                    *g = SlotState::Abandoned;
                    // Counted before the slot lock is released, so the
                    // thread cannot report it finished first.
                    let mut st = self.lock();
                    st.abandoned += 1;
                    st.abandoned_writes += changes as u64;
                } else {
                    *g = SlotState::Cancelled;
                }
                self.timeouts.fetch_add(1, Relaxed);
                return Outcome::TimedOut;
            }
            g = slot.done.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn abandoned_done(&self, changes: bool) {
        let mut st = self.lock();
        st.abandoned -= 1;
        st.abandoned_writes -= changes as u64;
        drop(st);
        self.changed.notify_all();
    }

    fn go_down(&self, reason: String) {
        let mut st = self.lock();
        if st.state == LinkState::Up {
            st.state = LinkState::Down;
            st.since = Instant::now();
            st.outages += 1;
            st.next_probe = st.since;
            crate::engine::warn_now(&format!("NAS link down: {reason}"));
            st.reason = reason;
        }
        drop(st);
        self.changed.notify_all();
    }

    fn fence(&self, why: String) {
        let mut st = self.lock();
        if st.state != LinkState::Fenced {
            st.state = LinkState::Fenced;
            st.since = Instant::now();
            crate::engine::warn_now(&format!(
                "the NAS volume is no longer used (fenced): {why}. Writes stay in the cache's write log until \
                 nasdisk is restarted"
            ));
            st.reason = why;
        }
        drop(st);
        self.changed.notify_all();
    }

    fn probe_if_due(&self) -> LinkState {
        let st = self.lock();
        if st.state == LinkState::Down && !st.probing && st.abandoned_writes == 0 && Instant::now() >= st.next_probe {
            drop(st);
            return self.probe();
        }
        st.state
    }

    /// One attempt to bring the link up: reads the header (through a new
    /// handle if the old one fails) and checks it. A new handle or a new
    /// connection makes a new incarnation.
    fn probe(&self) -> LinkState {
        let dev = {
            let mut st = self.lock();
            if st.state != LinkState::Down || st.probing || st.abandoned_writes > 0 {
                return st.state;
            }
            st.probing = true;
            st.dev.clone()
        };
        self.probes.fetch_add(1, Relaxed);
        let deadline = Instant::now() + self.opts.wait.min(Duration::from_secs(5));
        let result = self.probe_with(dev, deadline);
        let conn = match &result {
            Ok(_) => Some(self.connection()),
            Err(_) => None,
        };
        let mut st = self.lock();
        st.probing = false;
        st.next_probe = Instant::now() + self.opts.probe_interval;
        match result {
            Err(why) => {
                if st.state == LinkState::Down {
                    st.reason = why;
                }
            }
            Ok((dev, new_handle)) if st.state == LinkState::Down => {
                let down_for = st.since.elapsed();
                let new_conn = self.note_connection(&mut st, conn.flatten());
                st.incarnation += (new_handle || new_conn) as u64;
                st.dev = dev;
                st.state = LinkState::Up;
                st.since = Instant::now();
                st.up_epoch += 1;
                crate::engine::warn_now(&format!(
                    "NAS link up again after {}{}",
                    secs(down_for),
                    if new_handle { " (the disk was opened again)" } else { "" }
                ));
            }
            Ok(_) => {}
        }
        let state = st.state;
        drop(st);
        self.changed.notify_all();
        state
    }

    /// Reads and checks the header; returns the handle to use and whether
    /// it is a new one, or why the link stays down. The current handle is
    /// tried first; the disk is opened again only if it fails (a dead
    /// handle), not if it times out (the NAS is not answering, and a new
    /// handle would reach it the same way). Fences the link if the header
    /// is not ours.
    fn probe_with(&self, dev: Arc<dyn Storage>, deadline: Instant) -> Result<(Arc<dyn Storage>, bool), String> {
        let mut found = self.read_header_on(&dev, deadline);
        let mut handle = (dev, false);
        if let Err(e) = &found {
            if e.kind() == io::ErrorKind::TimedOut {
                return Err("the NAS did not answer a read of the volume header".into());
            }
            let device = self.device.clone();
            let opened = match &self.pool {
                None => device.open(),
                Some(_) => match self.run_plain(move || device.open(), deadline) {
                    Some(r) => r,
                    None => return Err("opening the NAS disk again did not finish in time".into()),
                },
            };
            let new = opened.map_err(|e| format!("cannot open the NAS disk again: {e}"))?;
            found = self.read_header_on(&new, deadline);
            handle = (new, true);
        }
        let (h, _) = found.map_err(|e| format!("cannot read the volume header: {e}"))?;
        let t = lock(&self.header);
        if handle.0.sector_size() != t.sector || handle.0.size() < t.min_size {
            let why = format!(
                "the NAS disk came back with {} bytes of {}-byte sectors; the volume needs {} bytes of {}-byte sectors",
                handle.0.size(),
                handle.0.sector_size(),
                t.min_size,
                t.sector
            );
            drop(t);
            self.fence(why.clone());
            return Err(why);
        }
        if let Err(why) = verdict(&h, &t) {
            drop(t);
            self.fence(why.clone());
            return Err(why);
        }
        Ok(handle)
    }

    /// Runs a closure on the pool with a deadline; `None` if it did not
    /// finish in time.
    fn run_plain<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static, deadline: Instant) -> Option<R> {
        let Some(pool) = &self.pool else { return Some(f()) };
        let slot = Arc::new((Mutex::new(None), Condvar::new()));
        let s = slot.clone();
        pool.submit(Box::new(move || {
            let r = f();
            *lock(&s.0) = Some(r);
            s.1.notify_all();
        }));
        let mut g = lock(&slot.0);
        loop {
            if let Some(r) = g.take() {
                return Some(r);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            g = slot.1.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Records the connection the NAS disk is reached through; true if it
    /// changed. In write-through mode a change is worth a warning, since
    /// nothing else notices it there.
    /// A connection that cannot be found out keeps the one seen last and
    /// counts as changed, so a failed request is tried once more.
    fn note_connection(&self, st: &mut State, now: Option<String>) -> bool {
        let Some(now) = now else { return st.conn.is_some() };
        let before = st.conn.replace(now.clone());
        let changed = before.as_ref().is_some_and(|b| *b != now);
        if changed && !self.opts.write_back {
            crate::engine::warn_now(&format!(
                "the NAS connection was made again ({} -> {now}): writes the NAS had not yet flushed may be lost if \
                 the NAS restarted",
                before.as_deref().unwrap_or("?"),
            ));
        }
        changed
    }

    fn connection(&self) -> Option<String> {
        let device = self.device.clone();
        let t = Instant::now();
        let deadline = t + self.opts.wait.min(Duration::from_secs(5));
        let c = self.run_plain(move || device.connection(), deadline).flatten();
        self.conn_checks.fetch_add(1, Relaxed);
        self.conn_ns.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        c
    }

    /// Reads both header copies through the link and picks the newest.
    fn read_header(self: &Arc<Self>, due: Due) -> io::Result<(ImageHeader, usize)> {
        let mut blocks = Vec::with_capacity(2);
        for off in IMAGE_HEADER_OFFSETS {
            let me = self.clone();
            let b = self.request(due, false, || {
                let me = me.clone();
                move |dev: &dyn Storage| {
                    let mut b = me.bufs.take(HEADER_SIZE);
                    dev.read_at(off, &mut b).map(|()| b)
                }
            })?;
            blocks.push(b);
        }
        pick(&blocks)
    }

    /// Reads both header copies through `dev`, bypassing the link's state
    /// (probes).
    fn read_header_on(&self, dev: &Arc<dyn Storage>, deadline: Instant) -> io::Result<(ImageHeader, usize)> {
        let mut blocks = Vec::with_capacity(2);
        for off in IMAGE_HEADER_OFFSETS {
            let d = dev.clone();
            let read = move || {
                let mut b = AlignedBuf::zeroed(HEADER_SIZE);
                d.read_at(off, &mut b).map(|()| b)
            };
            match &self.pool {
                None => blocks.push(read()?),
                Some(_) => match self.run_plain(read, deadline) {
                    Some(r) => blocks.push(r?),
                    None => {
                        self.timeouts.fetch_add(1, Relaxed);
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "the NAS did not answer"));
                    }
                },
            }
        }
        pick(&blocks)
    }
}

enum Verdict {
    /// The link came back as it was: the error was the request's own.
    Same,
    /// It came back through a new handle or connection.
    Changed,
    Down(io::Error),
}

fn pick(blocks: &[AlignedBuf]) -> io::Result<(ImageHeader, usize)> {
    if blocks.iter().all(|b| b.iter().all(|&x| x == 0)) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the volume header is blank"));
    }
    match format::pick_image([ImageHeader::decode(&blocks[0]), ImageHeader::decode(&blocks[1])])? {
        ImageState::Formatted { header, copy } => Ok((header, copy)),
        ImageState::Blank => Err(io::Error::new(io::ErrorKind::InvalidData, "the volume header is blank")),
    }
}

/// The background thread: probes while the link is down, checks the
/// header and watches the connection while it is up. It holds the link
/// only while working, so dropping the link ends it.
fn monitor(weak: Weak<Inner>) {
    let mut last_check = Instant::now();
    loop {
        let Some(inner) = weak.upgrade() else { return };
        let (state, stop) = {
            let st = inner.lock();
            (st.state, st.stop)
        };
        if stop {
            return;
        }
        match state {
            LinkState::Down => {
                inner.probe_if_due();
            }
            LinkState::Up if last_check.elapsed() >= inner.opts.check_interval => {
                last_check = Instant::now();
                let due = Due { class: Class::Writeback, deadline: Instant::now() + inner.opts.wait, epoch: None };
                let _ = inner.check_header(due);
                let now = inner.connection();
                let mut st = inner.lock();
                inner.note_connection(&mut st, now);
            }
            _ => {}
        }
        drop(inner);
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{ImageHeader, FORMAT_VERSION, IMAGE_DATA_OFFSET};
    use crate::storage::MemStorage;
    use crate::Uuid;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    const MS: Duration = Duration::from_millis(1);

    fn header() -> ImageHeader {
        ImageHeader {
            version: FORMAT_VERSION,
            flags: 0,
            generation: 3,
            image_uuid: Uuid::from_random([1; 16]),
            cache_uuid: Uuid::from_random([2; 16]),
            virtual_size: 4 << 20,
            data_offset: IMAGE_DATA_OFFSET,
            logical_block: 512,
            physical_block: 4096,
            created: 0,
            attached: 0,
            sequence: 1,
            marker: 0,
            label: "t".into(),
        }
    }

    /// A NAS volume whose requests can be held until released, can fail,
    /// and records the writes that reached it, in order.
    struct Nas {
        mem: MemStorage,
        hold: Mutex<bool>,
        released: Condvar,
        fail: AtomicBool,
        fail_once: AtomicBool,
        bad: Mutex<Option<(u64, u64)>>,
        writes: Mutex<Vec<(u64, u8)>>,
        running: AtomicUsize,
    }

    impl Nas {
        fn new() -> Arc<Nas> {
            let mem = MemStorage::new(IMAGE_DATA_OFFSET + (4 << 20), 512);
            mem.write_at(0, &header().encode()).unwrap();
            Arc::new(Nas {
                mem,
                hold: Mutex::new(false),
                released: Condvar::new(),
                fail: AtomicBool::new(false),
                fail_once: AtomicBool::new(false),
                bad: Mutex::new(None),
                writes: Mutex::new(Vec::new()),
                running: AtomicUsize::new(0),
            })
        }

        fn hold(&self, on: bool) {
            *lock(&self.hold) = on;
            self.released.notify_all();
        }

        fn gate(&self, off: u64, len: usize) -> io::Result<()> {
            self.running.fetch_add(1, Relaxed);
            let mut h = lock(&self.hold);
            while *h {
                h = self.released.wait(h).unwrap();
            }
            drop(h);
            self.running.fetch_sub(1, Relaxed);
            if self.fail.load(Relaxed) {
                return Err(io::Error::other("the device is gone"));
            }
            if self.fail_once.swap(false, Relaxed) {
                return Err(io::Error::other("the connection was reset"));
            }
            if lock(&self.bad).is_some_and(|(s, e)| off < e && off + len as u64 > s) {
                return Err(io::Error::other("bad block"));
            }
            Ok(())
        }
    }

    impl Storage for Nas {
        fn size(&self) -> u64 {
            self.mem.size()
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
            self.gate(off, buf.len())?;
            self.mem.read_at(off, buf)
        }
        fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
            self.gate(off, buf.len())?;
            lock(&self.writes).push((off, buf[0]));
            self.mem.write_at(off, buf)
        }
        fn flush(&self) -> io::Result<()> {
            self.gate(0, 0)
        }
    }

    /// Opens `handles` in turn (the last one again once they run out).
    struct Device {
        handles: Mutex<Vec<Arc<Nas>>>,
        opens: AtomicUsize,
        conn: Mutex<Option<String>>,
    }

    impl NasDevice for Device {
        fn open(&self) -> io::Result<Arc<dyn Storage>> {
            self.opens.fetch_add(1, Relaxed);
            let mut h = lock(&self.handles);
            let n = if h.len() > 1 { h.remove(0) } else { h[0].clone() };
            Ok(n)
        }
        fn connection(&self) -> Option<String> {
            lock(&self.conn).clone()
        }
    }

    fn opts() -> LinkOptions {
        LinkOptions {
            wait: 150 * MS,
            writeback_wait: 150 * MS,
            fail_fast: Duration::from_secs(60),
            probe_interval: 10 * MS,
            check_interval: Duration::ZERO,
            write_back: true,
        }
    }

    fn link_over(handles: Vec<Arc<Nas>>, opts: LinkOptions) -> (NasLink, Arc<Device>) {
        let device =
            Arc::new(Device { handles: Mutex::new(handles), opens: AtomicUsize::new(0), conn: Mutex::new(None) });
        let dev = device.open().unwrap();
        (NasLink::new(device.clone(), dev, header(), 0, opts), device)
    }

    fn fault(r: io::Result<()>) -> Option<Fault> {
        r.err().and_then(|e| fault_of(&e))
    }

    #[test]
    fn a_request_past_its_deadline_fails_with_not_ready_and_takes_the_link_down() {
        let nas = Nas::new();
        let (link, _) = link_over(vec![nas.clone()], opts());
        nas.hold(true);
        let t0 = Instant::now();
        let mut b = vec![0u8; 4096];
        assert_eq!(fault(link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground))), Some(Fault::NasWaiting));
        assert!(t0.elapsed() >= 150 * MS && t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        let st = link.status();
        assert_eq!((st.state, st.abandoned, st.timeouts), (LinkState::Down, 1, 1));
        nas.hold(false);
        // The next request probes and finds the NAS back.
        link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap();
        assert_eq!(link.state(), LinkState::Up);
        assert_eq!(link.up_epoch(), 1);
        let deadline = Instant::now() + Duration::from_secs(2);
        while link.status().abandoned > 0 && Instant::now() < deadline {
            std::thread::sleep(MS);
        }
        assert_eq!(link.status().abandoned, 0);
    }

    #[test]
    fn no_write_reaches_the_nas_before_an_abandoned_one_has_finished() {
        let nas = Nas::new();
        let (link, _) = link_over(vec![nas.clone()], opts());
        let at = IMAGE_DATA_OFFSET;
        nas.hold(true);
        assert_eq!(fault(link.write(at, &[1u8; 4096], link.due(Class::Writeback))), Some(Fault::NasWaiting));
        assert_eq!(link.status().abandoned, 1);
        // A newer write to the same place waits instead of overtaking it,
        // and gives up at its deadline without having been sent.
        assert_eq!(fault(link.write(at, &[2u8; 4096], link.due(Class::Foreground))), Some(Fault::NasWaiting));
        assert_eq!(nas.running.load(Relaxed), 1, "only the abandoned write is at the NAS");
        nas.hold(false);
        link.write(at, &[3u8; 4096], link.due(Class::Foreground)).unwrap();
        assert_eq!(*lock(&nas.writes), vec![(at, 1), (at, 3)]);
    }

    #[test]
    fn a_failed_request_is_tried_again_through_the_disk_opened_anew() {
        let (old, new) = (Nas::new(), Nas::new());
        new.mem.write_at(IMAGE_DATA_OFFSET, &[7u8; 4096]).unwrap();
        old.fail.store(true, Relaxed);
        let (link, device) = link_over(vec![old, new], opts());
        let mut b = vec![0u8; 4096];
        link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap();
        assert_eq!(b, vec![7u8; 4096]);
        assert_eq!(device.opens.load(Relaxed), 2);
        let st = link.status();
        assert_eq!((st.state, st.outages), (LinkState::Up, 1));
    }

    #[test]
    fn an_error_of_the_request_itself_is_returned_and_the_link_comes_back() {
        let nas = Nas::new();
        *lock(&nas.bad) = Some((IMAGE_DATA_OFFSET, IMAGE_DATA_OFFSET + 4096));
        let (link, device) = link_over(vec![nas.clone()], opts());
        let mut b = vec![0u8; 4096];
        let e = link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap_err();
        assert!(fault_of(&e).is_none() && e.to_string().contains("bad block"), "{e}");
        assert_eq!(link.state(), LinkState::Up);
        assert_eq!(device.opens.load(Relaxed), 1, "the same disk serves on");
        link.read(IMAGE_DATA_OFFSET + 4096, &mut b, link.due(Class::Foreground)).unwrap();
    }

    #[test]
    fn requests_fail_at_once_once_the_nas_has_been_away_long() {
        let nas = Nas::new();
        nas.fail.store(true, Relaxed);
        let (link, _) = link_over(vec![nas.clone()], LinkOptions { fail_fast: 300 * MS, ..opts() });
        let mut b = vec![0u8; 512];
        assert_eq!(fault(link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground))), Some(Fault::NasWaiting));
        std::thread::sleep(350 * MS);
        let t0 = Instant::now();
        assert_eq!(fault(link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground))), Some(Fault::NasDown));
        assert!(t0.elapsed() < 50 * MS);
        // Writeback and TRIMs never wait for the link.
        let t0 = Instant::now();
        assert_eq!(fault(link.trim(IMAGE_DATA_OFFSET, 512, link.due(Class::Advisory))), Some(Fault::NasWaiting));
        assert!(t0.elapsed() < 50 * MS);
    }

    #[test]
    fn writeback_requests_fail_after_the_link_went_down_and_came_back() {
        let nas = Nas::new();
        let (link, _) = link_over(vec![nas.clone()], opts());
        let epoch = link.up_epoch();
        nas.fail.store(true, Relaxed);
        assert!(link.write(IMAGE_DATA_OFFSET, &[1u8; 512], link.due(Class::Writeback)).is_err());
        nas.fail.store(false, Relaxed);
        std::thread::sleep(20 * MS);
        let mut b = vec![0u8; 512];
        link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap();
        assert_ne!(link.up_epoch(), epoch);
        let due = link.due(Class::Writeback).in_epoch(epoch);
        assert_eq!(fault(link.write(IMAGE_DATA_OFFSET, &[2u8; 512], due)), Some(Fault::NasWaiting));
        let due = link.due(Class::Writeback).in_epoch(link.up_epoch());
        link.write(IMAGE_DATA_OFFSET, &[3u8; 512], due).unwrap();
    }

    #[test]
    fn a_failed_request_is_tried_again_if_the_nas_connection_changed() {
        let nas = Nas::new();
        let device = Arc::new(Device {
            handles: Mutex::new(vec![nas.clone()]),
            opens: AtomicUsize::new(0),
            conn: Mutex::new(Some("session 1".into())),
        });
        let dev = device.open().unwrap();
        let link = NasLink::new(device.clone(), dev, header(), 0, opts());
        let mut b = AlignedBuf::zeroed(4096);
        // The same connection: the error was the request's own.
        nas.fail_once.store(true, Relaxed);
        let e = link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap_err();
        assert!(e.to_string().contains("reset"), "{e}");
        // A new connection (the NAS came back): tried once more, through
        // the same handle.
        nas.fail_once.store(true, Relaxed);
        *lock(&device.conn) = Some("session 2".into());
        link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap();
        assert_eq!(link.state(), LinkState::Up);
        assert_eq!(device.opens.load(Relaxed), 1);
        assert_eq!(link.status().outages, 2);
    }

    #[test]
    fn a_fenced_link_writes_nothing_and_never_comes_back() {
        let nas = Nas::new();
        let (link, _) = link_over(vec![nas.clone()], opts());
        link.fence("the volume was rolled back");
        let b = AlignedBuf::zeroed(4096);
        let mut r = AlignedBuf::zeroed(4096);
        for class in [Class::Foreground, Class::Writeback, Class::Advisory] {
            assert_eq!(fault(link.write(IMAGE_DATA_OFFSET, &b, link.due(class))), Some(Fault::NasDown));
            assert_eq!(fault(link.flush(link.due(class))), Some(Fault::NasDown));
            assert_eq!(fault(link.read(IMAGE_DATA_OFFSET, &mut r, link.due(class))), Some(Fault::NasDown));
        }
        assert_eq!(fault(link.trim(IMAGE_DATA_OFFSET, 4096, link.due(Class::Advisory))), Some(Fault::NasDown));
        assert_eq!(link.probe_if_due(), LinkState::Fenced);
        assert!(lock(&nas.writes).is_empty());
        let s = link.status();
        assert_eq!(s.state, LinkState::Fenced);
        assert!(s.reason.contains("rolled back"), "{}", s.reason);
    }

    #[test]
    fn a_header_written_by_another_cache_or_older_than_ours_fences_the_link() {
        let nas = Nas::new();
        let (link, _) = link_over(vec![nas.clone()], opts());
        let due = || link.due(Class::Foreground);
        let h = link.write_header(|h| h.marker = 10, due()).unwrap();
        assert_eq!((h.sequence, h.marker), (2, 10));
        link.flush(due()).unwrap();
        link.header_durable(h.sequence);
        link.check_header(due()).unwrap();
        let h2 = link.write_header(|h| h.marker = 20, due()).unwrap();
        link.check_header(due()).unwrap();
        // The NAS loses the unflushed header write: still ours.
        nas.mem.write_at(0, &h.encode()).unwrap();
        nas.mem.write_at(64 << 10, &h.encode()).unwrap();
        link.check_header(due()).unwrap();
        // An older header than the last durable one: rolled back.
        let mut old = h.clone();
        old.sequence = 1;
        nas.mem.write_at(0, &old.encode()).unwrap();
        nas.mem.write_at(64 << 10, &old.encode()).unwrap();
        let e = link.check_header(due()).unwrap_err();
        assert_eq!(fault_of(&e), Some(Fault::NasDown));
        assert!(e.to_string().contains("back in time"), "{e}");
        assert_eq!(link.state(), LinkState::Fenced);
        let mut b = vec![0u8; 512];
        assert_eq!(fault(link.read(IMAGE_DATA_OFFSET, &mut b, due())), Some(Fault::NasDown));
        assert_eq!(link.probe_if_due(), LinkState::Fenced);
        let _ = h2;
    }

    #[test]
    fn header_verdicts() {
        let cur = header();
        let mut t = HeaderTrack {
            current: cur.clone(),
            copy: 0,
            attempt: cur.clone(),
            durable_seq: 1,
            resync: false,
            min_size: 0,
            sector: 512,
        };
        assert!(verdict(&cur, &t).is_ok());
        let mut other = cur.clone();
        other.cache_uuid = Uuid::from_random([5; 16]);
        assert!(verdict(&other, &t).unwrap_err().contains("attached by cache"));
        let mut newer = cur.clone();
        newer.generation += 1;
        assert!(verdict(&newer, &t).unwrap_err().contains("attached by cache"));
        let mut older = cur.clone();
        older.generation -= 1;
        assert!(verdict(&older, &t).unwrap_err().contains("back in time"));
        let mut ahead = cur.clone();
        ahead.sequence += 1;
        assert!(verdict(&ahead, &t).unwrap_err().contains("something else"));
        // A write was started for sequence 2 and may have landed.
        t.attempt.sequence = 2;
        t.attempt.marker = 9;
        let mut landed = cur.clone();
        landed.sequence = 2;
        landed.marker = 9;
        assert!(verdict(&landed, &t).is_ok());
        landed.marker = 8;
        assert!(verdict(&landed, &t).unwrap_err().contains("changed by something else"));
        let mut gone = cur.clone();
        gone.image_uuid = Uuid::from_random([6; 16]);
        assert!(verdict(&gone, &t).unwrap_err().contains("another volume"));
    }
}
