//! Crash simulator for write-back mode (tests only).
//!
//! One thread drives the engine and writeback piece by piece, so that a run
//! is reproducible from its seed. Both devices model volatile write caches.
//!
//! - A **beast crash** cuts power at any I/O: every later I/O fails, the
//!   engine is dropped without closing, and of the cache device's unflushed
//!   writes any subset survives, torn at sector granularity. Recovery may be
//!   cut again. Afterwards the whole disk must equal its state at the last
//!   completed flush plus a *prefix* of the writes after it (the log is
//!   replayed as a prefix), and that state must stick.
//! - A **NAS crash** keeps a prefix of the NAS's unflushed writes, the last
//!   one possibly torn: ZFS rolls back to a transaction group, which holds
//!   writes in the order they were acknowledged. The NAS is then unreachable
//!   for a moment, so writeback sees an error. Nothing may be lost.
//! - At any time the **NAS image alone** (as after losing the cache device)
//!   must equal the disk at the end of some epoch plus some writes of the
//!   next epoch.
//!
//! Every read must return exactly the current state.

use crate::engine::SimAction;
use crate::format::IMAGE_DATA_OFFSET;
use crate::storage::{MemStorage, Storage};
use crate::{create_cache_with_log, format_image, Engine, ImageParams, Options, Uuid};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::SeqCst};
use std::sync::Arc;

const SECTOR: u64 = 512;
const MIB: u64 = 1 << 20;

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, num: u64, den: u64) -> bool {
        self.below(den) < num
    }
}

/// beast's power, shared by the devices beast uses: once it is cut, every
/// I/O fails.
struct Power {
    /// I/Os left before the cut; the cut happens when this reaches zero.
    left: AtomicI64,
    cut: AtomicBool,
}

impl Power {
    fn new() -> Self {
        Power { left: AtomicI64::new(i64::MAX), cut: AtomicBool::new(false) }
    }

    /// The I/O after the next `n` fails, and everything after it.
    fn cut_after(&self, n: i64) {
        self.left.store(n, SeqCst);
    }

    fn restore(&self) {
        self.left.store(i64::MAX, SeqCst);
        self.cut.store(false, SeqCst);
    }

    fn is_cut(&self) -> bool {
        self.cut.load(SeqCst)
    }
}

/// A device as beast sees it.
struct Dev {
    mem: Arc<MemStorage>,
    power: Arc<Power>,
    /// The NAS is unreachable: every I/O fails.
    down: AtomicBool,
}

impl Dev {
    fn gate(&self) -> io::Result<()> {
        if self.power.is_cut() {
            return Err(io::Error::other("power cut"));
        }
        if self.down.load(SeqCst) {
            return Err(io::Error::other("NAS unreachable"));
        }
        if self.power.left.fetch_sub(1, SeqCst) <= 0 {
            self.power.cut.store(true, SeqCst);
            return Err(io::Error::other("power cut"));
        }
        Ok(())
    }
}

impl Storage for Dev {
    fn size(&self) -> u64 {
        self.mem.size()
    }

    fn sector_size(&self) -> u32 {
        self.mem.sector_size()
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.gate()?;
        self.mem.read_at(off, buf)
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.gate()?;
        self.mem.write_at(off, buf)
    }

    fn flush(&self) -> io::Result<()> {
        self.gate()?;
        self.mem.flush()
    }

    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        self.gate()?;
        self.mem.trim(off, len)
    }
}

/// Sector contents: the writing operation's id, the sector number, then
/// bytes derived from both. Id 0 is a sector of zeros (never written, or
/// trimmed).
fn fill_sector(b: &mut [u8], id: u64, s: u64) {
    b[0..8].copy_from_slice(&id.to_le_bytes());
    b[8..16].copy_from_slice(&s.to_le_bytes());
    let mut x = (id.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ s) | 1;
    for c in b[16..SECTOR as usize].chunks_exact_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        c.copy_from_slice(&x.to_le_bytes());
    }
}

/// The id of the operation whose data sector `s` holds, or `None` for
/// anything no operation wrote there.
fn decode_sector(b: &[u8], s: u64) -> Option<u64> {
    if b.iter().all(|&x| x == 0) {
        return Some(0);
    }
    let id = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let mut want = [0u8; SECTOR as usize];
    fill_sector(&mut want, id, s);
    (id != 0 && b == want).then_some(id)
}

fn decode(b: &[u8], first: u64) -> Vec<Option<u64>> {
    b.chunks_exact(SECTOR as usize).enumerate().map(|(i, c)| decode_sector(c, first + i as u64)).collect()
}

/// One write (id > 0) or TRIM (id 0) of sectors `[first, first + n)`.
#[derive(Clone, Copy, Debug)]
struct Op {
    first: u64,
    n: u64,
    id: u64,
    epoch: u64,
}

/// What the disk must hold.
struct Oracle {
    /// What reads return now.
    cur: Vec<u64>,
    /// The state at the last completed flush.
    durable: Vec<u64>,
    /// Operations since that flush, in order.
    pending: Vec<Op>,
    /// Every (epoch, id) each sector was given, in order, after an implicit
    /// (0, 0). Operations a crash lost are removed.
    hist: Vec<Vec<(u64, u64)>>,
}

impl Oracle {
    fn new(sectors: u64) -> Self {
        let n = sectors as usize;
        Oracle { cur: vec![0; n], durable: vec![0; n], pending: Vec::new(), hist: vec![Vec::new(); n] }
    }

    /// Records an operation; `done` if it completed (else it may or may not
    /// have happened, and the engine is about to crash).
    fn record(&mut self, op: Op, done: bool) {
        for s in op.first..op.first + op.n {
            self.hist[s as usize].push((op.epoch, op.id));
            if done {
                self.cur[s as usize] = op.id;
            }
        }
        self.pending.push(op);
    }

    fn flushed(&mut self) {
        self.durable.copy_from_slice(&self.cur);
        self.pending.clear();
    }

    /// After a crash the disk shows `seen`: it must be the state at the last
    /// flush plus a prefix of the operations after it. The rest are lost.
    fn recovered(&mut self, seen: &[u64]) -> Result<usize, String> {
        let mut work = self.durable.clone();
        let mut bad = work.iter().zip(seen).filter(|(a, b)| a != b).count();
        let mut prefix = (bad == 0).then_some(0);
        for (i, op) in self.pending.iter().enumerate() {
            for s in op.first..op.first + op.n {
                let s = s as usize;
                let was = work[s] != seen[s];
                work[s] = op.id;
                let now = work[s] != seen[s];
                bad = bad + now as usize - was as usize;
            }
            if bad == 0 {
                prefix = Some(i + 1);
            }
        }
        let Some(p) = prefix else {
            let s = (0..seen.len()).find(|&s| seen[s] != self.cur[s] && seen[s] != self.durable[s]);
            return Err(format!(
                "the recovered disk is not the last flush plus a prefix of the {} writes after it \
                 (first sector unlike both the flushed and the newest state: {s:?}; ops {:?})",
                self.pending.len(),
                self.pending
            ));
        };
        let lost = self.pending.len() - p;
        for op in self.pending.drain(p..).rev() {
            for s in (op.first..op.first + op.n).rev() {
                let last = self.hist[s as usize].pop();
                assert_eq!(last.map(|x| x.1), Some(op.id), "history of sector {s}");
            }
        }
        self.pending.clear();
        self.cur.copy_from_slice(seen);
        self.durable.copy_from_slice(seen);
        Ok(lost)
    }

    /// The NAS image must equal the disk at the end of some epoch `k` plus
    /// some writes of epoch `k + 1`.
    fn check_nas_image(&self, img: &[Option<u64>]) -> Result<(), String> {
        let mut cand: Vec<(u64, u64)> = vec![(0, u64::MAX)];
        let mut iv: Vec<(u64, u64)> = Vec::new();
        for (s, &o) in img.iter().enumerate() {
            let Some(o) = o else {
                return Err(format!("NAS sector {s} holds data no write put there"));
            };
            let h = &self.hist[s];
            let entry = |i: usize| if i == 0 { (0, 0) } else { h[i - 1] };
            iv.clear();
            for i in 0..=h.len() {
                let (e, id) = entry(i);
                if id != o {
                    continue;
                }
                let lo = e.saturating_sub(1);
                let hi = if i < h.len() { (entry(i + 1).0.saturating_sub(1)).max(lo) } else { u64::MAX };
                iv.push((lo, hi));
            }
            if iv.is_empty() {
                return Err(format!("NAS sector {s} holds write {o}, which is not in its history {h:?}"));
            }
            iv.sort_unstable();
            let before = cand.clone();
            cand = intersect(&cand, &iv);
            if cand.is_empty() {
                // Name a sector that holds something older than this one
                // allows.
                let lo = iv[0].0;
                let older = (0..s)
                    .find(|&t| {
                        let ht = &self.hist[t];
                        let o = img[t].unwrap();
                        let e = |i: usize| if i == 0 { (0, 0) } else { ht[i - 1] };
                        (0..=ht.len()).all(|i| e(i).1 != o || (i < ht.len() && e(i + 1).0.saturating_sub(1) < lo))
                    })
                    .map(|t| (t, img[t], &self.hist[t]));
                return Err(format!(
                    "the NAS image matches no epoch boundary: sector {s} holds write {o} (history {h:?}, \
                     epochs allowed so far {before:?}); an older sector: {older:?}"
                ));
            }
        }
        Ok(())
    }
}

/// Intersection of two sorted lists of closed intervals (`b` may overlap
/// itself).
fn intersect(a: &[(u64, u64)], b: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for &(a0, a1) in a {
        for &(b0, b1) in b {
            let (lo, hi) = (a0.max(b0), a1.min(b1));
            if lo <= hi {
                match out.last_mut() {
                    Some(l) if lo <= l.1.saturating_add(1) => l.1 = l.1.max(hi),
                    _ => out.push((lo, hi)),
                }
            }
        }
    }
    out.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (lo, hi) in out {
        match merged.last_mut() {
            Some(l) if lo <= l.1.saturating_add(1) => l.1 = l.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    merged
}

#[derive(Default, Debug)]
struct Counts {
    crashes: u32,
    crashes_in_recovery: u32,
    lost_ops: usize,
    nas_crashes: u32,
    nas_image_checks: u32,
    clean_restarts: u32,
    reads: u32,
    writes: u32,
    overlap_verifies: u64,
    batches: u64,
}

struct Sim {
    rng: Rng,
    nas_mem: Arc<MemStorage>,
    ssd_mem: Arc<MemStorage>,
    power: Arc<Power>,
    nas: Arc<Dev>,
    ssd: Arc<Dev>,
    opts: Options,
    sectors: u64,
    oracle: Oracle,
    next_id: u64,
    engine: Option<Engine>,
    counts: Counts,
    /// Print what happens to this sector (`NASDISK_SIM_TRACE`).
    trace: Option<u64>,
    step_no: u32,
}

/// The engine failed while beast's power was on.
fn unexpected(what: &str, e: io::Error) -> ! {
    panic!("{what} failed without a power cut: {e}")
}

impl Sim {
    fn new(seed: u64) -> Sim {
        let mut rng = Rng::new(seed);
        let disk = 4 * MIB;
        let nas_sector = if rng.chance(1, 2) { 512 } else { 4096 };
        let nas_mem = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + disk, nas_sector).with_volatile_cache());
        let p = ImageParams {
            image_uuid: Uuid::from_random([7; 16]),
            virtual_size: None,
            label: "sim".into(),
            discard: false,
        };
        format_image(&*nas_mem, &p).unwrap();
        nas_mem.flush().unwrap();
        let log = [1, 2][rng.below(2) as usize] * MIB;
        // Room for half the disk in the read cache, so lines get evicted.
        let ssd_mem = Arc::new(MemStorage::new(4 * MIB + log + 2 * MIB, 4096).with_volatile_cache());
        create_cache_with_log(&*ssd_mem, Uuid::from_random([9; 16]), log).unwrap();
        ssd_mem.flush().unwrap();
        let power = Arc::new(Power::new());
        let dev = |mem: &Arc<MemStorage>| {
            Arc::new(Dev { mem: mem.clone(), power: power.clone(), down: AtomicBool::new(false) })
        };
        let (nas, ssd) = (dev(&nas_mem), dev(&ssd_mem));
        let opts = Options {
            fetch_unit: [4096, 64 << 10][rng.below(2) as usize],
            writeback_parallel: 1,
            writeback_batch: [64 << 10, 256 << 10, MIB][rng.below(3) as usize],
            ..Options::default()
        };
        let sectors = disk / SECTOR;
        let mut sim = Sim {
            rng,
            nas_mem,
            ssd_mem,
            power,
            nas,
            ssd,
            opts,
            sectors,
            oracle: Oracle::new(sectors),
            next_id: 1,
            engine: None,
            counts: Counts::default(),
            trace: std::env::var("NASDISK_SIM_TRACE").ok().and_then(|v| v.parse().ok()),
            step_no: 0,
        };
        sim.engine = Some(sim.open().unwrap());
        sim
    }

    fn open(&self) -> io::Result<Engine> {
        let opts = self.opts.clone();
        Engine::open(self.nas.clone() as Arc<dyn Storage>, self.ssd.clone() as Arc<dyn Storage>, opts).map(
            |(e, rep)| {
                assert!(rep.write_back);
                e
            },
        )
    }

    fn e(&self) -> &Engine {
        self.engine.as_ref().unwrap()
    }

    fn random_range(&mut self) -> (u64, u64) {
        let n = match self.rng.below(6) {
            0 => 1,
            1 => 8,
            2 => 16,
            3 => 128,
            4 => 1 + self.rng.below(128),
            _ => 8 * (1 + self.rng.below(16)),
        };
        let first = if self.rng.chance(1, 2) {
            self.rng.below((self.sectors - n) / 8 + 1) * 8
        } else {
            self.rng.below(self.sectors - n + 1)
        };
        (first, n)
    }

    /// Reads the whole disk through the engine.
    fn read_disk(&self) -> io::Result<Vec<u64>> {
        let mut out = Vec::with_capacity(self.sectors as usize);
        let mut b = vec![0u8; MIB as usize];
        for off in (0..self.sectors * SECTOR).step_by(MIB as usize) {
            self.e().read(off, &mut b)?;
            for (i, v) in decode(&b, off / SECTOR).into_iter().enumerate() {
                let s = off / SECTOR + i as u64;
                out.push(v.unwrap_or_else(|| panic!("sector {s} holds data no write put there")));
            }
        }
        Ok(out)
    }

    fn check_nas_image(&mut self) {
        let mut b = vec![0u8; (self.sectors * SECTOR) as usize];
        self.nas_mem.read_at(IMAGE_DATA_OFFSET, &mut b).unwrap();
        if let Err(e) = self.oracle.check_nas_image(&decode(&b, 0)) {
            panic!("{e}");
        }
        self.counts.nas_image_checks += 1;
    }

    /// Writeback until the log has `need` bytes free.
    fn make_room(&self, need: u64) -> io::Result<()> {
        for _ in 0..100 {
            let log = self.e().stats().log;
            if log.used + need <= log.size {
                return Ok(());
            }
            let e = self.e();
            e.sim_writeback(SimAction::Flush)?;
            while e.sim_writeback(SimAction::Send)? {}
            e.sim_writeback(SimAction::Verify)?;
        }
        panic!("writeback could not free {need} bytes of log space");
    }

    fn write(&mut self) {
        let (first, n) = self.random_range();
        let trim = self.rng.chance(1, 8);
        let fua = !trim && self.rng.chance(1, 20);
        let need = 4096 + if trim { 0 } else { (n * SECTOR).next_multiple_of(4096) };
        if self.make_room(need).is_err() {
            return;
        }
        let epoch = self.e().stats().log.epoch;
        let id = if trim { 0 } else { self.next_id };
        self.next_id += !trim as u64;
        let op = Op { first, n, id, epoch };
        let r = if trim {
            self.e().unmap(first * SECTOR, n * SECTOR)
        } else {
            let mut b = vec![0u8; (n * SECTOR) as usize];
            for (i, c) in b.chunks_exact_mut(SECTOR as usize).enumerate() {
                fill_sector(c, id, first + i as u64);
            }
            self.e().write(first * SECTOR, &b, fua)
        };
        self.counts.writes += 1;
        if self.trace.is_some_and(|t| (first..first + n).contains(&t)) {
            let log = self.e().stats().log;
            eprintln!(
                "step {}: {op:?} fua {fua} -> {:?} (log {log:?})",
                self.step_no,
                r.as_ref().map_err(|e| e.to_string())
            );
        }
        match r {
            Ok(()) => {
                self.oracle.record(op, true);
                if fua {
                    self.oracle.flushed();
                }
            }
            Err(e) if self.power.is_cut() => {
                let _ = e;
                self.oracle.record(op, false);
            }
            Err(e) => unexpected("a write", e),
        }
    }

    /// A random read, which must return the current state. With `nas_down`
    /// it may fail.
    fn read(&mut self, nas_down: bool) {
        let (first, n) = self.random_range();
        let mut b = vec![0u8; (n * SECTOR) as usize];
        match self.e().read(first * SECTOR, &mut b) {
            Ok(()) => {
                for (i, v) in decode(&b, first).into_iter().enumerate() {
                    let s = first + i as u64;
                    let want = self.oracle.cur[s as usize];
                    assert_eq!(v, Some(want), "read of sector {s} (in {n} at {first}): want write {want}");
                }
                self.counts.reads += 1;
            }
            Err(_) if self.power.is_cut() || nas_down => {}
            Err(e) => unexpected("a read", e),
        }
    }

    fn flush(&mut self) {
        self.note("flush");
        match self.e().flush() {
            Ok(()) => self.oracle.flushed(),
            Err(_) if self.power.is_cut() => {}
            Err(e) => unexpected("a flush", e),
        }
    }

    fn writeback(&mut self) {
        let a = match self.rng.below(4) {
            0 | 1 => SimAction::Send,
            2 => SimAction::Flush,
            _ => SimAction::Verify,
        };
        let r = self.e().sim_writeback(a);
        if self.trace.is_some() {
            let log = self.e().stats().log;
            self.note(&format!("writeback {a:?} -> {:?} (log {log:?})", r.as_ref().map_err(|e| e.to_string())));
        }
        match r {
            Ok(_) => {}
            Err(_) if self.power.is_cut() => {}
            Err(e) => unexpected("writeback", e),
        }
    }

    fn tally(&mut self) {
        if let Some(e) = &self.engine {
            let st = e.stats();
            self.counts.overlap_verifies += st.wb_overlap_verifies;
            self.counts.batches += st.wb_batches;
        }
    }

    /// beast loses power (now, or at the cut that already happened).
    fn crash(&mut self) {
        self.note("crash");
        self.counts.crashes += 1;
        self.tally();
        self.power.cut.store(true, SeqCst);
        self.engine = None;
        loop {
            // Each unflushed write survives or not; with `torn`, sectors of
            // the surviving ones may still be lost.
            let (salt, torn) = (self.rng.next(), self.rng.chance(1, 3));
            let mut rng = Rng::new(self.rng.next());
            self.ssd_mem.power_loss_torn(|i, _| {
                let keep_write = Rng::new(i as u64 ^ salt).below(2) == 0;
                keep_write && (!torn || rng.below(8) != 0)
            });
            self.power.restore();
            let cut_recovery = self.rng.chance(1, 4);
            if cut_recovery {
                self.power.cut_after(self.rng.below(30) as i64);
            }
            match self.open() {
                Ok(e) => {
                    self.power.restore();
                    self.engine = Some(e);
                    break;
                }
                Err(_) if self.power.is_cut() => self.counts.crashes_in_recovery += 1,
                Err(e) => panic!("open after a crash failed: {e}"),
            }
        }
        let seen = self.read_disk().unwrap_or_else(|e| unexpected("reading the recovered disk", e));
        match self.oracle.recovered(&seen) {
            Ok(lost) => self.counts.lost_ops += lost,
            Err(e) => panic!("{e}"),
        }
        self.check_nas_image();
    }

    /// The NAS loses power: a prefix of its unflushed writes survives, the
    /// last one possibly torn. Writeback sees it fail before it comes back.
    fn nas_crash(&mut self) {
        self.note("NAS crash");
        self.counts.nas_crashes += 1;
        let n = self.nas_mem.unflushed_writes() as u64;
        let k = self.rng.below(n + 1) as usize;
        let mut rng = Rng::new(self.rng.next());
        self.nas_mem.power_loss_torn(|i, _| i < k || (i == k && rng.chance(1, 2)));
        self.nas.down.store(true, SeqCst);
        match self.e().sim_writeback(SimAction::Verify) {
            Ok(_) | Err(_) => {}
        }
        if self.rng.chance(1, 2) {
            self.read(true);
        }
        self.nas.down.store(false, SeqCst);
        self.check_nas_image();
    }

    /// A clean shutdown and start (either may meet a planned power cut).
    fn restart(&mut self) {
        self.note("clean restart");
        self.tally();
        match self.engine.take().unwrap().close() {
            Ok(()) => self.oracle.flushed(),
            Err(_) if self.power.is_cut() => return self.crash(),
            Err(e) => unexpected("close", e),
        }
        self.counts.clean_restarts += 1;
        match self.open() {
            Ok(e) => self.engine = Some(e),
            Err(_) if self.power.is_cut() => return self.crash(),
            Err(e) => unexpected("open after a clean close", e),
        }
        let seen = match self.read_disk() {
            Ok(seen) => seen,
            Err(_) if self.power.is_cut() => return self.crash(),
            Err(e) => unexpected("reading the disk", e),
        };
        if let Some(s) = (0..seen.len()).find(|&s| seen[s] != self.oracle.cur[s]) {
            let mut b = vec![0u8; 4096];
            let at = s as u64 * SECTOR / 4096 * 4096;
            self.nas_mem.read_at(IMAGE_DATA_OFFSET + at, &mut b).unwrap();
            let i = (s as u64 * SECTOR - at) as usize;
            panic!(
                "after a clean restart sector {s} holds write {}, not {} (NAS has {:?}; {})",
                seen[s],
                self.oracle.cur[s],
                decode_sector(&b[i..i + 512], s as u64),
                self.e().debug_where(s as u64 * SECTOR)
            );
        }
    }

    fn note(&self, what: &str) {
        if let Some(t) = self.trace {
            let v = self.oracle.cur[t as usize];
            eprintln!("step {}: {what} (sector {t} = {v})", self.step_no);
        }
    }

    fn step(&mut self) {
        self.step_no += 1;
        match self.rng.below(100) {
            0..=29 => self.write(),
            30..=54 => self.read(false),
            55..=61 => self.flush(),
            62..=89 => self.writeback(),
            90..=92 => self.check_nas_image(),
            93..=94 => {
                // A cut somewhere in the next few I/Os.
                let n = self.rng.below(40) as i64;
                self.power.cut_after(n);
            }
            95 => self.crash(),
            96..=97 => self.nas_crash(),
            _ => self.restart(),
        }
        if self.power.is_cut() {
            self.crash();
        }
        self.e().check_invariants();
    }

    /// Writes everything back, then checks the NAS image and a clean
    /// restart.
    fn finish(&mut self) {
        self.power.restore();
        let e = self.e();
        e.sim_writeback(SimAction::Flush).unwrap();
        while e.sim_writeback(SimAction::Send).unwrap() {}
        e.sim_writeback(SimAction::Verify).unwrap();
        let log = e.stats().log;
        assert_eq!((log.unsent, log.unverified, log.dirty_bytes), (0, 0, 0), "{log:?}");
        let mut b = vec![0u8; (self.sectors * SECTOR) as usize];
        self.nas_mem.read_at(IMAGE_DATA_OFFSET, &mut b).unwrap();
        for (s, v) in decode(&b, 0).into_iter().enumerate() {
            assert_eq!(v, Some(self.oracle.cur[s]), "NAS sector {s} after writing everything back");
        }
        self.restart();
        self.tally();
        // The volume was released: its dirty flag is clear.
        self.engine.take().unwrap().close().unwrap();
        let img = match crate::format::read_image(&*self.nas_mem).unwrap() {
            crate::format::ImageState::Formatted { header, .. } => header,
            crate::format::ImageState::Blank => panic!("blank volume"),
        };
        assert_eq!(img.flags & crate::format::IMAGE_DIRTY, 0, "the volume is still marked dirty");
    }
}

fn run(seed: u64, steps: u32) -> Counts {
    let mut sim = Sim::new(seed);
    for _ in 0..steps {
        sim.step();
    }
    sim.finish();
    sim.counts
}

fn run_seeds(seeds: std::ops::Range<u64>, steps: u32) {
    let mut total = Counts::default();
    for seed in seeds {
        let c = std::panic::catch_unwind(|| run(seed, steps))
            .unwrap_or_else(|_| panic!("crash simulator failed with seed {seed} ({steps} steps)"));
        total.crashes += c.crashes;
        total.crashes_in_recovery += c.crashes_in_recovery;
        total.lost_ops += c.lost_ops;
        total.nas_crashes += c.nas_crashes;
        total.nas_image_checks += c.nas_image_checks;
        total.clean_restarts += c.clean_restarts;
        total.reads += c.reads;
        total.writes += c.writes;
        total.overlap_verifies += c.overlap_verifies;
        total.batches += c.batches;
    }
    eprintln!("{total:?}");
    assert!(total.crashes > 0 && total.crashes_in_recovery > 0 && total.lost_ops > 0, "{total:?}");
    assert!(total.nas_crashes > 0 && total.clean_restarts > 0 && total.overlap_verifies > 0, "{total:?}");
}

#[test]
fn crash_simulator() {
    run_seeds(1..25, 1500);
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// More seeds: `NASDISK_SIM_FIRST=1000 NASDISK_SIM_SEEDS=500 cargo test
/// --release sim::crash_simulator_long -- --ignored`.
#[test]
#[ignore]
fn crash_simulator_long() {
    let (first, n) = (env_u64("NASDISK_SIM_FIRST", 1000), env_u64("NASDISK_SIM_SEEDS", 500));
    run_seeds(first..first + n, env_u64("NASDISK_SIM_STEPS", 4000) as u32);
}

#[test]
fn intervals_intersect() {
    assert_eq!(intersect(&[(0, u64::MAX)], &[(3, 5), (4, 9)]), vec![(3, 9)]);
    assert_eq!(intersect(&[(0, 4), (8, 10)], &[(3, 9)]), vec![(3, 4), (8, 9)]);
    assert!(intersect(&[(0, 2)], &[(3, 9)]).is_empty());
}

#[test]
fn sectors_decode_back_to_their_writer() {
    let mut b = [0u8; 512];
    fill_sector(&mut b, 42, 7);
    assert_eq!(decode_sector(&b, 7), Some(42));
    assert_eq!(decode_sector(&b, 8), None);
    b[300] ^= 1;
    assert_eq!(decode_sector(&b, 7), None);
    assert_eq!(decode_sector(&[0u8; 512], 3), Some(0));
}

#[test]
fn the_oracle_accepts_prefixes_only() {
    let mut o = Oracle::new(4);
    o.record(Op { first: 0, n: 2, id: 1, epoch: 1 }, true);
    o.flushed();
    o.record(Op { first: 1, n: 2, id: 2, epoch: 2 }, true);
    o.record(Op { first: 3, n: 1, id: 3, epoch: 2 }, true);
    // Write 3 without write 2 is not a prefix.
    assert!(o.recovered(&[1, 1, 0, 3]).is_err());
    assert_eq!(o.recovered(&[1, 2, 2, 0]), Ok(1));
    assert_eq!(o.hist[3], vec![]);
    // Epoch 1 complete, epoch 2 partly there: fine. Epoch 2 without epoch 1:
    // not.
    let mut o = Oracle::new(4);
    o.record(Op { first: 0, n: 1, id: 1, epoch: 1 }, true);
    o.record(Op { first: 1, n: 1, id: 2, epoch: 2 }, true);
    o.record(Op { first: 2, n: 1, id: 3, epoch: 2 }, true);
    assert!(o.check_nas_image(&[Some(1), Some(0), Some(3), Some(0)]).is_ok());
    assert!(o.check_nas_image(&[Some(0), Some(2), Some(0), Some(0)]).is_err());
    assert!(o.check_nas_image(&[Some(0), Some(0), Some(0), Some(0)]).is_ok());
    assert!(o.check_nas_image(&[Some(1), Some(2), Some(3), Some(9)]).is_err());
}

/// One seed: `NASDISK_SIM_SEED=3 NASDISK_SIM_TRACE=3077 cargo test --release sim::one_seed -- --ignored --nocapture`.
#[test]
#[ignore]
fn one_seed() {
    eprintln!("{:?}", run(env_u64("NASDISK_SIM_SEED", 1), env_u64("NASDISK_SIM_STEPS", 1500) as u32));
}
