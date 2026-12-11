//! Writeback: copies the write log to the NAS epoch by epoch, and verifies
//! (flushes the NAS and moves the log tail) to free log space.
//!
//! Only durable records are sent, and a batch never spans two epochs.
//! Batches end on a fixed grid of log positions, and no NAS sector is sent
//! twice after the verified point until a verify has covered the first send
//! (the overlap rule), so that sending again from the verified point after a
//! crash never puts an older value over a newer one. See
//! `docs/write-back.md`.
//!
//! # Pipelining
//!
//! A driver thread reads the next batch from the log and plans its NAS
//! writes while earlier batches are in flight, queues the writes, makes
//! logged data durable, and starts verifies. Sender threads run the queued
//! writes. Batches of one epoch may be in flight together: the overlap rule
//! keeps their sectors apart. The first batch of a new epoch is queued only
//! once every earlier write was acknowledged, so the NAS still sees the
//! epochs in order. A batch counts as sent once all its writes and all
//! earlier batches are acknowledged.
//!
//! A verify thread runs one verify at a time while sending goes on. A
//! verify covers what was sent when it began. A batch that touches sectors
//! sent since the verified point waits: for the running verify if that one
//! covers them, otherwise for one that does.
//!
//! Senders also copy what they write into the read cache, as pending
//! blocks that the first verify covering their batch makes valid (see
//! [`Engine::settle_copies`]).
//!
//! The same state machine runs one step at a time on the caller's thread
//! for [`Engine::writeback_step`], [`Engine::drain`], `close` and the crash
//! simulator.

use super::*;
use crate::dirty::RangeSet;
use crate::index::AddPending;
use std::collections::VecDeque;
use std::sync::Weak;

/// What one [`Engine::writeback_step`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Sent a batch of log records to the NAS.
    Sent,
    /// Flushed the SSD so that logged records can be sent.
    Flushed,
    /// Flushed the NAS and freed log space.
    Verified,
    /// Nothing to do now.
    Idle,
    /// Waiting for the NAS, or to retry after an error.
    Waiting,
}

/// One piece of writeback work, for the crash simulator.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum SimAction {
    /// One decision of the driver: start again after an error, queue the
    /// ready batch if it may go, start a verify the overlap rule or the
    /// amount sent calls for, or read the next batch.
    Drive,
    /// Run one of the queued NAS writes, chosen by the number.
    Send(u64),
    /// Run the next part of the running verify, or start one.
    Verify,
    /// Make every completed record durable.
    Flush,
}

/// Writeback's state; the engine lock guards it.
pub(super) struct Writeback {
    /// Every record before `sent` was written to the NAS and acknowledged;
    /// `sent_seq` is the sequence number of the record there.
    sent: u64,
    sent_seq: u64,
    /// Every record before `queued` is in a batch whose writes were queued.
    queued: u64,
    queued_seq: u64,
    /// Queued batches not yet acknowledged as a whole, oldest first. They
    /// are all of one epoch.
    flight: VecDeque<Flight>,
    /// Their NAS writes that no sender has taken yet.
    jobs: VecDeque<Job>,
    /// NAS writes senders are running.
    running: u32,
    /// NAS ranges of the batches acknowledged since the running verify
    /// began (since the verified point while none runs).
    acked: RangeSet,
    /// NAS ranges the running verify covers.
    covered: RangeSet,
    /// The running verify.
    verify: Option<Verify>,
    /// The next batch, read and planned, waiting to be queued.
    ready: Option<Batch>,
    /// Why writeback must start again from the verified point.
    halt: Option<Halt>,
    /// Counts starts from the verified point: a batch read before one is
    /// not used.
    gen: u64,
    /// Callers running writeback inline: the threads start nothing new.
    paused: u32,
    /// Read-cache blocks copied from batches no verify covers yet.
    copies: Vec<CacheCopy>,
    /// The NAS connection and the link's up epoch when writeback last
    /// started from the verified point. If either changes, the NAS may have
    /// lost what was sent since.
    conn: Option<String>,
    link_epoch: u64,
    /// When the last verify began, and its target.
    last_verify: Instant,
    last_target: u64,
    last_sent: Option<Instant>,
    last_flush: Option<Instant>,
    failures: u32,
    retry_at: Option<Instant>,
    /// Waits counted for the ready batch (bit 0: an epoch boundary, bit 1:
    /// a running verify).
    counted: u8,
}

/// A queued batch.
struct Flight {
    end: u64,
    next_seq: u64,
    epoch: u64,
    /// Its writes not yet acknowledged.
    left: usize,
    /// The NAS ranges its writes cover.
    ranges: Vec<(u64, u64)>,
    /// Log bytes it holds.
    bytes: u64,
}

/// One NAS request of a batch.
struct Job {
    /// The end of its batch, which names the batch.
    batch: u64,
    link_epoch: u64,
    work: Work,
    data: Arc<AlignedBuf>,
}

enum Work {
    Write(Unit),
    Trim(u64, u64),
}

/// Records read from the log for one batch, and the NAS writes planned.
struct Batch {
    start: u64,
    end: u64,
    next_seq: u64,
    epoch: u64,
    data: Arc<AlignedBuf>,
    plan: Plan,
}

/// A verify: what it covers, and how far it got.
#[derive(Clone)]
struct Verify {
    target: u64,
    target_seq: u64,
    /// The epoch new writes join, saved in the superblock.
    log_epoch: u64,
    link_epoch: u64,
    conn: Option<String>,
    began: Instant,
    /// A thread is running it.
    taken: bool,
    /// Parts done (the simulator runs them one at a time).
    done: u8,
    /// The volume header it wrote.
    header_seq: u64,
}

/// Parts of a verify: see [`Engine::verify_part`].
const VERIFY_PARTS: u8 = 3;

enum Halt {
    /// A NAS write or a verify failed.
    Failed(io::Error),
    /// The NAS link went down and came back.
    Reconnected,
}

/// Blocks a sender copied into a read-cache slot for the batch ending at
/// `tag`.
struct CacheCopy {
    slot: u32,
    /// The slot's allocation when they were copied.
    epoch: u32,
    line: u64,
    tag: u64,
}

impl Writeback {
    pub(super) fn new(sent: u64, sent_seq: u64, conn: Option<String>, link_epoch: u64) -> Self {
        Writeback {
            sent,
            sent_seq,
            queued: sent,
            queued_seq: sent_seq,
            flight: VecDeque::new(),
            jobs: VecDeque::new(),
            running: 0,
            acked: RangeSet::default(),
            covered: RangeSet::default(),
            verify: None,
            ready: None,
            halt: None,
            gen: 0,
            paused: 0,
            copies: Vec::new(),
            conn,
            link_epoch,
            last_verify: Instant::now(),
            last_target: sent,
            last_sent: None,
            last_flush: None,
            failures: 0,
            retry_at: None,
            counted: 0,
        }
    }

    /// Log bytes queued and not yet counted as sent.
    pub(super) fn in_flight(&self) -> u64 {
        self.queued - self.sent
    }

    fn flight_bytes(&self) -> u64 {
        self.flight.iter().map(|f| f.bytes).sum()
    }

    fn quiet(&self) -> bool {
        self.running == 0 && self.verify.is_none()
    }

    /// Why the ready batch may not be queued yet, if it may not.
    fn blocker(&self, b: &Batch, max_flight: u64) -> Option<Blocker> {
        if self.flight.front().is_some_and(|f| f.epoch != b.epoch) {
            return Some(Blocker::Epoch);
        }
        if self.flight.iter().any(|f| f.ranges.iter().any(|&(s, e)| b.plan.overlaps_range(s, e))) {
            return Some(Blocker::Flight);
        }
        if b.plan.overlaps(&self.covered) {
            return Some(Blocker::Covered);
        }
        if b.plan.overlaps(&self.acked) {
            return Some(Blocker::Acked);
        }
        if !self.flight.is_empty() && self.flight_bytes() >= max_flight {
            return Some(Blocker::Room);
        }
        None
    }

    /// Queues the ready batch's writes.
    fn queue_ready(&mut self) {
        let Some(b) = self.ready.take() else { return };
        let ranges: Vec<(u64, u64)> = b.plan.ranges().collect();
        let mut left = 0;
        for u in b.plan.units {
            self.jobs.push_back(Job {
                batch: b.end,
                link_epoch: self.link_epoch,
                work: Work::Write(u),
                data: b.data.clone(),
            });
            left += 1;
        }
        for (a0, a1) in b.plan.trims {
            self.jobs.push_back(Job {
                batch: b.end,
                link_epoch: self.link_epoch,
                work: Work::Trim(a0, a1),
                data: b.data.clone(),
            });
            left += 1;
        }
        self.flight.push_back(Flight {
            end: b.end,
            next_seq: b.next_seq,
            epoch: b.epoch,
            left,
            ranges,
            bytes: b.end - b.start,
        });
        self.queued = b.end;
        self.queued_seq = b.next_seq;
        self.counted = 0;
    }

    /// Counts batches whose writes were all acknowledged, in order, as sent.
    /// Returns how many.
    fn pop_acked(&mut self, now: Instant) -> u64 {
        let mut n = 0;
        while self.flight.front().is_some_and(|f| f.left == 0) {
            let f = self.flight.pop_front().expect("a flight");
            self.sent = f.end;
            self.sent_seq = f.next_seq;
            for (s, e) in f.ranges {
                self.acked.insert(s, e);
            }
            self.last_sent = Some(now);
            n += 1;
        }
        n
    }

    /// Where writeback stands, for an error message.
    fn describe(&self, log: &LogState, max_flight: u64) -> String {
        let ready = self.ready.as_ref().map(|b| (b.start, b.end, b.epoch, self.blocker(b, max_flight)));
        format!(
            "verified {} sent {} queued {} durable {} complete {} head {}; {} batches in flight ({} writes queued, \
             {} running), ready {ready:?}, verify {:?}, halted {}",
            log.verified,
            self.sent,
            self.queued,
            log.durable,
            log.complete,
            log.head,
            self.flight.len(),
            self.jobs.len(),
            self.running,
            self.verify.as_ref().map(|v| (v.target, v.done, v.taken)),
            self.halt.is_some()
        )
    }

    /// Checks the positions (tests).
    #[cfg(test)]
    pub(super) fn check(&self, log: &LogState) {
        assert!(log.verified <= self.sent && self.sent <= self.queued && self.queued <= log.durable);
        assert_eq!(log.sent, self.sent);
        assert!(self.verify.as_ref().map_or(true, |v| v.target > log.verified && v.target <= self.sent));
        let mut at = self.sent;
        for f in &self.flight {
            assert!(f.end > at && f.end <= self.queued);
            at = f.end;
        }
        assert_eq!(at, self.queued, "queued batches end where writeback queued up to");
    }
}

/// Why the ready batch waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Blocker {
    /// It begins a new epoch, and earlier writes are in flight.
    Epoch,
    /// It touches sectors writes in flight cover.
    Flight,
    /// It touches sectors the running verify covers.
    Covered,
    /// It touches sectors sent since the running verify began (since the
    /// verified point while none runs): a verify must cover them first.
    Acked,
    /// Enough is in flight.
    Room,
}

enum Piece {
    /// Bytes at this offset of the batch buffer.
    Data(usize),
    Zero,
}

/// One NAS write: whole NAS sectors `[start, end)` of the virtual disk.
struct Unit {
    start: u64,
    end: u64,
    /// Sorted, disjoint pieces of new data.
    pieces: Vec<(u64, u64, Piece)>,
    /// Sector ranges not fully covered by pieces: read from the NAS first.
    gaps: Vec<(u64, u64)>,
}

struct Plan {
    units: Vec<Unit>,
    /// Whole NAS sectors to trim.
    trims: Vec<(u64, u64)>,
}

impl Plan {
    fn ranges(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.units.iter().map(|u| (u.start, u.end)).chain(self.trims.iter().copied())
    }

    fn overlaps(&self, set: &RangeSet) -> bool {
        !set.is_empty() && self.ranges().any(|(s, e)| set.overlaps(s, e))
    }

    fn overlaps_range(&self, s: u64, e: u64) -> bool {
        self.ranges().any(|(a, b)| a < e && s < b)
    }
}

/// Largest NAS write a batch is coalesced into.
const MAX_UNIT: u64 = 1 << 20;

/// How a caller runs writeback.
#[derive(Clone, Copy)]
struct Mode {
    /// Flush the SSD as soon as there is something to flush, verify as
    /// soon as nothing is left to send, and ignore the pause after an error
    /// (drain).
    eager: bool,
    /// Follow the timers that batch up SSD and NAS flushes (not in the
    /// simulator, whose runs must depend on their seed only).
    timers: bool,
    /// Read the next batch while others are in flight (the threads, and
    /// the simulator).
    ahead: bool,
    /// The caller runs the verifies it begins (else the verify thread or
    /// the simulator does).
    runs_verify: bool,
}

const THREADS: Mode = Mode { eager: false, timers: true, ahead: true, runs_verify: false };
const STEP: Mode = Mode { eager: false, timers: true, ahead: false, runs_verify: true };
const DRAIN: Mode = Mode { eager: true, timers: true, ahead: false, runs_verify: true };

/// What writeback does next.
enum Action {
    /// Make the log durable up to here.
    Flush(u64),
    /// Read and plan the batch at `start`.
    Plan { start: u64, seq: u64, durable: u64, gen: u64 },
    /// A verify began.
    Verify,
    /// Start again from the verified point.
    Restart,
    /// The NAS is unreachable: look for it.
    Probe,
    /// Nothing to do until then (or until something happens).
    Wait(Option<Instant>),
    /// Waiting for the NAS, or to retry after an error, until then.
    Waiting(Instant),
}

/// A pause of the writeback threads; they go on when it is dropped.
struct Paused<'a> {
    engine: &'a Engine,
    _exec: MutexGuard<'a, ()>,
}

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        self.engine.lock().wb.paused -= 1;
        self.engine.wb_work.notify_all();
        self.engine.progress.notify_all();
    }
}

/// An error like `e`, for a second report of it.
fn again(e: &io::Error) -> io::Error {
    match crate::link::fault_of(e) {
        Some(f) => fault_error(f, e.to_string()),
        None => io::Error::new(e.kind(), e.to_string()),
    }
}

impl Engine {
    /// Starts writeback's threads: a driver, a verify thread and
    /// `writeback_parallel` senders. Does nothing for a write-through cache
    /// or if they run already. They stop at [`Engine::close`], or soon after
    /// the engine is dropped.
    pub fn start_writeback(self: &Arc<Self>) -> io::Result<()> {
        if self.wlog.is_none() {
            return Ok(());
        }
        let mut threads = self.wb_threads.lock().unwrap_or_else(|e| e.into_inner());
        if !threads.is_empty() {
            return Ok(());
        }
        let spawn = |name: &str, f: fn(Weak<Engine>)| {
            let weak = Arc::downgrade(self);
            std::thread::Builder::new().name(name.into()).spawn(move || f(weak))
        };
        threads.push(spawn("nasdisk-writeback", driver)?);
        threads.push(spawn("nasdisk-wb-verify", verifier)?);
        for _ in 0..self.opts.writeback_parallel.max(1) {
            threads.push(spawn("nasdisk-wb-send", sender)?);
        }
        Ok(())
    }

    /// Stops writeback's threads once they have finished what they run.
    /// Queued writes stay unsent; a verify begun and not yet taken stays
    /// for [`Engine::final_verify`].
    pub(super) fn stop_writeback(&self) {
        self.lock().log.stop = true;
        self.progress.notify_all();
        self.wb_work.notify_all();
        let threads = std::mem::take(&mut *self.wb_threads.lock().unwrap_or_else(|e| e.into_inner()));
        for h in threads {
            let _ = h.join();
        }
    }

    /// Does one piece of writeback work on the caller's thread: sends a
    /// batch, flushes the SSD so that logged data can be sent, or verifies.
    /// After an error writeback starts again from the verified point, after
    /// a pause that grows with repeated errors.
    pub fn writeback_step(&self) -> io::Result<Step> {
        let Some(cfg) = &self.wlog else { return Ok(Step::Idle) };
        let _paused = self.pause();
        self.step_inline(cfg, STEP)
    }

    /// Writes back and verifies everything logged so far, on the caller's
    /// thread. Errors are returned, not retried.
    pub fn drain(&self) -> io::Result<()> {
        let Some(cfg) = &self.wlog else { return Ok(()) };
        let target = self.lock().log.head;
        self.make_durable(target)?;
        let _paused = self.pause();
        // An error from before this call was the threads': they would have
        // started again from the verified point.
        if self.lock().wb.halt.is_some() {
            self.restart();
        }
        loop {
            if self.lock().log.verified >= target {
                return Ok(());
            }
            match self.step_inline(cfg, DRAIN)? {
                Step::Idle => {
                    let st = self.lock();
                    let why = st.wb.describe(&st.log, 2 * self.opts.writeback_batch.max(LOG_ALIGN));
                    return Err(io::Error::other(format!("writeback made no progress: {why}")));
                }
                Step::Waiting => {
                    let link = self.link.status();
                    return Err(fault_error(
                        Fault::NasWaiting,
                        format!("writeback is waiting for the NAS ({:?}: {})", link.state, link.reason),
                    ));
                }
                _ => {}
            }
        }
    }

    /// At close, with the threads stopped: finishes a verify they began,
    /// and verifies what was sent.
    pub(super) fn final_verify(&self) -> io::Result<()> {
        if self.wlog.is_none() {
            return Ok(());
        }
        let _paused = self.pause();
        if self.lock().wb.halt.is_some() {
            self.restart();
        }
        {
            let mut st = self.lock();
            if st.wb.sent <= st.log.verified {
                return Ok(());
            }
            self.begin_verify(&mut st, Instant::now(), true);
        }
        self.run_verify_inline()
    }

    /// Pauses the threads (they finish the writes and the verify they run)
    /// so that the caller can run writeback itself. A verify begun and not
    /// taken by a thread is run here.
    fn pause(&self) -> Paused<'_> {
        let exec = self.wb_exec.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = self.lock();
        st.wb.paused += 1;
        loop {
            if st.wb.running > 0 || st.wb.verify.as_ref().is_some_and(|v| v.taken) {
                st = self.progress.wait(st).expect("cache engine lock poisoned");
                continue;
            }
            if st.wb.verify.is_none() {
                break;
            }
            st.wb.verify.as_mut().expect("a verify").taken = true;
            drop(st);
            // Its error, if any, halts writeback; the caller sees it.
            let _ = self.run_verify_inline();
            st = self.lock();
        }
        Paused { engine: self, _exec: exec }
    }

    /// Runs writeback one step on the caller's thread (the threads are
    /// paused).
    fn step_inline(&self, cfg: &LogCfg, mode: Mode) -> io::Result<Step> {
        loop {
            if !self.lock().wb.jobs.is_empty() {
                self.run_queued_inline();
                let halted = self.lock().wb.halt.is_some();
                return match halted {
                    true => Err(self.restart().unwrap_or_else(|| io::Error::other("writeback started again"))),
                    false => Ok(Step::Sent),
                };
            }
            let action = {
                let mut st = self.lock();
                self.next_action(cfg, &mut st, mode, Instant::now())
            };
            match action {
                Action::Flush(c) => {
                    self.make_durable(c)?;
                    return Ok(Step::Flushed);
                }
                Action::Plan { start, seq, durable, gen } => self.plan(cfg, start, seq, durable, gen),
                Action::Verify => {
                    return match self.run_verify_inline() {
                        Ok(()) => Ok(Step::Verified),
                        Err(_) => Err(self.restart().unwrap_or_else(|| io::Error::other("writeback started again"))),
                    };
                }
                Action::Restart => {
                    if let Some(e) = self.restart() {
                        return Err(e);
                    }
                }
                Action::Probe => {
                    if self.link.probe_if_due() != LinkState::Up {
                        return Ok(Step::Waiting);
                    }
                }
                // The decision may have queued the ready batch.
                Action::Wait(_) if !self.lock().wb.jobs.is_empty() => {}
                Action::Wait(_) => return Ok(Step::Idle),
                Action::Waiting(_) => return Ok(Step::Waiting),
            }
        }
    }

    /// Runs every queued write on the caller's thread and up to
    /// `writeback_parallel - 1` helpers.
    fn run_queued_inline(&self) {
        let jobs: Vec<Job> = {
            let mut st = self.lock();
            st.wb.running += st.wb.jobs.len() as u32;
            st.wb.jobs.drain(..).collect()
        };
        let threads = (self.opts.writeback_parallel.max(1) as usize).min(jobs.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let slots: Vec<Mutex<Option<Job>>> = jobs.into_iter().map(|j| Mutex::new(Some(j))).collect();
        let work = || loop {
            let i = next.fetch_add(1, Relaxed);
            let Some(slot) = slots.get(i) else { break };
            let job = slot.lock().unwrap_or_else(|e| e.into_inner()).take().expect("a job");
            let t0 = Instant::now();
            let halted = self.lock().wb.halt.is_some();
            let r = match halted {
                true => Err(io::Error::other("skipped after an earlier failure")),
                false => self.run_job(&job),
            };
            let mut st = self.lock();
            self.job_done(&mut st, job, r, t0.elapsed());
        };
        if threads <= 1 {
            work();
        } else {
            std::thread::scope(|sc| {
                for _ in 1..threads {
                    sc.spawn(work);
                }
                work();
            });
        }
        self.progress.notify_all();
    }

    /// Runs the remaining parts of the verify this thread took, and ends it.
    fn run_verify_inline(&self) -> io::Result<()> {
        let mut v = self.lock().wb.verify.clone().expect("a verify");
        let mut r = Ok(());
        while r.is_ok() && v.done < VERIFY_PARTS {
            r = self.verify_part(&mut v);
        }
        let err = r.as_ref().err().map(again);
        let moved = {
            let mut st = self.lock();
            self.end_verify(&mut st, &v, r)
        };
        if moved {
            self.space.notify_all();
        }
        self.progress.notify_all();
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Decides what writeback does next, under the engine lock. Queuing the
    /// ready batch and starting a verify happen here; the rest is for the
    /// caller.
    fn next_action(&self, cfg: &LogCfg, st: &mut State, mode: Mode, now: Instant) -> Action {
        if st.wb.halt.is_some() {
            return if st.wb.quiet() { Action::Restart } else { Action::Wait(None) };
        }
        if !mode.eager {
            if let Some(t) = st.wb.retry_at {
                if now < t {
                    return Action::Waiting(t);
                }
                st.wb.retry_at = None;
            }
        }
        match self.link.state() {
            LinkState::Up => {}
            LinkState::Down => return Action::Probe,
            LinkState::Fenced => return Action::Waiting(now + Duration::from_secs(1)),
        }
        if self.link.up_epoch() != st.wb.link_epoch {
            // The NAS was unreachable since writeback started from the
            // verified point: it may have lost what it had not flushed.
            st.wb.halt = Some(Halt::Reconnected);
            return if st.wb.quiet() { Action::Restart } else { Action::Wait(None) };
        }
        let pressure = (st.log.head - st.log.tail) * 2 > cfg.ring.size;
        let max_flight = 2 * self.opts.writeback_batch.max(LOG_ALIGN);

        // Queue the ready batch if it may go.
        let mut blocked = None;
        if let Some(b) = &st.wb.ready {
            blocked = st.wb.blocker(b, max_flight);
            match blocked {
                None => {
                    st.wb.queue_ready();
                    let n = st.wb.pop_acked(now);
                    self.note_sent(st, n);
                    self.wb_work.notify_all();
                }
                Some(Blocker::Epoch) if st.wb.counted & 1 == 0 => {
                    st.wb.counted |= 1;
                    self.st.wb_epoch_waits.fetch_add(1, Relaxed);
                }
                Some(Blocker::Covered | Blocker::Acked) if st.wb.verify.is_some() && st.wb.counted & 2 == 0 => {
                    st.wb.counted |= 2;
                    self.st.wb_verify_waits.fetch_add(1, Relaxed);
                }
                _ => {}
            }
        }

        // Start a verify.
        let verified = st.log.verified;
        let wb = &st.wb;
        let all_sent = wb.ready.is_none() && wb.flight.is_empty() && wb.queued >= st.log.durable;
        let idle = all_sent && st.log.complete == st.log.durable;
        if wb.verify.is_none() && wb.sent > verified {
            let overlap = blocked == Some(Blocker::Acked);
            let verify_bytes = self.opts.verify_bytes.min(cfg.ring.size / 4).max(LOG_ALIGN);
            let due = overlap
                || pressure
                || wb.sent - wb.last_target >= verify_bytes
                || mode.eager && all_sent
                || mode.timers
                    && (now >= wb.last_verify + self.opts.verify_interval
                        || idle && wb.last_sent.map_or(true, |t| now >= t + self.opts.idle_verify));
            if due {
                if overlap {
                    self.st.wb_overlap_verifies.fetch_add(1, Relaxed);
                }
                self.begin_verify(st, now, mode.runs_verify);
                return Action::Verify;
            }
        }

        // Read the next batch.
        let wb = &st.wb;
        let room = if mode.ahead { wb.flight_bytes() < max_flight } else { wb.flight.is_empty() && wb.jobs.is_empty() };
        if wb.ready.is_none() && wb.queued < st.log.durable && room {
            return Action::Plan { start: wb.queued, seq: wb.queued_seq, durable: st.log.durable, gen: wb.gen };
        }

        // Make logged data durable so that it can be sent.
        let mut wake: Option<Instant> = None;
        if st.log.complete > st.log.durable && (mode.timers || mode.eager) {
            let next = st.wb.last_flush.map(|t| t + self.opts.writeback_flush_interval);
            if mode.eager || pressure || next.map_or(true, |t| now >= t) {
                st.wb.last_flush = Some(now);
                return Action::Flush(st.log.complete);
            }
            wake = next;
        }
        let wb = &st.wb;
        if mode.timers && wb.verify.is_none() && wb.sent > verified {
            let mut t = wb.last_verify + self.opts.verify_interval;
            if idle {
                t = t.min(wb.last_sent.map_or(now, |s| s + self.opts.idle_verify));
            }
            wake = Some(wake.map_or(t, |w| w.min(t)));
        }
        Action::Wait(wake)
    }

    /// Notes batches counted as sent.
    fn note_sent(&self, st: &mut State, batches: u64) {
        if batches > 0 {
            st.log.sent = st.wb.sent;
            self.st.wb_batches.fetch_add(batches, Relaxed);
        }
    }

    /// Reads and plans the batch at `start`, and makes it the ready batch
    /// unless writeback moved on meanwhile. A failure halts writeback.
    fn plan(&self, cfg: &LogCfg, start: u64, seq: u64, durable: u64, gen: u64) {
        let r = self.read_batch(cfg, start, seq, durable);
        let mut st = self.lock();
        match r {
            Ok(b) => {
                let wb = &mut st.wb;
                if wb.ready.is_none() && wb.gen == gen && wb.queued == start && wb.halt.is_none() {
                    wb.ready = Some(b);
                    wb.counted = 0;
                }
            }
            Err(e) => {
                st.wb.halt.get_or_insert(Halt::Failed(e));
            }
        }
    }

    /// Reads durable records from `start`: those of one epoch that start
    /// before the next multiple of the batch size. Batch ends depend only on
    /// the log's contents (and on how much of it is durable), so a batch
    /// sent again from the verified point is always a union of whole
    /// batches sent before. Records here are durable, so any damage is an
    /// error.
    fn read_batch(&self, cfg: &LogCfg, start: u64, seq0: u64, durable: u64) -> io::Result<Batch> {
        let grid = self.opts.writeback_batch.max(LOG_ALIGN);
        let starts_before = (start / grid + 1) * grid - start;
        let len = (durable - start).min(starts_before + RECORD_HEADER + cfg.max_data) as usize;
        let mut buf = self.wb_bufs.take(len);
        cfg.ring.read(&*self.ssd, start, &mut buf)?;
        let corrupt = |lsn: u64, why: &str| {
            io::Error::new(io::ErrorKind::InvalidData, format!("write log record at {lsn}: {why}"))
        };
        let (mut records, mut at, mut seq, mut epoch) = (Vec::new(), 0usize, seq0, None);
        while at + RECORD_HEADER as usize <= len && (at as u64) < starts_before {
            let lsn = start + at as u64;
            let h = Header::decode(&buf[at..]).map_err(|why| corrupt(lsn, why))?;
            if h.cache_uuid != cfg.cache_uuid || h.lsn != lsn || h.seq != seq {
                return Err(corrupt(lsn, "not the record expected there"));
            }
            if epoch.is_some_and(|e| e != h.epoch) {
                break;
            }
            let rl = h.record_len() as usize;
            if at + rl > len {
                return Err(corrupt(lsn, "record runs past the durable log"));
            }
            if crc32c::crc32c(&buf[at + RECORD_HEADER as usize..at + rl]) != h.data_crc {
                return Err(corrupt(lsn, "data checksum mismatch"));
            }
            epoch = Some(h.epoch);
            records.push((at, h));
            at += rl;
            seq += 1;
        }
        let Some(epoch) = epoch else { return Err(corrupt(start, "no record")) };
        let plan = self.plan_batch(&records, &buf);
        Ok(Batch { start, end: start + at as u64, next_seq: seq, epoch, data: Arc::new(buf), plan })
    }

    /// Merges a batch (later entries win) into NAS writes of whole sectors,
    /// coalesced up to [`MAX_UNIT`], and whole-sector trims. Parts of a TRIM
    /// that cover only part of a sector are written as zeros.
    fn plan_batch(&self, records: &[(usize, Header)], buf: &[u8]) -> Plan {
        let mut merged = DirtyMap::new();
        let mut order = 0u64;
        for (at, h) in records {
            let mut data_at = *at as u64 + RECORD_HEADER;
            for e in &h.entries {
                order += 1;
                match e.kind {
                    Kind::Write => {
                        merged.insert(e.off, e.off + e.len, order, Src::Log { pos: data_at });
                        data_at += e.len;
                    }
                    Kind::Trim => merged.insert(e.off, e.off + e.len, order, Src::Zero),
                }
            }
        }
        debug_assert!(merged.extents().all(|x| match x.src {
            Src::Log { pos } => pos + (x.end - x.start) <= buf.len() as u64,
            Src::Zero => true,
        }));
        let s = self.nas_sector;
        let mut pieces = Vec::new();
        let mut trims: Vec<(u64, u64)> = Vec::new();
        for x in merged.extents() {
            match x.src {
                Src::Log { pos } => pieces.push((x.start, x.end, Piece::Data(pos as usize))),
                Src::Zero => {
                    let (a0, a1) = (x.start.div_ceil(s) * s, x.end / s * s);
                    if a1 <= a0 {
                        pieces.push((x.start, x.end, Piece::Zero));
                        continue;
                    }
                    if x.start < a0 {
                        pieces.push((x.start, a0, Piece::Zero));
                    }
                    match trims.last_mut() {
                        Some(t) if t.1 == a0 => t.1 = a1,
                        _ => trims.push((a0, a1)),
                    }
                    if a1 < x.end {
                        pieces.push((a1, x.end, Piece::Zero));
                    }
                }
            }
        }
        let mut units: Vec<Unit> = Vec::new();
        for (ps, pe, p) in pieces {
            let (a0, a1) = (ps / s * s, pe.div_ceil(s) * s);
            match units.last_mut() {
                // Pieces sharing a sector must go in one write; neighbours
                // may, up to the size limit.
                Some(u) if a0 < u.end || (a0 == u.end && a1 - u.start <= MAX_UNIT) => {
                    u.end = u.end.max(a1);
                    u.pieces.push((ps, pe, p));
                }
                _ => units.push(Unit { start: a0, end: a1, pieces: vec![(ps, pe, p)], gaps: Vec::new() }),
            }
        }
        for u in &mut units {
            let mut cursor = u.start;
            let mut holes = Vec::new();
            for &(ps, pe, _) in &u.pieces {
                if ps > cursor {
                    holes.push((cursor, ps));
                }
                cursor = pe;
            }
            if cursor < u.end {
                holes.push((cursor, u.end));
            }
            for (h0, h1) in holes {
                let (r0, r1) = (h0 / s * s, h1.div_ceil(s) * s);
                match u.gaps.last_mut() {
                    Some(g) if g.1 >= r0 => g.1 = g.1.max(r1),
                    _ => u.gaps.push((r0, r1)),
                }
            }
        }
        Plan { units, trims }
    }

    /// How many NAS writes may be in flight: fewer while foreground reads
    /// wait for the NAS, unless the log is filling up.
    fn send_limit(&self, cfg: &LogCfg, st: &State) -> u32 {
        let n = self.opts.writeback_parallel.max(1);
        let used = st.log.head - st.log.tail;
        if self.nas_readers.load(Relaxed) > 0 && used * 4 < cfg.ring.size * 3 {
            n.min(2)
        } else {
            n
        }
    }

    fn run_job(&self, job: &Job) -> io::Result<()> {
        match &job.work {
            Work::Write(u) => self.send_unit(u, &job.data, job.batch, job.link_epoch),
            &Work::Trim(a0, a1) => self.send_trim(a0, a1, job.link_epoch),
        }
    }

    /// Records a NAS write's result, under the engine lock. A failure halts
    /// writeback; it starts again from the verified point once nothing
    /// runs.
    fn job_done(&self, st: &mut State, job: Job, r: io::Result<()>, took: Duration) {
        st.wb.running -= 1;
        self.st.wb_send_ns.fetch_add(took.as_nanos() as u64, Relaxed);
        if let Ok(b) = Arc::try_unwrap(job.data) {
            self.wb_bufs.put(b);
        }
        if let Err(e) = r {
            st.wb.halt.get_or_insert(Halt::Failed(e));
            return;
        }
        if let Some(f) = st.wb.flight.iter_mut().find(|f| f.end == job.batch) {
            f.left -= 1;
            let n = st.wb.pop_acked(Instant::now());
            self.note_sent(st, n);
        }
    }

    fn send_unit(&self, u: &Unit, buf: &[u8], batch: u64, epoch: u64) -> io::Result<()> {
        let mut t = self.bufs.get((u.end - u.start) as usize);
        let due = self.link.due(Class::Writeback).in_epoch(epoch);
        for &(g0, g1) in &u.gaps {
            self.link.read(self.nas_base + g0, &mut t[(g0 - u.start) as usize..(g1 - u.start) as usize], due)?;
            self.st.wb_rmw_reads.fetch_add(1, Relaxed);
        }
        for (ps, pe, p) in &u.pieces {
            let dst = &mut t[(ps - u.start) as usize..(pe - u.start) as usize];
            match p {
                Piece::Data(at) => dst.copy_from_slice(&buf[*at..*at + dst.len()]),
                Piece::Zero => dst.fill(0),
            }
        }
        if self.opts.cache_writes {
            self.copy_to_cache(u.start, u.end, &t, batch);
        }
        self.link.write(self.nas_base + u.start, &t, due)?;
        self.st.wb_writes.fetch_add(1, Relaxed);
        self.st.wb_bytes.fetch_add(u.end - u.start, Relaxed);
        Ok(())
    }

    /// Trims whole NAS sectors `[a0, a1)` of the virtual disk. A trim is
    /// never skipped: the range read as zeros from the log, and must on the
    /// NAS too, or the NAS image would not be a state the disk was in (a
    /// trim that replaced earlier writes of its batch would bring back data
    /// older than them, next to later epochs). So a NAS that refuses the
    /// trim gets zeros written there instead (ZFS keeps compressed zero
    /// blocks as holes, which frees the space as well), and an unreachable
    /// NAS fails the job like a failed write.
    fn send_trim(&self, a0: u64, a1: u64, epoch: u64) -> io::Result<()> {
        let e = match self.link.trim(self.nas_base + a0, a1 - a0, self.link.due(Class::Advisory).in_epoch(epoch)) {
            Ok(()) => {
                self.st.wb_trims.fetch_add(1, Relaxed);
                return Ok(());
            }
            Err(e) if crate::link::fault_of(&e).is_some() => return Err(e),
            Err(e) => e,
        };
        self.st.trim_errors.fetch_add(1, Relaxed);
        self.warn(|| format!("NAS trim of {} bytes at {a0} failed ({e}); writing zeros there instead", a1 - a0));
        let zeros = AlignedBuf::zeroed((a1 - a0).min(MAX_UNIT) as usize);
        let mut at = a0;
        while at < a1 {
            let n = (a1 - at).min(MAX_UNIT);
            let due = self.link.due(Class::Writeback).in_epoch(epoch);
            self.link.write(self.nas_base + at, &zeros[..n as usize], due)?;
            self.st.wb_writes.fetch_add(1, Relaxed);
            self.st.wb_bytes.fetch_add(n, Relaxed);
            at += n;
        }
        Ok(())
    }

    /// Copies the whole 4 KiB blocks of a NAS write into the read cache, as
    /// pending blocks of the batch ending at `batch`. Blocks are claimed
    /// like a fill claims them, so that reads wait for them and no fill
    /// writes them meanwhile, and they are kept only if no write to their
    /// line started or ended while they were copied.
    fn copy_to_cache(&self, start: u64, end: u64, data: &[u8], batch: u64) {
        let block = 1u64 << BLOCK_SHIFT;
        let (b0, b1) = (start.div_ceil(block) * block, end / block * block);
        if b1 <= b0 {
            return;
        }
        struct Claim {
            line: u64,
            slot: u32,
            blocks: u64,
            gen: u64,
            written: u64,
        }
        let mut claims = Vec::new();
        {
            let mut st = self.lock();
            let idx = &mut st.index;
            for line in b0 >> LINE_SHIFT..=(b1 - 1) >> LINE_SHIFT {
                if idx.busy(line).is_some_and(|b| b.writes > 0) {
                    continue;
                }
                let Some(slot) = idx.lookup(line).or_else(|| idx.allocate(line)) else { continue };
                idx.pin(slot);
                let want = block_mask(line, b0, b1) & !idx.slot(slot).valid;
                let b = idx.busy_mut(line);
                let blocks = want & !b.filling;
                if blocks == 0 {
                    idx.busy_done(line);
                    idx.unpin(slot);
                    continue;
                }
                b.fills += 1;
                b.filling |= blocks;
                claims.push(Claim { line, slot, blocks, gen: b.gen, written: 0 });
            }
        }
        for c in &mut claims {
            let base = c.line << LINE_SHIFT;
            for (r0, r1) in runs(c.blocks) {
                let (vs, ve) = (base + (r0 << BLOCK_SHIFT), base + (r1 << BLOCK_SHIFT));
                let at = self.slot_offset(c.slot, r0);
                match self.ssd.write_at(at, &data[(vs - start) as usize..(ve - start) as usize]) {
                    Ok(()) => c.written |= bits(r0, r1),
                    Err(e) => {
                        self.st.ssd_write_errors.fetch_add(1, Relaxed);
                        self.warn(|| format!("cache write of {} bytes at {at} failed: {e}", ve - vs));
                    }
                }
            }
        }
        let (mut copied, mut dropped) = (0u64, 0u64);
        {
            let mut st = self.lock();
            let st = &mut *st;
            for c in &claims {
                let b = st.index.busy_mut(c.line);
                b.filling &= !c.blocks;
                b.fills -= 1;
                let current = b.writes == 0 && b.gen == c.gen;
                st.index.busy_done(c.line);
                if current && c.written != 0 {
                    copied += c.written.count_ones() as u64;
                    let epoch = st.index.slot(c.slot).epoch;
                    let copy = CacheCopy { slot: c.slot, epoch, line: c.line, tag: batch };
                    match st.index.add_pending(c.slot, c.written, batch) {
                        AddPending::New => st.wb.copies.push(copy),
                        AddPending::Added => {}
                        AddPending::Replaced(old) => {
                            dropped += old.count_ones() as u64;
                            st.wb.copies.push(copy);
                        }
                        AddPending::Refused => dropped += c.written.count_ones() as u64,
                    }
                } else {
                    dropped += c.written.count_ones() as u64;
                }
                st.index.unpin(c.slot);
            }
        }
        self.st.wb_cache_bytes.fetch_add(copied << BLOCK_SHIFT, Relaxed);
        self.st.wb_cache_dropped.fetch_add(dropped << BLOCK_SHIFT, Relaxed);
        self.filled.notify_all();
    }

    /// Settles the read-cache copies of the batches before `upto` (all of
    /// them with `None`, after which none is valid). The first verify that
    /// covers a batch settles its copies: blocks no write is in flight on
    /// and with no newer data in the log become valid, the rest are dropped.
    ///
    /// That is safe because a write to a block after it was copied drops
    /// the copy, and one logged before but newer than the batch is still in
    /// the log at that verify: the overlap rule kept its batch from being
    /// sent before a verify covered this one.
    fn settle_copies(&self, st: &mut State, upto: Option<u64>) {
        let State { index, dirty, wb, .. } = st;
        let mut dropped = 0u64;
        let mut keep = Vec::new();
        for c in wb.copies.drain(..) {
            if upto.is_some_and(|u| c.tag > u) {
                keep.push(c);
                continue;
            }
            let pending = index.pending_of(c.slot, c.epoch, c.line, c.tag);
            if pending == 0 {
                continue;
            }
            let valid = match upto {
                Some(_) if index.busy(c.line).map_or(true, |b| b.writes == 0) => {
                    let base = c.line << LINE_SHIFT;
                    let (_, any) = dirty_masks(c.line, &dirty.overlapping(base, base + LINE));
                    pending & !any
                }
                _ => 0,
            };
            dropped += (pending & !valid).count_ones() as u64;
            index.settle_pending(c.slot, valid);
        }
        wb.copies = keep;
        self.st.wb_cache_dropped.fetch_add(dropped << BLOCK_SHIFT, Relaxed);
    }

    /// Begins a verify of everything sent so far. `taken`: the caller runs
    /// it (else the verify thread does).
    fn begin_verify(&self, st: &mut State, now: Instant, taken: bool) {
        let wb = &mut st.wb;
        debug_assert!(wb.verify.is_none() && wb.sent > st.log.verified);
        wb.covered = std::mem::take(&mut wb.acked);
        wb.verify = Some(Verify {
            target: wb.sent,
            target_seq: wb.sent_seq,
            log_epoch: st.log.epoch,
            link_epoch: wb.link_epoch,
            conn: wb.conn.clone(),
            began: now,
            taken,
            done: 0,
            header_seq: 0,
        });
        wb.last_verify = now;
        wb.last_target = wb.sent;
    }

    /// Runs part `v.done` of a verify, which makes everything before its
    /// target durable on the NAS and records the new verified point on the
    /// SSD:
    ///
    /// 0. The volume header is read back (it must still be the one this
    ///    process wrote) and written again with the target as its marker,
    ///    so that the flush makes both durable.
    /// 1. The NAS is flushed.
    /// 2. The NAS connection must be the one writeback started from: if the
    ///    NAS restarted meanwhile, it may have lost writes it had
    ///    acknowledged without any error showing, and writeback sends again
    ///    from the verified point. Then the superblock gets the new verified
    ///    point.
    ///
    /// [`Engine::end_verify`] then forgets the dirty ranges the NAS now holds
    /// and frees their log space.
    fn verify_part(&self, v: &mut Verify) -> io::Result<()> {
        let due = self.link.due_flush(Class::Writeback).in_epoch(v.link_epoch);
        match v.done {
            0 => {
                self.link.check_header(due)?;
                let target = v.target;
                v.header_seq = self.link.write_header(|h| h.marker = target, due)?.sequence;
            }
            1 => {
                let t0 = Instant::now();
                self.link.flush(due)?;
                self.st.wb_flush_ns.fetch_add(nanos(t0), Relaxed);
            }
            _ => {
                let conn = self.link.connection();
                let link_epoch = self.link.up_epoch();
                if conn != v.conn || link_epoch != v.link_epoch {
                    self.st.wb_reconnects.fetch_add(1, Relaxed);
                    let msg = if conn != v.conn {
                        format!(
                            "the NAS connection changed since writeback last verified ({} -> {})",
                            v.conn.as_deref().unwrap_or("unknown"),
                            conn.as_deref().unwrap_or("unknown")
                        )
                    } else {
                        "the NAS was unreachable since writeback last verified".to_string()
                    };
                    return Err(io::Error::other(format!("{msg}: it may have lost writes, so they are sent again")));
                }
                self.link.header_durable(v.header_seq);
                let mut sb = self.sb.lock().expect("superblock lock poisoned");
                let mut next = sb.clone();
                next.sequence += 1;
                next.log_tail = v.target;
                next.log_tail_seq = v.target_seq;
                next.log_epoch = v.log_epoch;
                // A record at the new tail is this boot's unless it was
                // found at open; whatever sits there from an earlier boot
                // (when the log is empty) is stale.
                let cfg = self.wlog.as_ref().expect("verify without a write log");
                if v.target >= cfg.recovered_head {
                    next.log_tail_boot = cfg.boot;
                }
                format::write_superblock(&*self.ssd, &next)?;
                self.ssd.flush()?;
                *sb = next;
            }
        }
        v.done += 1;
        Ok(())
    }

    /// Ends a verify, under the engine lock. Returns true if log space was
    /// freed. A failure halts writeback.
    fn end_verify(&self, st: &mut State, v: &Verify, r: io::Result<()>) -> bool {
        st.wb.verify = None;
        self.st.wb_verify_ns.fetch_add(nanos(v.began), Relaxed);
        if let Err(e) = r {
            st.wb.halt.get_or_insert(Halt::Failed(e));
            return false;
        }
        debug_assert!(v.target > st.log.verified);
        st.log.verified = v.target;
        st.log.verified_seq = v.target_seq;
        st.dirty.remove_before(v.target);
        self.settle_copies(st, Some(v.target));
        st.wb.covered.clear();
        st.wb.failures = 0;
        self.st.wb_verifies.fetch_add(1, Relaxed);
        st.log.update_tail()
    }

    /// Goes back to the verified point once nothing runs: the NAS may have
    /// lost what was sent after it. Notes the connection and link epoch to
    /// compare at the next verify. Returns the error that stopped
    /// writeback, if one did; it is counted, and the next attempt waits a
    /// little longer after each.
    fn restart(&self) -> Option<io::Error> {
        let (conn, link_epoch) = (self.link.connection(), self.link.up_epoch());
        let mut st = self.lock();
        let st = &mut *st;
        debug_assert!(st.wb.quiet());
        self.settle_copies(st, None);
        let log = &mut st.log;
        let wb = &mut st.wb;
        log.resend_until = log.resend_until.max(wb.queued);
        wb.sent = log.verified;
        wb.sent_seq = log.verified_seq;
        wb.queued = wb.sent;
        wb.queued_seq = wb.sent_seq;
        log.sent = wb.sent;
        wb.flight.clear();
        wb.jobs.clear();
        wb.acked.clear();
        wb.covered.clear();
        wb.ready = None;
        wb.gen += 1;
        wb.last_target = wb.sent;
        wb.conn = conn;
        wb.link_epoch = link_epoch;
        match wb.halt.take() {
            Some(Halt::Failed(e)) => {
                self.st.wb_errors.fetch_add(1, Relaxed);
                wb.failures = (wb.failures + 1).min(16);
                let delay = Duration::from_millis(100u64 << wb.failures.min(9)).min(Duration::from_secs(30));
                wb.retry_at = Some(Instant::now() + delay);
                self.warn(|| {
                    format!("writeback failed; retrying from the last verified point in {} ms: {e}", delay.as_millis())
                });
                Some(e)
            }
            Some(Halt::Reconnected) | None => None,
        }
    }

    /// Lets the crash simulator drive writeback one piece at a time. A
    /// failure is returned when it happens; writeback starts again from the
    /// verified point at a later [`SimAction::Drive`].
    #[cfg(test)]
    pub(crate) fn sim_writeback(&self, action: SimAction) -> io::Result<bool> {
        let Some(cfg) = &self.wlog else { return Ok(false) };
        const SIM: Mode = Mode { eager: false, timers: false, ahead: true, runs_verify: false };
        match action {
            SimAction::Flush => {
                let complete = self.lock().log.complete;
                self.make_durable(complete).map(|()| true)
            }
            SimAction::Drive => {
                let action = {
                    let mut st = self.lock();
                    self.next_action(cfg, &mut st, SIM, Instant::now())
                };
                match action {
                    Action::Plan { start, seq, durable, gen } => {
                        self.plan(cfg, start, seq, durable, gen);
                        match &self.lock().wb.halt {
                            Some(Halt::Failed(e)) => Err(again(e)),
                            _ => Ok(true),
                        }
                    }
                    Action::Flush(c) => self.make_durable(c).map(|()| true),
                    Action::Verify => Ok(true),
                    // The failure was reported when it happened.
                    Action::Restart => {
                        self.restart();
                        Ok(true)
                    }
                    Action::Probe => Ok(self.link.probe_if_due() == LinkState::Up),
                    Action::Wait(_) | Action::Waiting(_) => Ok(false),
                }
            }
            SimAction::Send(n) => {
                let job = {
                    let mut st = self.lock();
                    if st.wb.halt.is_some() || st.wb.jobs.is_empty() {
                        return Ok(false);
                    }
                    let i = (n % st.wb.jobs.len() as u64) as usize;
                    st.wb.running += 1;
                    st.wb.jobs.remove(i).expect("a job")
                };
                let r = self.run_job(&job);
                let err = r.as_ref().err().map(again);
                self.job_done(&mut self.lock(), job, r, Duration::ZERO);
                match err {
                    Some(e) => Err(e),
                    None => Ok(true),
                }
            }
            SimAction::Verify => {
                let mut st = self.lock();
                let Some(mut v) = st.wb.verify.clone() else {
                    if st.wb.halt.is_none() && st.wb.sent > st.log.verified {
                        self.begin_verify(&mut st, Instant::now(), false);
                        return Ok(true);
                    }
                    return Ok(false);
                };
                drop(st);
                let r = self.verify_part(&mut v);
                let mut st = self.lock();
                if r.is_ok() && v.done < VERIFY_PARTS {
                    st.wb.verify = Some(v);
                    return Ok(true);
                }
                let err = r.as_ref().err().map(again);
                let moved = self.end_verify(&mut st, &v, r);
                drop(st);
                if moved {
                    self.space.notify_all();
                }
                match err {
                    Some(e) => Err(e),
                    None => Ok(true),
                }
            }
        }
    }
}

/// The driver thread: reads and plans batches, queues their writes, makes
/// logged data durable and begins verifies. It holds the engine only while
/// working, so that dropping the engine ends it.
fn driver(weak: Weak<Engine>) {
    loop {
        let Some(e) = weak.upgrade() else { return };
        if !e.drive() {
            return;
        }
    }
}

impl Engine {
    /// Works until there is nothing to do, then waits a little for
    /// something to happen. False once writeback stops.
    fn drive(&self) -> bool {
        let cfg = self.wlog.as_ref().expect("writeback without a write log");
        loop {
            let exec = self.wb_exec.lock().unwrap_or_else(|e| e.into_inner());
            let mut st = self.lock();
            if st.log.stop {
                return false;
            }
            let now = Instant::now();
            let action =
                if st.wb.paused > 0 { Action::Wait(None) } else { self.next_action(cfg, &mut st, THREADS, now) };
            match action {
                Action::Wait(t) => {
                    drop(exec);
                    let d = t.map_or(Duration::from_millis(50), |t| t.saturating_duration_since(now));
                    let d = d.clamp(Duration::from_micros(200), Duration::from_millis(50));
                    let _ = self.progress.wait_timeout(st, d);
                    return true;
                }
                Action::Waiting(t) => {
                    drop(exec);
                    let d = t.saturating_duration_since(now).clamp(Duration::from_millis(1), Duration::from_millis(50));
                    let _ = self.progress.wait_timeout(st, d);
                    return true;
                }
                Action::Probe => {
                    drop(st);
                    let up = self.link.probe_if_due() == LinkState::Up;
                    drop(exec);
                    if !up {
                        let st = self.lock();
                        let _ = self.progress.wait_timeout(st, Duration::from_millis(50));
                        return true;
                    }
                }
                Action::Verify => {
                    drop(st);
                    self.wb_work.notify_all();
                }
                Action::Flush(c) => {
                    drop(st);
                    // A failure stops the log; what is durable is still sent.
                    let _ = self.make_durable(c);
                }
                Action::Plan { start, seq, durable, gen } => {
                    drop(st);
                    self.plan(cfg, start, seq, durable, gen);
                }
                Action::Restart => {
                    drop(st);
                    self.restart();
                }
            }
        }
    }
}

/// A sender thread: runs queued NAS writes.
fn sender(weak: Weak<Engine>) {
    loop {
        let Some(e) = weak.upgrade() else { return };
        let cfg = e.wlog.as_ref().expect("writeback without a write log");
        let job = {
            let mut st = e.lock();
            if st.log.stop {
                return;
            }
            let limit = e.send_limit(cfg, &st);
            let wb = &mut st.wb;
            if wb.paused == 0 && wb.halt.is_none() && !wb.jobs.is_empty() && wb.running < limit {
                wb.running += 1;
                wb.jobs.pop_front().expect("a job")
            } else {
                // Held back for reads: look again soon.
                let wait = if !wb.jobs.is_empty() && wb.running >= limit { 2 } else { 100 };
                let _ = e.wb_work.wait_timeout(st, Duration::from_millis(wait));
                continue;
            }
        };
        let t0 = Instant::now();
        let r = e.run_job(&job);
        e.job_done(&mut e.lock(), job, r, t0.elapsed());
        e.progress.notify_all();
        e.wb_work.notify_one();
    }
}

/// The verify thread: runs the verifies the driver begins.
fn verifier(weak: Weak<Engine>) {
    loop {
        let Some(e) = weak.upgrade() else { return };
        {
            let mut st = e.lock();
            if st.log.stop {
                return;
            }
            match st.wb.verify.as_mut() {
                Some(v) if !v.taken => v.taken = true,
                _ => {
                    let _ = e.wb_work.wait_timeout(st, Duration::from_millis(100));
                    continue;
                }
            }
        }
        // Its error, if any, halts writeback.
        let _ = e.run_verify_inline();
    }
}
