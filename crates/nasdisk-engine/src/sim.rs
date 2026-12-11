//! Crash simulator for write-back mode (tests only).
//!
//! One thread drives the engine and writeback piece by piece, so that a run
//! is reproducible from its seed. Both devices model volatile write caches.
//!
//! - A **PC crash** cuts power at any I/O: every later I/O fails, the
//!   engine is dropped without closing, and of the cache device's unflushed
//!   writes any subset survives, torn at sector granularity. Recovery may be
//!   cut again. Afterwards the whole disk must equal its state at the last
//!   completed flush plus a *prefix* of the writes after it (the log is
//!   replayed as a prefix), and that state must stick.
//! - A **NAS crash** keeps a prefix of the NAS's unflushed writes, the last
//!   one possibly torn: ZFS rolls back to a transaction group, which holds
//!   writes in the order they were acknowledged. Then the NAS is either
//!   unreachable for a while, or its disk is removed and comes back under a
//!   new handle, or nothing fails at all and only the iSCSI connection is
//!   new (Windows replayed the requests it held). Nothing may be lost.
//! - A **rollback**: while the PC is down, the NAS volume is replaced by an
//!   earlier state of itself (a snapshot). The next open must either show
//!   the state it would have shown anyway (the log covers what the snapshot
//!   lacks), or start cold on exactly the snapshot (the log is empty), or
//!   refuse; after a refusal, discarding the cache shows the snapshot.
//! - At any time the **NAS image alone** (as after losing the cache device)
//!   must equal the disk at the end of some epoch plus some writes of the
//!   next epoch.
//!
//! Writeback runs as its threads would, one piece at a time in random
//! order: the driver's decisions, the NAS writes of the batches in flight
//! (in any order), the parts of a running verify, and SSD flushes.
//!
//! Every read must return exactly the current state, and every valid block
//! of the read cache must hold what the NAS holds.

use crate::engine::SimAction;
use crate::format::IMAGE_DATA_OFFSET;
use crate::storage::{MemStorage, Storage};
use crate::{
    create_cache_with_log, discard_cache, format_image, Engine, ImageParams, NasDevice, OpenReport, Options, Uuid,
};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// the PC's power, shared by the devices the PC uses: once it is cut, every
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

/// A device as the PC sees it.
struct Dev {
    mem: Arc<MemStorage>,
    power: Arc<Power>,
    /// The NAS is unreachable: every I/O fails.
    down: AtomicBool,
    /// The disk was removed: this handle fails for good.
    dead: AtomicBool,
}

impl Dev {
    fn new(mem: &Arc<MemStorage>, power: &Arc<Power>) -> Arc<Dev> {
        Arc::new(Dev {
            mem: mem.clone(),
            power: power.clone(),
            down: AtomicBool::new(false),
            dead: AtomicBool::new(false),
        })
    }

    fn gate(&self) -> io::Result<()> {
        if self.power.is_cut() {
            return Err(io::Error::other("power cut"));
        }
        if self.dead.load(SeqCst) {
            return Err(io::Error::other("the device is gone"));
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

/// The NAS disk as Windows shows it: a handle that can fail for good (the
/// disk was removed) and come back as a new one, over an iSCSI connection
/// that can be made again.
struct SimNas {
    cur: Mutex<Arc<Dev>>,
    /// The disk is not there: opening it fails.
    gone: AtomicBool,
    conn: AtomicU64,
}

impl SimNas {
    fn dev(&self) -> Arc<Dev> {
        self.cur.lock().unwrap().clone()
    }
}

impl NasDevice for SimNas {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        let d = self.dev();
        if d.power.is_cut() {
            return Err(io::Error::other("power cut"));
        }
        if self.gone.load(SeqCst) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no disk with that serial number"));
        }
        Ok(d)
    }

    fn connection(&self) -> Option<String> {
        Some(format!("connection {}", self.conn.load(SeqCst)))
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

    /// The disk was rolled back to `state`: history starts again there.
    fn reset(&mut self, state: &[u64]) {
        self.cur.copy_from_slice(state);
        self.durable.copy_from_slice(state);
        self.pending.clear();
        for (h, &v) in self.hist.iter_mut().zip(state) {
            *h = vec![(0, v)];
        }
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
    nas_outages: u32,
    nas_removals: u32,
    hidden_reboots: u32,
    wb_reconnects: u64,
    rollbacks: u32,
    rollbacks_covered: u32,
    rollbacks_cold: u32,
    rollbacks_refused: u32,
    nas_image_checks: u32,
    nas_image_skips: u32,
    clean_restarts: u32,
    reads: u32,
    writes: u32,
    overlap_verifies: u64,
    batches: u64,
    epoch_waits: u64,
    verify_waits: u64,
    cache_bytes: u64,
    cache_dropped: u64,
}

struct Sim {
    rng: Rng,
    nas_mem: Arc<MemStorage>,
    ssd_mem: Arc<MemStorage>,
    power: Arc<Power>,
    nas: Arc<SimNas>,
    ssd: Arc<Dev>,
    /// Something happened to the NAS since writeback last verified, so a
    /// writeback error is expected.
    nas_event: bool,
    /// The NAS volume as it was at some earlier moment.
    snapshot: Option<Vec<u8>>,
    /// A NAS restart that showed no error lost writes it had acknowledged:
    /// until writeback notices and has sent everything again, data sent
    /// after them can leave the NAS image out of epoch order.
    nas_mixed: bool,
    /// While `nas_mixed`: the NAS may hold data sent from the log up to
    /// here (log position) out of order.
    mixed_until: u64,
    /// While `nas_mixed` and writeback has not noticed yet: its reconnect
    /// count when the NAS restarted.
    mixed_watch: Option<u64>,
    /// The NAS volume was rolled back to these sectors, and no open has
    /// succeeded since.
    rolled_back: Option<Vec<u64>>,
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

/// The engine failed while the PC's power was on.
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
        let nas = Arc::new(SimNas {
            cur: Mutex::new(Dev::new(&nas_mem, &power)),
            gone: AtomicBool::new(false),
            conn: AtomicU64::new(1),
        });
        let ssd = Dev::new(&ssd_mem, &power);
        let opts = Options {
            fetch_unit: [4096, 64 << 10][rng.below(2) as usize],
            writeback_parallel: 1,
            writeback_batch: [64 << 10, 256 << 10, MIB][rng.below(3) as usize],
            cache_writes: rng.below(8) != 0,
            // NAS requests run inline and probes happen at once, so a run
            // depends on its seed only.
            nas_wait: Duration::ZERO,
            nas_probe_interval: Duration::ZERO,
            nas_check_interval: Duration::ZERO,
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
            nas_event: false,
            snapshot: None,
            nas_mixed: false,
            mixed_until: 0,
            mixed_watch: None,
            rolled_back: None,
            opts,
            sectors,
            oracle: Oracle::new(sectors),
            next_id: 1,
            engine: None,
            counts: Counts::default(),
            trace: std::env::var("NASDISK_SIM_TRACE").ok().and_then(|v| v.parse().ok()),
            step_no: 0,
        };
        sim.engine = Some(sim.open().unwrap().0);
        sim
    }

    fn open(&self) -> io::Result<(Engine, OpenReport)> {
        let opts = self.opts.clone();
        Engine::open_device(self.nas.clone(), self.ssd.clone() as Arc<dyn Storage>, opts).inspect(|(_, rep)| {
            assert!(rep.write_back);
        })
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
        if self.nas_mixed {
            self.counts.nas_image_skips += 1;
            return;
        }
        let mut b = vec![0u8; (self.sectors * SECTOR) as usize];
        self.nas_mem.read_at(IMAGE_DATA_OFFSET, &mut b).unwrap();
        self.note("check NAS image");
        if let Err(e) = self.oracle.check_nas_image(&decode(&b, 0)) {
            panic!("{e}");
        }
        self.counts.nas_image_checks += 1;
    }

    /// Writeback until the log has `need` bytes free.
    fn make_room(&self, need: u64) -> io::Result<()> {
        let log = self.e().stats().log;
        if log.used + need <= log.size {
            return Ok(());
        }
        self.e().drain()?;
        let log = self.e().stats().log;
        assert!(log.used + need <= log.size, "writeback could not free {need} bytes of log space: {log:?}");
        Ok(())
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

    /// A few pieces of writeback, as its threads would do them meanwhile.
    fn writeback(&mut self) {
        for _ in 0..1 + self.rng.below(4) {
            let a = self.random_action();
            self.writeback_action(a, false);
            if self.power.is_cut() {
                return;
            }
        }
    }

    fn random_action(&mut self) -> SimAction {
        match self.rng.below(8) {
            0..=2 => SimAction::Drive,
            3..=5 => SimAction::Send(self.rng.next()),
            6 => SimAction::Verify,
            _ => SimAction::Flush,
        }
    }

    /// One writeback action. Errors are expected after a NAS event until
    /// writeback verifies again, and anytime with `nas_away`.
    fn writeback_action(&mut self, a: SimAction, nas_away: bool) {
        let verifies = self.e().stats().wb_verifies;
        let r = self.e().sim_writeback(a);
        if self.trace.is_some() {
            let log = self.e().stats().log;
            self.note(&format!("writeback {a:?} -> {:?} (log {log:?})", r.as_ref().map_err(|e| e.to_string())));
        }
        // Only a verify that reached the NAS shows it is usable again.
        let verified = self.e().stats().wb_verifies > verifies;
        match r {
            Ok(_) if verified && !nas_away => self.nas_event = false,
            Ok(_) => {}
            Err(_) if self.power.is_cut() || self.nas_event || nas_away => {}
            Err(e) => unexpected("writeback", e),
        }
    }

    fn tally(&mut self) {
        if let Some(e) = &self.engine {
            let st = e.stats();
            self.counts.overlap_verifies += st.wb_overlap_verifies;
            self.counts.batches += st.wb_batches;
            self.counts.wb_reconnects += st.wb_reconnects;
            self.counts.epoch_waits += st.wb_epoch_waits;
            self.counts.verify_waits += st.wb_verify_waits;
            self.counts.cache_bytes += st.wb_cache_bytes;
            self.counts.cache_dropped += st.wb_cache_dropped;
        }
    }

    /// The NAS volume as it is now, unflushed writes included (as a ZFS
    /// snapshot takes it).
    fn take_snapshot(&mut self) {
        if self.nas_mixed {
            return;
        }
        self.note("snapshot");
        let mut b = vec![0u8; self.nas_mem.size() as usize];
        self.nas_mem.read_at(0, &mut b).unwrap();
        self.snapshot = Some(b);
    }

    /// While the PC is down, the NAS volume goes back to the snapshot (if
    /// one was taken, now and then). Returns the sectors of the rollback
    /// that the next open must deal with, if there is one.
    fn maybe_roll_back(&mut self) -> Option<Vec<u64>> {
        if self.rolled_back.is_some() {
            return self.rolled_back.clone();
        }
        if self.snapshot.is_none() || !self.rng.chance(1, 3) {
            return None;
        }
        self.note("rollback");
        self.counts.rollbacks += 1;
        let snap = self.snapshot.clone().unwrap();
        self.nas_mem.write_at(0, &snap).unwrap();
        self.nas_mem.flush().unwrap();
        let sectors: Vec<u64> = decode(&snap[IMAGE_DATA_OFFSET as usize..], 0)
            .into_iter()
            .enumerate()
            .map(|(s, v)| v.unwrap_or_else(|| panic!("snapshot sector {s} holds data no write put there")))
            .collect();
        self.rolled_back = Some(sectors.clone());
        Some(sectors)
    }

    /// Opens after a rollback to `snap`. The disk must then show what it
    /// would have shown without the rollback (returns false), or exactly
    /// the snapshot after a cold start or a refusal and a discard (returns
    /// true, and the oracle starts again from the snapshot).
    fn open_after_rollback(&mut self, snap: &[u64]) -> io::Result<bool> {
        let opened = self.open();
        if opened.is_ok() {
            self.power.restore();
        }
        let (e, rep, shows_snapshot) = match opened {
            Ok((e, rep)) if rep.cold_reason.contains("older") => {
                assert_eq!(rep.log_records, 0, "a cold start over an older volume with records in the log");
                self.counts.rollbacks_cold += 1;
                (e, rep, true)
            }
            Ok((e, rep)) => {
                self.counts.rollbacks_covered += 1;
                (e, rep, false)
            }
            Err(e) if self.power.is_cut() => return Err(e),
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("older than this cache") || msg.contains("released since"),
                    "open after a rollback failed for another reason: {msg}"
                );
                self.counts.rollbacks_refused += 1;
                self.power.restore();
                let nas = self.nas.dev();
                let new_uuid = Uuid::from_random(self.rng.next().to_le_bytes().repeat(2).try_into().unwrap());
                discard_cache(&*nas, &*self.ssd, new_uuid).expect("discarding the cache");
                let (e, rep) = self.open().expect("open after discarding the cache");
                assert!(!rep.warm && rep.log_records == 0, "{rep:?}");
                (e, rep, true)
            }
        };
        // The NAS is the snapshot now (taken while its image was in order).
        self.nas_mixed = false;
        self.mixed_until = 0;
        self.mixed_watch = None;
        self.rolled_back = None;
        if shows_snapshot {
            assert!(!rep.warm, "a warm start over a rolled-back volume");
            self.snapshot = None;
            self.engine = Some(e);
            let seen = self.read_disk().unwrap_or_else(|e| unexpected("reading the rolled-back disk", e));
            if let Some(s) = (0..seen.len()).find(|&s| seen[s] != snap[s]) {
                panic!("after a rollback sector {s} holds write {}, not the snapshot's {}", seen[s], snap[s]);
            }
            self.oracle.reset(snap);
        } else {
            self.engine = Some(e);
        }
        Ok(shows_snapshot)
    }

    /// the PC loses power (now, or at the cut that already happened).
    fn crash(&mut self) {
        self.note("crash");
        self.counts.crashes += 1;
        self.tally();
        self.engine_replaced();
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
            let rollback = self.maybe_roll_back();
            let cut_recovery = self.rng.chance(1, 4);
            if cut_recovery {
                self.power.cut_after(self.rng.below(30) as i64);
            }
            if let Some(snap) = rollback {
                match self.open_after_rollback(&snap) {
                    Ok(true) => return,
                    Ok(false) => break,
                    Err(_) if self.power.is_cut() => {
                        self.counts.crashes_in_recovery += 1;
                        continue;
                    }
                    Err(e) => unexpected("open after a rollback", e),
                }
            }
            match self.open() {
                Ok((e, _)) => {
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
    /// last one possibly torn. Then it is unreachable for a while, or its
    /// disk is removed and comes back as a new one, or nothing shows but a
    /// new connection.
    fn nas_crash(&mut self) {
        self.note("NAS crash");
        self.counts.nas_crashes += 1;
        let n = self.nas_mem.unflushed_writes() as u64;
        let k = self.rng.below(n + 1) as usize;
        let lost = (k as u64) < n;
        let mut rng = Rng::new(self.rng.next());
        self.nas_mem.power_loss_torn(|i, _| i < k || (i == k && rng.chance(1, 2)));
        self.nas_event = true;
        // What was sent and not verified may be gone. If no request fails
        // before the NAS is back, writeback goes on sending after it until
        // its next verify notices the new connection.
        let st = self.e().stats();
        let outages = self.e().link_status().outages;
        match self.rng.below(3) {
            0 => {
                // Unreachable for a while; Windows then connects again.
                self.counts.nas_outages += 1;
                let dev = self.nas.dev();
                dev.down.store(true, SeqCst);
                self.while_nas_away();
                dev.down.store(false, SeqCst);
                self.nas.conn.fetch_add(1, SeqCst);
            }
            1 => {
                self.counts.nas_removals += 1;
                let old = self.nas.dev();
                old.dead.store(true, SeqCst);
                self.nas.gone.store(true, SeqCst);
                self.while_nas_away();
                *self.nas.cur.lock().unwrap() = Dev::new(&self.nas_mem, &self.power);
                self.nas.gone.store(false, SeqCst);
                self.nas.conn.fetch_add(1, SeqCst);
            }
            _ => {
                self.counts.hidden_reboots += 1;
                self.nas.conn.fetch_add(1, SeqCst);
                self.note("hidden NAS reboot");
            }
        }
        let noticed = self.engine.as_ref().is_some_and(|e| e.link_status().outages > outages);
        // Writes of batches in flight may have reached the NAS too.
        if lost && st.log.unverified + st.log.in_flight > 0 && !noticed && !self.power.is_cut() {
            self.nas_mixed = true;
            self.mixed_until = self.mixed_until.max(self.e().stats().log.head);
            self.mixed_watch.get_or_insert(st.wb_reconnects);
        }
        self.check_nas_image();
    }

    /// A few requests while the NAS is unreachable: writes go to the log,
    /// reads that need the NAS and writeback may fail.
    fn while_nas_away(&mut self) {
        for _ in 0..1 + self.rng.below(4) {
            match self.rng.below(3) {
                0 => self.write(),
                1 => self.read(true),
                _ => {
                    let a = self.random_action();
                    self.writeback_action(a, true);
                }
            }
            if self.power.is_cut() {
                return;
            }
        }
    }

    /// The engine is dropped or closed: one opened next sends again from
    /// its verified point, in order.
    fn engine_replaced(&mut self) {
        if let (true, Some(_), Some(e)) = (self.nas_mixed, self.mixed_watch, &self.engine) {
            self.mixed_until = self.mixed_until.max(e.stats().log.head);
        }
        self.mixed_watch = None;
    }

    /// A clean shutdown and start (either may meet a planned power cut).
    fn restart(&mut self) {
        self.note("clean restart");
        self.tally();
        self.engine_replaced();
        match self.engine.take().unwrap().close() {
            Ok(()) => self.oracle.flushed(),
            Err(_) if self.power.is_cut() => return self.crash(),
            Err(e) => unexpected("close", e),
        }
        self.counts.clean_restarts += 1;
        if let Some(snap) = self.maybe_roll_back() {
            match self.open_after_rollback(&snap) {
                Ok(true) => return,
                Ok(false) => {}
                Err(_) if self.power.is_cut() => return self.crash(),
                Err(e) => unexpected("open after a rollback", e),
            }
        } else {
            match self.open() {
                Ok((e, _)) => self.engine = Some(e),
                Err(_) if self.power.is_cut() => return self.crash(),
                Err(e) => unexpected("open after a clean close", e),
            }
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
        match self.rng.below(1000) {
            0..=299 => self.write(),
            300..=549 => self.read(false),
            550..=619 => self.flush(),
            620..=889 => self.writeback(),
            890..=919 => self.check_nas_image(),
            920..=939 => {
                // A cut somewhere in the next few I/Os.
                let n = self.rng.below(40) as i64;
                self.power.cut_after(n);
            }
            940..=949 => self.crash(),
            950..=969 => self.nas_crash(),
            970..=974 => self.take_snapshot(),
            _ => self.restart(),
        }
        if self.power.is_cut() {
            self.crash();
        }
        self.e().check_invariants();
        if self.rng.chance(1, 16) {
            self.e().check_read_cache(&*self.ssd_mem, &*self.nas_mem);
        }
        if self.nas_mixed {
            // Until writeback has noticed, anything logged may be sent out
            // of order; afterwards it sends everything again in order.
            let st = self.e().stats();
            if let Some(w) = self.mixed_watch {
                if st.wb_reconnects > w {
                    self.mixed_watch = None;
                } else {
                    self.mixed_until = self.mixed_until.max(st.log.head);
                }
            }
            if self.mixed_watch.is_none() && st.log.sent >= self.mixed_until {
                self.note("NAS image in order again");
                self.nas_mixed = false;
                self.mixed_until = 0;
            }
        }
    }

    /// Writes everything back, then checks the NAS image and a clean
    /// restart.
    fn finish(&mut self) {
        self.power.restore();
        let e = self.e();
        // The first verify after a NAS event may find it and send again.
        let mut tries = 0;
        let drained = loop {
            let r = e.drain();
            tries += 1;
            if r.is_ok() || tries == 3 {
                break r;
            }
        };
        drained.unwrap_or_else(|e| unexpected("writing everything back", e));
        e.check_read_cache(&*self.ssd_mem, &*self.nas_mem);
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
        total.nas_outages += c.nas_outages;
        total.nas_removals += c.nas_removals;
        total.hidden_reboots += c.hidden_reboots;
        total.wb_reconnects += c.wb_reconnects;
        total.rollbacks += c.rollbacks;
        total.rollbacks_covered += c.rollbacks_covered;
        total.rollbacks_cold += c.rollbacks_cold;
        total.rollbacks_refused += c.rollbacks_refused;
        total.nas_image_checks += c.nas_image_checks;
        total.nas_image_skips += c.nas_image_skips;
        total.clean_restarts += c.clean_restarts;
        total.reads += c.reads;
        total.writes += c.writes;
        total.overlap_verifies += c.overlap_verifies;
        total.batches += c.batches;
        total.epoch_waits += c.epoch_waits;
        total.verify_waits += c.verify_waits;
        total.cache_bytes += c.cache_bytes;
        total.cache_dropped += c.cache_dropped;
    }
    eprintln!("{total:?}");
    assert!(total.crashes > 0 && total.crashes_in_recovery > 0 && total.lost_ops > 0, "{total:?}");
    assert!(total.nas_crashes > 0 && total.clean_restarts > 0 && total.overlap_verifies > 0, "{total:?}");
    assert!(total.nas_outages > 0 && total.nas_removals > 0 && total.hidden_reboots > 0, "{total:?}");
    assert!(total.wb_reconnects > 0 && total.rollbacks > 0, "{total:?}");
    assert!(total.rollbacks_refused > 0 && total.rollbacks_covered > 0, "{total:?}");
    assert!(total.epoch_waits > 0 && total.verify_waits > 0, "{total:?}");
    assert!(total.cache_bytes > total.cache_dropped && total.cache_dropped > 0, "{total:?}");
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
