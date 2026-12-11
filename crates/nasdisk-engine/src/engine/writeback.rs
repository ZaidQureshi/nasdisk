//! Writeback: copies the write log to the NAS epoch by epoch, and verifies
//! (flushes the NAS and moves the log tail) to free log space.
//!
//! Only durable records are sent, a batch never spans two epochs, and a
//! batch finishes before the next one starts, so the NAS sees epochs in
//! order. Batches end on a fixed grid of log positions, and no NAS sector
//! is sent twice between two verifies (the overlap rule), so that sending
//! again from the verified point after a crash never puts an older value
//! over a newer one. See `docs/write-back.md`.

use super::*;
use crate::dirty::RangeSet;
use std::sync::atomic::AtomicUsize;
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
    /// Waiting to retry after an error.
    Waiting,
}

/// One piece of writeback work, for the crash simulator.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum SimAction {
    /// Send the next batch of durable records.
    Send,
    /// Make every completed record durable.
    Flush,
    /// Flush the NAS and free log space.
    Verify,
}

/// Writeback's own state; only the writeback task (or a test driving it)
/// uses it.
pub(super) struct Writeback {
    /// Every record before it was sent to the NAS; and the sequence number
    /// of the record there.
    sent: u64,
    sent_seq: u64,
    /// NAS ranges written since the last verify.
    since_verify: RangeSet,
    last_verify: Instant,
    last_sent: Option<Instant>,
    last_flush: Option<Instant>,
    failures: u32,
    retry_at: Option<Instant>,
    /// When an idle step expects work to become due.
    wake_at: Option<Instant>,
    buf: AlignedBuf,
    /// The NAS connection and the link's up epoch when writeback last
    /// verified or started again from the verified point. If either
    /// changes, the NAS may have lost what was sent since.
    conn: Option<String>,
    link_epoch: u64,
}

impl Writeback {
    pub(super) fn new(sent: u64, sent_seq: u64, conn: Option<String>, link_epoch: u64) -> Self {
        Writeback {
            conn,
            link_epoch,
            sent,
            sent_seq,
            since_verify: RangeSet::default(),
            last_verify: Instant::now(),
            last_sent: None,
            last_flush: None,
            failures: 0,
            retry_at: None,
            wake_at: None,
            buf: AlignedBuf::default(),
        }
    }
}

/// Records read from the log for one batch; their bytes are in
/// `Writeback::buf`.
struct Batch {
    end: u64,
    next_seq: u64,
    /// (offset in the buffer, header)
    records: Vec<(usize, Header)>,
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
}

/// Largest NAS write a batch is coalesced into.
const MAX_UNIT: u64 = 1 << 20;

impl Engine {
    /// Starts the writeback thread. Does nothing for a write-through cache
    /// or if it already runs. The thread stops at [`Engine::close`], or
    /// when the engine is dropped.
    pub fn start_writeback(self: &Arc<Self>) -> io::Result<()> {
        if self.wlog.is_none() {
            return Ok(());
        }
        let mut slot = self.wb_thread.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            let weak = Arc::downgrade(self);
            *slot = Some(std::thread::Builder::new().name("nasdisk-writeback".into()).spawn(move || run(weak))?);
        }
        Ok(())
    }

    pub(super) fn stop_writeback(&self) {
        self.lock().log.stop = true;
        self.progress.notify_all();
        let h = self.wb_thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = h {
            let _ = h.join();
        }
    }

    fn wait_for_work(&self, max: Duration) {
        let st = self.lock();
        if !st.log.stop {
            let _ = self.progress.wait_timeout(st, max);
        }
    }

    /// Does one piece of writeback work: sends a batch, flushes the SSD so
    /// that logged data can be sent, or verifies. After an error writeback
    /// starts again from the verified point, after a pause that grows with
    /// repeated errors.
    pub fn writeback_step(&self) -> io::Result<Step> {
        let Some(cfg) = &self.wlog else { return Ok(Step::Idle) };
        let mut wb = self.wb.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = wb.retry_at {
            if Instant::now() < t {
                wb.wake_at = Some(t);
                return Ok(Step::Waiting);
            }
            wb.retry_at = None;
        }
        match self.step_inner(cfg, &mut wb, false) {
            Ok(s) => {
                if s != Step::Idle {
                    wb.failures = 0;
                }
                Ok(s)
            }
            Err(e) => {
                self.st.wb_errors.fetch_add(1, Relaxed);
                wb.failures = (wb.failures + 1).min(16);
                let delay = Duration::from_millis(100u64 << wb.failures.min(9)).min(Duration::from_secs(30));
                wb.retry_at = Some(Instant::now() + delay);
                self.restart_writeback(&mut wb);
                self.warn(|| {
                    format!("writeback failed; retrying from the last verified point in {} ms: {e}", delay.as_millis())
                });
                Err(e)
            }
        }
    }

    /// Writes back and verifies everything logged so far. Errors are
    /// returned, not retried.
    pub fn drain(&self) -> io::Result<()> {
        let Some(cfg) = &self.wlog else { return Ok(()) };
        let target = self.lock().log.head;
        self.make_durable(target)?;
        let mut wb = self.wb.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.lock().log.verified >= target {
                return Ok(());
            }
            match self.step_inner(cfg, &mut wb, true) {
                Ok(Step::Idle) => return Err(io::Error::other("writeback made no progress")),
                Ok(Step::Waiting) => {
                    let link = self.link.status();
                    return Err(fault_error(
                        Fault::NasWaiting,
                        format!("writeback is waiting for the NAS ({:?}: {})", link.state, link.reason),
                    ));
                }
                Ok(_) => {}
                Err(e) => {
                    self.restart_writeback(&mut wb);
                    return Err(e);
                }
            }
        }
    }

    /// One step. `eager` ignores the timers that batch up SSD flushes and
    /// NAS flushes.
    fn step_inner(&self, cfg: &LogCfg, wb: &mut Writeback, eager: bool) -> io::Result<Step> {
        wb.wake_at = None;
        // Wait while the NAS is unreachable; when it comes back, start
        // again from the verified point, since it may have lost what was
        // sent after it.
        let state = match self.link.state() {
            LinkState::Down => self.link.probe_if_due(),
            s => s,
        };
        if state != LinkState::Up {
            let pause = if state == LinkState::Fenced { 1000 } else { 100 };
            wb.wake_at = Some(Instant::now() + Duration::from_millis(pause));
            return Ok(Step::Waiting);
        }
        if self.link.up_epoch() != wb.link_epoch {
            self.restart_writeback(wb);
        }
        let (durable, complete, verified, used) = {
            let st = self.lock();
            (st.log.durable, st.log.complete, st.log.verified, st.log.head - st.log.tail)
        };
        let pressure = used * 2 > cfg.ring.size;
        if wb.sent < durable {
            self.send_batch(cfg, wb)?;
            if pressure || wb.last_verify.elapsed() >= self.opts.verify_interval {
                self.verify(wb)?;
            }
            return Ok(Step::Sent);
        }
        if complete > durable {
            let next = wb.last_flush.map(|t| t + self.opts.writeback_flush_interval);
            if eager || pressure || next.map_or(true, |t| Instant::now() >= t) {
                wb.last_flush = Some(Instant::now());
                self.make_durable(complete)?;
                return Ok(Step::Flushed);
            }
            wb.wake_at = next;
            return Ok(Step::Idle);
        }
        if wb.sent > verified {
            let due = wb
                .last_sent
                .map_or(Instant::now(), |t| t + self.opts.idle_verify)
                .min(wb.last_verify + self.opts.verify_interval);
            if eager || pressure || Instant::now() >= due {
                self.verify(wb)?;
                return Ok(Step::Verified);
            }
            wb.wake_at = Some(due);
        }
        Ok(Step::Idle)
    }

    /// Sends the next batch of durable records to the NAS. False if every
    /// durable record was sent already.
    fn send_batch(&self, cfg: &LogCfg, wb: &mut Writeback) -> io::Result<bool> {
        let durable = self.lock().log.durable;
        if wb.sent >= durable {
            return Ok(false);
        }
        let batch = self.read_batch(cfg, wb, durable)?;
        let plan = self.plan_batch(&batch, &wb.buf);
        if plan.overlaps(&wb.since_verify) {
            // These sectors were written since the last verify: make that
            // durable before they change again.
            self.st.wb_overlap_verifies.fetch_add(1, Relaxed);
            self.verify(wb)?;
        }
        self.send(&plan, &wb.buf, wb.link_epoch)?;
        for (s, e) in plan.ranges() {
            wb.since_verify.insert(s, e);
        }
        wb.sent = batch.end;
        wb.sent_seq = batch.next_seq;
        wb.last_sent = Some(Instant::now());
        self.lock().log.sent = batch.end;
        self.st.wb_batches.fetch_add(1, Relaxed);
        Ok(true)
    }

    /// Reads durable records from `wb.sent` into `wb.buf`: those of one
    /// epoch that start before the next multiple of the batch size. Batch
    /// ends depend only on the log's contents (and on how much of it is
    /// durable), so a batch sent again from the verified point is always a
    /// union of whole batches sent before. Records here are durable, so any
    /// damage is an error.
    fn read_batch(&self, cfg: &LogCfg, wb: &mut Writeback, durable: u64) -> io::Result<Batch> {
        let grid = self.opts.writeback_batch.max(LOG_ALIGN);
        let starts_before = (wb.sent / grid + 1) * grid - wb.sent;
        let len = (durable - wb.sent).min(starts_before + RECORD_HEADER + cfg.max_data) as usize;
        wb.buf.set_len(len);
        cfg.ring.read(&*self.ssd, wb.sent, &mut wb.buf)?;
        let corrupt = |lsn: u64, why: &str| {
            io::Error::new(io::ErrorKind::InvalidData, format!("write log record at {lsn}: {why}"))
        };
        let (mut records, mut at, mut seq, mut epoch) = (Vec::new(), 0usize, wb.sent_seq, None);
        while at + RECORD_HEADER as usize <= len && (at as u64) < starts_before {
            let lsn = wb.sent + at as u64;
            let h = Header::decode(&wb.buf[at..]).map_err(|why| corrupt(lsn, why))?;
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
            if crc32c::crc32c(&wb.buf[at + RECORD_HEADER as usize..at + rl]) != h.data_crc {
                return Err(corrupt(lsn, "data checksum mismatch"));
            }
            epoch = Some(h.epoch);
            records.push((at, h));
            at += rl;
            seq += 1;
        }
        if epoch.is_none() {
            return Err(corrupt(wb.sent, "no record"));
        }
        Ok(Batch { end: wb.sent + at as u64, next_seq: seq, records })
    }

    /// Merges a batch (later entries win) into NAS writes of whole sectors,
    /// coalesced up to [`MAX_UNIT`], and whole-sector trims. Parts of a TRIM
    /// that cover only part of a sector are written as zeros.
    fn plan_batch(&self, batch: &Batch, buf: &[u8]) -> Plan {
        let mut merged = DirtyMap::new();
        let mut order = 0u64;
        for (at, h) in &batch.records {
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

    /// Sends a batch's writes and trims, several at once; they never
    /// overlap. They fail if the NAS link went down since `epoch`.
    fn send(&self, plan: &Plan, buf: &[u8], epoch: u64) -> io::Result<()> {
        enum Job<'a> {
            Write(&'a Unit),
            Trim(u64, u64),
        }
        let jobs: Vec<Job> =
            plan.units.iter().map(Job::Write).chain(plan.trims.iter().map(|&(a, b)| Job::Trim(a, b))).collect();
        let run = |job: &Job| match *job {
            Job::Write(u) => self.send_unit(u, buf, epoch),
            Job::Trim(a0, a1) => {
                self.send_trim(a0, a1, epoch);
                Ok(())
            }
        };
        let threads = (self.opts.writeback_parallel.max(1) as usize).min(jobs.len());
        if threads <= 1 {
            return jobs.iter().try_for_each(run);
        }
        let next = AtomicUsize::new(0);
        let failed: Mutex<Option<io::Error>> = Mutex::new(None);
        std::thread::scope(|sc| {
            for _ in 0..threads {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, Relaxed);
                    if i >= jobs.len() || failed.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                        break;
                    }
                    if let Err(e) = run(&jobs[i]) {
                        failed.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e);
                        break;
                    }
                });
            }
        });
        match failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn send_unit(&self, u: &Unit, buf: &[u8], epoch: u64) -> io::Result<()> {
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
        self.link.write(self.nas_base + u.start, &t, due)?;
        self.st.wb_writes.fetch_add(1, Relaxed);
        self.st.wb_bytes.fetch_add(u.end - u.start, Relaxed);
        Ok(())
    }

    /// TRIMs are advisory: a failure is only counted and reported (not
    /// when the NAS is unreachable; the verify that follows fails then, and
    /// writeback sends the TRIM again).
    fn send_trim(&self, a0: u64, a1: u64, epoch: u64) {
        match self.link.trim(self.nas_base + a0, a1 - a0, self.link.due(Class::Advisory).in_epoch(epoch)) {
            Ok(()) => {
                self.st.wb_trims.fetch_add(1, Relaxed);
            }
            Err(e) => {
                self.st.trim_errors.fetch_add(1, Relaxed);
                if crate::link::fault_of(&e).is_none() {
                    self.warn(|| format!("NAS trim of {} bytes at {} failed: {e}", a1 - a0, a0));
                }
            }
        }
    }

    /// Makes everything sent durable on the NAS, records the new verified
    /// point on the SSD, and only then forgets the dirty ranges the NAS now
    /// holds and frees their log space.
    ///
    /// First the volume header is read back (it must still be the one
    /// this process wrote) and written again with the new verified point as
    /// its marker, so that the flush makes both durable. After the flush
    /// the NAS connection must be the one writeback started from: if the
    /// NAS restarted meanwhile, it may have lost writes it had acknowledged
    /// without any error showing, and writeback sends again from the
    /// verified point.
    pub(super) fn verify(&self, wb: &mut Writeback) -> io::Result<()> {
        let (verified, epoch) = {
            let st = self.lock();
            (st.log.verified, st.log.epoch)
        };
        if wb.sent > verified {
            let due = self.link.due_flush(Class::Writeback).in_epoch(wb.link_epoch);
            self.link.check_header(due)?;
            let sent = wb.sent;
            let header = self.link.write_header(|h| h.marker = sent, due)?;
            self.link.flush(due)?;
            let conn = self.link.connection();
            let link_epoch = self.link.up_epoch();
            if conn != wb.conn || link_epoch != wb.link_epoch {
                self.st.wb_reconnects.fetch_add(1, Relaxed);
                let msg = if conn != wb.conn {
                    format!(
                        "the NAS connection changed since writeback last verified ({} -> {})",
                        wb.conn.as_deref().unwrap_or("unknown"),
                        conn.as_deref().unwrap_or("unknown")
                    )
                } else {
                    "the NAS was unreachable since writeback last verified".to_string()
                };
                return Err(io::Error::other(format!("{msg}: it may have lost writes, so they are sent again")));
            }
            self.link.header_durable(header.sequence);
            {
                let mut sb = self.sb.lock().expect("superblock lock poisoned");
                let mut next = sb.clone();
                next.sequence += 1;
                next.log_tail = wb.sent;
                next.log_tail_seq = wb.sent_seq;
                next.log_epoch = epoch;
                // A record at the new tail is this boot's unless it was
                // found at open; whatever sits there from an earlier boot
                // (when the log is empty) is stale.
                let cfg = self.wlog.as_ref().expect("verify without a write log");
                if wb.sent >= cfg.recovered_head {
                    next.log_tail_boot = cfg.boot;
                }
                format::write_superblock(&*self.ssd, &next)?;
                self.ssd.flush()?;
                *sb = next;
            }
            let moved = {
                let mut st = self.lock();
                st.log.verified = wb.sent;
                st.log.verified_seq = wb.sent_seq;
                st.dirty.remove_before(wb.sent);
                st.log.update_tail()
            };
            if moved {
                self.space.notify_all();
            }
            self.st.wb_verifies.fetch_add(1, Relaxed);
        } else if self.link.state() == LinkState::Up {
            // Nothing sent is unverified, so nothing can be lost: compare
            // with the connection as it is now from here on.
            wb.link_epoch = self.link.up_epoch();
            wb.conn = self.link.connection();
        }
        wb.since_verify.clear();
        wb.last_verify = Instant::now();
        Ok(())
    }

    /// Lets the crash simulator drive writeback one piece at a time. An
    /// error sends writeback back to the verified point, as in
    /// [`Engine::writeback_step`].
    #[cfg(test)]
    pub(crate) fn sim_writeback(&self, action: SimAction) -> io::Result<bool> {
        let Some(cfg) = &self.wlog else { return Ok(false) };
        let mut wb = self.wb.lock().unwrap_or_else(|e| e.into_inner());
        if self.link.up_epoch() != wb.link_epoch && self.link.state() == LinkState::Up {
            self.restart_writeback(&mut wb);
        }
        let r = match action {
            SimAction::Send => self.send_batch(cfg, &mut wb),
            SimAction::Flush => {
                let complete = self.lock().log.complete;
                self.make_durable(complete).map(|()| true)
            }
            SimAction::Verify => self.verify(&mut wb).map(|()| true),
        };
        if r.is_err() {
            self.restart_writeback(&mut wb);
        }
        r
    }

    /// Goes back to the verified point: the NAS may have lost what was sent
    /// after it. Notes the connection and link epoch to compare at the next
    /// verify.
    fn restart_writeback(&self, wb: &mut Writeback) {
        let mut st = self.lock();
        st.log.resend_until = st.log.resend_until.max(wb.sent);
        wb.sent = st.log.verified;
        wb.sent_seq = st.log.verified_seq;
        st.log.sent = wb.sent;
        drop(st);
        wb.since_verify.clear();
        wb.link_epoch = self.link.up_epoch();
        wb.conn = self.link.connection();
    }
}

/// The writeback thread. It holds the engine only while working, so that
/// dropping the engine ends it.
fn run(weak: Weak<Engine>) {
    loop {
        let Some(e) = weak.upgrade() else { return };
        if e.lock().log.stop {
            return;
        }
        let step = e.writeback_step();
        if matches!(step, Ok(Step::Sent | Step::Flushed | Step::Verified)) {
            continue;
        }
        let wake_at = e.wb.lock().unwrap_or_else(|e| e.into_inner()).wake_at;
        match wake_at {
            Some(t) => {
                let d = t.saturating_duration_since(Instant::now()).min(Duration::from_millis(50));
                drop(e);
                std::thread::sleep(d.max(Duration::from_micros(200)));
            }
            None => e.wait_for_work(Duration::from_millis(100)),
        }
    }
}
