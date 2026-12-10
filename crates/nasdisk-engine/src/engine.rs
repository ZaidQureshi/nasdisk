//! The cache engine.
//!
//! Reads go through the SSD read cache: blocks found there are read from the
//! SSD, the rest are fetched from the NAS in whole aligned units (64 KiB by
//! default, the zvol's block size), returned, and written to the SSD for next
//! time. Writes go straight through to the NAS and drop the cached copies of
//! the blocks they change; the SSD never holds data the NAS lacks, so losing
//! the SSD loses nothing.
//!
//! # Concurrency
//!
//! One mutex guards the index. Data moves outside it, with the slots in use
//! pinned. A fill may only mark blocks valid if no write to their line
//! started or finished while it read the NAS and no write is still in
//! flight; otherwise it might cache data a write just replaced. Reads that
//! need blocks another read is filling wait for that fill instead of
//! fetching the same data again.
//!
//! # Persistence
//!
//! A clean shutdown saves the cache map after flushing the SSD, and the next
//! start loads it if the volume was not attached anywhere else in between.
//! After a crash the cache starts empty: the map is only trusted when the
//! superblock says it was closed cleanly.

use crate::align::{AlignedBuf, BufPool};
use crate::crc32c;
use crate::format::{
    self, ImageHeader, ImageState, MapEntry, Superblock, Uuid, ENTRY_SIZE, FORMAT_VERSION, HEADER_SIZE,
    IMAGE_DATA_OFFSET, IMAGE_DIRTY, IMAGE_HEADER_OFFSETS, NO_CHECKPOINT, STATE_CLEAN, STATE_OPEN,
};
use crate::index::{Index, IndexStats};
use crate::storage::Storage;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const LINE_SHIFT: u32 = 18;
const LINE: u64 = 1 << LINE_SHIFT;
const BLOCK_SHIFT: u32 = 12;
const MIB: u64 = 1 << 20;

/// The virtual disk's logical block size: all I/O is a multiple of it.
pub const LOGICAL_BLOCK: u64 = 512;

/// Tuning knobs of the engine.
#[derive(Clone, Debug)]
pub struct Options {
    /// Misses are fetched from the NAS in whole aligned units of this many
    /// bytes: a multiple of 4 KiB that divides 256 KiB.
    pub fetch_unit: u32,
    /// Share of the slots for the S3-FIFO small queue, in percent.
    pub small_percent: u32,
    /// Reads of already-read blocks needed to move a line from the small to
    /// the main queue (1 to 3).
    pub promote_min_freq: u8,
    /// Load the saved cache map at start when it is safe to.
    pub warm_start: bool,
    /// Let a cache that holds another volume's data be reused for this one
    /// (its contents are discarded).
    pub allow_rebind: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { fetch_unit: 64 << 10, small_percent: 10, promote_min_freq: 1, warm_start: true, allow_rebind: false }
    }
}

/// What [`Engine::open`] found.
#[derive(Clone, Debug)]
pub struct OpenReport {
    /// The saved cache map was loaded.
    pub warm: bool,
    /// Why the cache starts empty (empty when warm).
    pub cold_reason: String,
    /// Cached lines loaded from the saved map.
    pub lines: u64,
    /// The volume header as written at attach time.
    pub image: ImageHeader,
    pub cache_uuid: Uuid,
    /// The cache that had attached the volume before, if it was another one.
    pub previous_cache: Option<Uuid>,
}

static WARN_SINK: OnceLock<fn(&str)> = OnceLock::new();

/// Sends the engine's warnings (I/O errors it worked around) to `f`. Only
/// the first call has an effect.
pub fn set_warning_sink(f: fn(&str)) {
    let _ = WARN_SINK.set(f);
}

macro_rules! counters {
    ($($(#[$m:meta])* $name:ident),* $(,)?) => {
        #[derive(Default)]
        struct Counters { $($name: AtomicU64,)* }

        /// A snapshot of the engine's counters.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct Stats {
            $($(#[$m])* pub $name: u64,)*
            pub index: IndexStats,
        }

        impl Counters {
            fn snapshot(&self, index: IndexStats) -> Stats {
                Stats { $($name: self.$name.load(Relaxed),)* index }
            }
        }

        impl Stats {
            /// The counters' growth since `earlier`; the index figures are
            /// this snapshot's.
            pub fn since(&self, earlier: &Stats) -> Stats {
                Stats { $($name: self.$name.wrapping_sub(earlier.$name),)* index: self.index }
            }
        }
    };
}

counters! {
    /// Read requests.
    read_ops,
    /// Bytes requested by reads.
    read_bytes,
    /// Time spent in reads, summed over all reads (in flight at once count
    /// once each), in nanoseconds.
    read_ns,
    /// Requested bytes served from the SSD.
    hit_bytes,
    /// Requested bytes that came from the NAS.
    miss_bytes,
    /// Bytes read from the NAS, including whole-unit fetches.
    nas_read_bytes,
    /// Bytes read from the SSD.
    ssd_read_bytes,
    /// SSD read requests, and the time they took in nanoseconds.
    ssd_reads,
    ssd_read_ns,
    /// NAS read requests, and the time they took in nanoseconds.
    nas_reads,
    nas_read_ns,
    /// Bytes written to the SSD by fills.
    fill_bytes,
    /// Fills thrown away because a write to their line raced them.
    fills_dropped,
    /// Reads that waited for another read's fill.
    waits,
    write_ops,
    write_bytes,
    /// Time spent in writes, summed, in nanoseconds.
    write_ns,
    /// Writes not aligned to the NAS sector size (read-modify-write).
    rmw_ops,
    unmap_ops,
    flush_ops,
    ssd_read_errors,
    ssd_write_errors,
    trim_errors,
    warnings,
}

/// Blocks of `line` that overlap the byte range `[start, end)`.
fn block_mask(line: u64, start: u64, end: u64) -> u64 {
    let base = line << LINE_SHIFT;
    let s = start.max(base);
    let e = end.min(base + LINE);
    if s >= e {
        return 0;
    }
    bits((s - base) >> BLOCK_SHIFT, (e - base).div_ceil(1 << BLOCK_SHIFT))
}

/// Bits `[b0, b1)` set.
fn bits(b0: u64, b1: u64) -> u64 {
    debug_assert!(b0 <= b1 && b1 <= 64);
    if b0 >= b1 {
        return 0;
    }
    let hi = if b1 >= 64 { u64::MAX } else { (1u64 << b1) - 1 };
    hi & !((1u64 << b0) - 1)
}

/// Widens a block mask to whole fetch units of `unit` blocks.
fn expand(mask: u64, unit: u32) -> u64 {
    let u = bits(0, unit as u64);
    let mut out = 0;
    let mut i = 0;
    while i < 64 {
        if mask & (u << i) != 0 {
            out |= u << i;
        }
        i += unit;
    }
    out
}

/// The runs of set bits of a mask, as `(first, end)` pairs.
fn runs(mut mask: u64) -> impl Iterator<Item = (u64, u64)> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let s = mask.trailing_zeros() as u64;
        let len = ((!(mask >> s)).trailing_zeros() as u64).min(64 - s);
        let e = s + len;
        mask &= !bits(s, e);
        Some((s, e))
    })
}

fn nanos(since: Instant) -> u64 {
    since.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// What one read does with one line.
struct PlanLine {
    line: u64,
    /// The slot this read pinned, if any.
    slot: Option<u32>,
    /// Blocks the request covers.
    need: u64,
    /// Needed blocks found valid on the SSD.
    hits: u64,
    /// Blocks read from the NAS (whole fetch units).
    fetch: u64,
    /// Fetched blocks this read writes to the SSD.
    fill: u64,
    /// The line's write generation when the fill was claimed.
    gen: u64,
}

/// What happened to each plan line's data.
struct Moved {
    /// Fill blocks written to the SSD.
    filled: Vec<u64>,
    /// Hit blocks whose SSD read failed.
    failed: Vec<u64>,
}

enum Order<'a> {
    Shared(#[allow(dead_code)] RwLockReadGuard<'a, ()>),
    Exclusive(#[allow(dead_code)] RwLockWriteGuard<'a, ()>),
}

/// An SSD read cache in front of a NAS volume.
pub struct Engine {
    nas: Arc<dyn Storage>,
    ssd: Arc<dyn Storage>,
    nas_base: u64,
    nas_sector: u64,
    virtual_size: u64,
    ssd_data: u64,
    unit_blocks: u32,
    image: ImageHeader,
    sb: Mutex<Superblock>,
    index: Mutex<Index>,
    filled: Condvar,
    /// Writes that read-modify-write NAS sectors run alone.
    order: RwLock<()>,
    /// Held shared by every request; `close` takes it exclusively.
    gate: RwLock<bool>,
    bufs: BufPool,
    st: Counters,
}

impl Engine {
    /// Attaches a formatted NAS volume and a cache device. Loads the saved
    /// cache map when the cache was closed cleanly and the volume was not
    /// attached anywhere else since.
    pub fn open(nas: Arc<dyn Storage>, ssd: Arc<dyn Storage>, opts: Options) -> io::Result<(Engine, OpenReport)> {
        let nas_sector = nas.sector_size() as u64;
        if !nas_sector.is_power_of_two() || !(512..=4096).contains(&nas_sector) {
            return Err(invalid(format!("NAS sector size {nas_sector} is not supported")));
        }
        let unit = opts.fetch_unit as u64;
        if unit % 4096 != 0 || unit == 0 || LINE % unit != 0 {
            return Err(invalid("the fetch unit must be a multiple of 4 KiB that divides 256 KiB"));
        }
        if !(1..=50).contains(&opts.small_percent) {
            return Err(invalid("the small queue share must be 1 to 50 percent"));
        }
        if ssd.sector_size() as u64 > 4096 {
            return Err(invalid("the cache device's sectors are larger than 4 KiB"));
        }

        let image = match format::read_image(&*nas)? {
            ImageState::Blank => return Err(invalid("the NAS volume is blank; format it first")),
            ImageState::Formatted { header, .. } => header,
        };
        let fits = image.data_offset.checked_add(image.virtual_size).is_some_and(|e| e <= nas.size());
        if image.logical_block as u64 != LOGICAL_BLOCK
            || image.data_offset % LINE != 0
            || image.data_offset < IMAGE_HEADER_OFFSETS[1] + HEADER_SIZE as u64
            || image.virtual_size == 0
            || image.virtual_size % LINE != 0
            || !fits
        {
            return Err(invalid(format!("the volume header does not fit this {} byte volume: {image:?}", nas.size())));
        }
        if image.flags & IMAGE_DIRTY != 0 {
            return Err(invalid(format!(
                "cache {} still holds data for this volume that has not reached the NAS; attach that cache",
                image.cache_uuid
            )));
        }

        let mut sb = format::read_superblock(&*ssd)?;
        sb.layout.validate(ssd.size())?;
        if !sb.image_uuid.is_nil() && sb.image_uuid != image.image_uuid && !opts.allow_rebind {
            return Err(invalid(format!(
                "this cache holds data of volume {}, not {}; create the cache again to reuse it",
                sb.image_uuid, image.image_uuid
            )));
        }
        let previous_cache =
            (!image.cache_uuid.is_nil() && image.cache_uuid != sb.cache_uuid).then_some(image.cache_uuid);

        let lines = image.virtual_size / LINE;
        let new_index = || Index::new(sb.layout.slots as u32, opts.small_percent, opts.promote_min_freq);
        let mut index = new_index();
        let cold_reason = if !opts.warm_start {
            "warm start is turned off".to_string()
        } else if sb.image_uuid != image.image_uuid {
            "the cache held no data of this volume".to_string()
        } else if sb.state != STATE_CLEAN {
            "the cache was not closed cleanly".to_string()
        } else if sb.image_generation != image.generation {
            "the volume was attached elsewhere since the cache was closed".to_string()
        } else if sb.checkpoint_copy == NO_CHECKPOINT {
            "no cache map was saved".to_string()
        } else {
            match load_checkpoint(&*ssd, &sb) {
                Ok(entries) => match index.import(&entries, lines) {
                    Ok(()) => String::new(),
                    Err(e) => {
                        index = new_index();
                        format!("the saved cache map is invalid: {e}")
                    }
                },
                Err(e) => format!("cannot read the saved cache map: {e}"),
            }
        };
        let warm = cold_reason.is_empty();
        let loaded = index.stats().used;

        // Claim the volume. The new generation tells any other cache that
        // its copy of the volume may be stale.
        let mut img = image;
        img.generation += 1;
        img.cache_uuid = sb.cache_uuid;
        img.attached = unix_now();
        format::write_image(&*nas, &img)?;
        nas.flush()?;

        // From here until a clean close the saved map is not trusted.
        sb.sequence += 1;
        sb.state = STATE_OPEN;
        sb.image_uuid = img.image_uuid;
        sb.image_generation = img.generation;
        sb.checkpoint_copy = NO_CHECKPOINT;
        sb.checkpoint_entries = 0;
        sb.checkpoint_crc = 0;
        format::write_superblock(&*ssd, &sb)?;
        ssd.flush()?;

        let report = OpenReport {
            warm,
            cold_reason,
            lines: loaded,
            image: img.clone(),
            cache_uuid: sb.cache_uuid,
            previous_cache,
        };
        let engine = Engine {
            nas,
            ssd,
            nas_base: img.data_offset,
            nas_sector,
            virtual_size: img.virtual_size,
            ssd_data: sb.layout.data_offset,
            unit_blocks: (unit >> BLOCK_SHIFT) as u32,
            image: img,
            sb: Mutex::new(sb),
            index: Mutex::new(index),
            filled: Condvar::new(),
            order: RwLock::new(()),
            gate: RwLock::new(false),
            bufs: BufPool::new(64, 16 * MIB as usize),
            st: Counters::default(),
        };
        Ok((engine, report))
    }

    /// Size of the virtual disk in bytes.
    pub fn virtual_size(&self) -> u64 {
        self.virtual_size
    }

    /// The volume header as written when the volume was attached.
    pub fn image(&self) -> &ImageHeader {
        &self.image
    }

    pub fn stats(&self) -> Stats {
        let index = self.lock_index().stats();
        self.st.snapshot(index)
    }

    fn lock_index(&self) -> MutexGuard<'_, Index> {
        self.index.lock().expect("cache index lock poisoned")
    }

    fn enter(&self) -> io::Result<RwLockReadGuard<'_, bool>> {
        let g = self.gate.read().expect("gate lock poisoned");
        if *g {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "the cache engine is closed"));
        }
        Ok(g)
    }

    fn check_io(&self, off: u64, len: u64) -> io::Result<()> {
        if off % LOGICAL_BLOCK != 0 || len % LOGICAL_BLOCK != 0 {
            return Err(invalid(format!("I/O at {off} of {len} bytes is not in whole 512-byte blocks")));
        }
        if off.checked_add(len).map_or(true, |e| e > self.virtual_size) {
            return Err(invalid(format!("I/O at {off} of {len} bytes is beyond the end of the disk")));
        }
        Ok(())
    }

    fn warn(&self, msg: impl FnOnce() -> String) {
        let n = self.st.warnings.fetch_add(1, Relaxed);
        if n < 20 || n % 1000 == 0 {
            if let Some(f) = WARN_SINK.get() {
                f(&msg());
            }
        }
    }

    fn slot_offset(&self, slot: u32, block: u64) -> u64 {
        self.ssd_data + slot as u64 * LINE + (block << BLOCK_SHIFT)
    }

    /// Reads `buf.len()` bytes of the virtual disk at `off`. Both must be
    /// multiples of 512.
    pub fn read(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check_io(off, buf.len() as u64)?;
        let _gate = self.enter()?;
        if buf.is_empty() {
            return Ok(());
        }
        let t0 = Instant::now();
        self.st.read_ops.fetch_add(1, Relaxed);
        self.st.read_bytes.fetch_add(buf.len() as u64, Relaxed);
        let plan = self.plan_read(off, off + buf.len() as u64);
        let mut moved = Moved { filled: vec![0; plan.len()], failed: vec![0; plan.len()] };
        let r =
            self.read_hits(off, buf, &plan, &mut moved).and_then(|()| self.read_misses(off, buf, &plan, &mut moved));
        self.finish_read(&plan, &moved);
        self.st.read_ns.fetch_add(nanos(t0), Relaxed);
        r
    }

    /// Reads the SSD, counting the request and its time.
    fn ssd_read(&self, at: u64, buf: &mut [u8]) -> io::Result<()> {
        let t0 = Instant::now();
        let r = self.ssd.read_at(at, buf);
        self.st.ssd_reads.fetch_add(1, Relaxed);
        self.st.ssd_read_ns.fetch_add(nanos(t0), Relaxed);
        r
    }

    /// Reads the NAS at an offset of the virtual disk (sector-aligned),
    /// counting the request and its time.
    fn nas_read_aligned(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let t0 = Instant::now();
        let r = self.nas.read_at(self.nas_base + off, buf);
        self.st.nas_reads.fetch_add(1, Relaxed);
        self.st.nas_read_ns.fetch_add(nanos(t0), Relaxed);
        r
    }

    /// Decides, under the index lock, where each block of a read comes from:
    /// pins the slots used, allocates slots for misses, and claims the
    /// blocks this read will fill.
    fn plan_read(&self, start: u64, end: u64) -> Vec<PlanLine> {
        let first = start >> LINE_SHIFT;
        let last = (end - 1) >> LINE_SHIFT;
        let mut idx = self.lock_index();
        loop {
            let blocked = (first..=last)
                .any(|line| idx.busy(line).is_some_and(|b| b.filling & block_mask(line, start, end) != 0));
            if !blocked {
                break;
            }
            self.st.waits.fetch_add(1, Relaxed);
            idx = self.filled.wait(idx).expect("cache index lock poisoned");
        }
        let mut plan = Vec::with_capacity((last - first + 1) as usize);
        for line in first..=last {
            let need = block_mask(line, start, end);
            let mut slot = idx.lookup(line);
            let valid = slot.map_or(0, |s| idx.slot(s).valid);
            let hits = need & valid;
            let (mut fetch, mut fill, mut gen) = (0, 0, 0);
            if need & !valid != 0 {
                fetch = expand(need & !valid, self.unit_blocks);
                if slot.is_none() {
                    slot = idx.allocate(line);
                }
                if slot.is_some() {
                    let b = idx.busy_mut(line);
                    fill = fetch & !valid & !b.filling;
                    debug_assert!(fill & need == need & !valid);
                    b.fills += 1;
                    b.filling |= fill;
                    gen = b.gen;
                }
            }
            if let Some(s) = slot {
                idx.pin(s);
                if hits != 0 {
                    idx.touch(s, hits);
                }
            }
            plan.push(PlanLine { line, slot, need, hits, fetch, fill, gen });
        }
        plan
    }

    /// Copies the blocks found in the cache from the SSD. Blocks the SSD
    /// fails to read come from the NAS instead.
    fn read_hits(&self, start: u64, buf: &mut [u8], plan: &[PlanLine], moved: &mut Moved) -> io::Result<()> {
        let end = start + buf.len() as u64;
        for (i, pl) in plan.iter().enumerate() {
            let Some(slot) = pl.slot else { continue };
            let base = pl.line << LINE_SHIFT;
            for (b0, b1) in runs(pl.hits) {
                let (vs, ve) = (base + (b0 << BLOCK_SHIFT), base + (b1 << BLOCK_SHIFT));
                let (cs, ce) = (vs.max(start), ve.min(end));
                let dst = &mut buf[(cs - start) as usize..(ce - start) as usize];
                let at = self.slot_offset(slot, b0);
                let r = if (cs, ce) == (vs, ve) {
                    self.ssd_read(at, dst)
                } else {
                    let mut t = self.bufs.get((ve - vs) as usize);
                    self.ssd_read(at, &mut t).map(|()| dst.copy_from_slice(&t[(cs - vs) as usize..(ce - vs) as usize]))
                };
                match r {
                    Ok(()) => {
                        self.st.ssd_read_bytes.fetch_add(ve - vs, Relaxed);
                        self.st.hit_bytes.fetch_add(ce - cs, Relaxed);
                    }
                    Err(e) => {
                        self.st.ssd_read_errors.fetch_add(1, Relaxed);
                        self.warn(|| {
                            format!("cache read of {} bytes at {at} failed, reading the NAS instead: {e}", ve - vs)
                        });
                        moved.failed[i] |= bits(b0, b1);
                        self.nas_read(cs, dst)?;
                        self.st.miss_bytes.fetch_add(ce - cs, Relaxed);
                    }
                }
            }
        }
        Ok(())
    }

    /// Fetches the missing units from the NAS in as few reads as possible,
    /// copies what the request needs, and writes the claimed blocks to the
    /// SSD.
    fn read_misses(&self, start: u64, buf: &mut [u8], plan: &[PlanLine], moved: &mut Moved) -> io::Result<()> {
        let end = start + buf.len() as u64;
        let mut fetches: Vec<(u64, u64)> = Vec::new();
        for pl in plan {
            let base = pl.line << LINE_SHIFT;
            for (b0, b1) in runs(pl.fetch) {
                let (s, e) = (base + (b0 << BLOCK_SHIFT), base + (b1 << BLOCK_SHIFT));
                match fetches.last_mut() {
                    Some(last) if last.1 == s => last.1 = e,
                    _ => fetches.push((s, e)),
                }
            }
        }
        for (rs, re) in fetches {
            let mut t = self.bufs.get((re - rs) as usize);
            self.nas_read_aligned(rs, &mut t)?;
            self.st.nas_read_bytes.fetch_add(re - rs, Relaxed);
            for (i, pl) in plan.iter().enumerate() {
                let in_run = block_mask(pl.line, rs, re);
                if in_run == 0 {
                    continue;
                }
                let base = pl.line << LINE_SHIFT;
                for (b0, b1) in runs(pl.need & !pl.hits & in_run) {
                    let (vs, ve) = (base + (b0 << BLOCK_SHIFT), base + (b1 << BLOCK_SHIFT));
                    let (cs, ce) = (vs.max(start), ve.min(end));
                    buf[(cs - start) as usize..(ce - start) as usize]
                        .copy_from_slice(&t[(cs - rs) as usize..(ce - rs) as usize]);
                    self.st.miss_bytes.fetch_add(ce - cs, Relaxed);
                }
                let Some(slot) = pl.slot else { continue };
                for (b0, b1) in runs(pl.fill & in_run) {
                    let (vs, ve) = (base + (b0 << BLOCK_SHIFT), base + (b1 << BLOCK_SHIFT));
                    let at = self.slot_offset(slot, b0);
                    match self.ssd.write_at(at, &t[(vs - rs) as usize..(ve - rs) as usize]) {
                        Ok(()) => {
                            moved.filled[i] |= bits(b0, b1);
                            self.st.fill_bytes.fetch_add(ve - vs, Relaxed);
                        }
                        Err(e) => {
                            self.st.ssd_write_errors.fetch_add(1, Relaxed);
                            self.warn(|| format!("cache write of {} bytes at {at} failed: {e}", ve - vs));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Publishes the fills that are still current, releases the claims and
    /// pins, and wakes reads waiting for these fills.
    fn finish_read(&self, plan: &[PlanLine], moved: &Moved) {
        let mut idx = self.lock_index();
        let mut wake = false;
        for (i, pl) in plan.iter().enumerate() {
            let Some(s) = pl.slot else { continue };
            if pl.fill != 0 {
                let b = idx.busy_mut(pl.line);
                b.filling &= !pl.fill;
                b.fills -= 1;
                let current = b.writes == 0 && b.gen == pl.gen;
                idx.busy_done(pl.line);
                wake = true;
                if current {
                    idx.add_valid(s, moved.filled[i], pl.need);
                } else if moved.filled[i] != 0 {
                    self.st.fills_dropped.fetch_add(1, Relaxed);
                }
            }
            if moved.failed[i] != 0 {
                idx.drop_blocks(s, moved.failed[i]);
            }
            idx.unpin(s);
        }
        drop(idx);
        if wake {
            self.filled.notify_all();
        }
    }

    /// Reads from the NAS at any 512-byte alignment.
    fn nas_read(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let s = self.nas_sector;
        let end = off + buf.len() as u64;
        let (a0, a1) = (off / s * s, end.div_ceil(s) * s);
        if (a0, a1) == (off, end) {
            return self.nas_read_aligned(off, buf);
        }
        let mut t = self.bufs.get((a1 - a0) as usize);
        self.nas_read_aligned(a0, &mut t)?;
        buf.copy_from_slice(&t[(off - a0) as usize..(end - a0) as usize]);
        Ok(())
    }

    /// Writes to the NAS at any 512-byte alignment, reading and merging the
    /// partial sectors at the ends.
    fn nas_write(&self, off: u64, data: &[u8]) -> io::Result<()> {
        let s = self.nas_sector;
        let end = off + data.len() as u64;
        let (a0, a1) = (off / s * s, end.div_ceil(s) * s);
        if (a0, a1) == (off, end) {
            return self.nas.write_at(self.nas_base + off, data);
        }
        let mut t = self.bufs.get((a1 - a0) as usize);
        let head = a0 != off;
        if head {
            self.nas.read_at(self.nas_base + a0, &mut t[..s as usize])?;
        }
        if a1 != end && !(head && a1 - s == a0) {
            let at = (a1 - s - a0) as usize;
            self.nas.read_at(self.nas_base + a1 - s, &mut t[at..])?;
        }
        t[(off - a0) as usize..(end - a0) as usize].copy_from_slice(data);
        self.nas.write_at(self.nas_base + a0, &t)
    }

    /// Registers a write on its lines and drops their cached blocks.
    fn begin_write(&self, start: u64, end: u64) {
        let mut idx = self.lock_index();
        for line in start >> LINE_SHIFT..=(end - 1) >> LINE_SHIFT {
            let b = idx.busy_mut(line);
            b.writes += 1;
            b.gen += 1;
            idx.invalidate(line, block_mask(line, start, end));
        }
    }

    fn end_write(&self, start: u64, end: u64) {
        let mut idx = self.lock_index();
        for line in start >> LINE_SHIFT..=(end - 1) >> LINE_SHIFT {
            let b = idx.busy_mut(line);
            b.writes -= 1;
            b.gen += 1;
            idx.busy_done(line);
        }
    }

    /// Writes `data` to the virtual disk at `off`, straight through to the
    /// NAS. With `fua` the data is durable on the NAS on return.
    pub fn write(&self, off: u64, data: &[u8], fua: bool) -> io::Result<()> {
        self.check_io(off, data.len() as u64)?;
        let _gate = self.enter()?;
        let t0 = Instant::now();
        if !data.is_empty() {
            self.st.write_ops.fetch_add(1, Relaxed);
            self.st.write_bytes.fetch_add(data.len() as u64, Relaxed);
            let end = off + data.len() as u64;
            let _order = if off % self.nas_sector == 0 && end % self.nas_sector == 0 {
                Order::Shared(self.order.read().expect("order lock poisoned"))
            } else {
                self.st.rmw_ops.fetch_add(1, Relaxed);
                Order::Exclusive(self.order.write().expect("order lock poisoned"))
            };
            self.begin_write(off, end);
            let r = self.nas_write(off, data);
            self.end_write(off, end);
            r?;
        }
        if fua {
            self.nas.flush()?;
        }
        self.st.write_ns.fetch_add(nanos(t0), Relaxed);
        Ok(())
    }

    /// Makes every completed write durable on the NAS.
    pub fn flush(&self) -> io::Result<()> {
        let _gate = self.enter()?;
        self.st.flush_ops.fetch_add(1, Relaxed);
        self.nas.flush()
    }

    /// Deallocates a range (TRIM). Cached copies are dropped and the whole
    /// NAS sectors inside the range are trimmed; afterwards the range reads
    /// as zeros or as its old contents.
    pub fn unmap(&self, off: u64, len: u64) -> io::Result<()> {
        self.check_io(off, len)?;
        let _gate = self.enter()?;
        if len == 0 {
            return Ok(());
        }
        self.st.unmap_ops.fetch_add(1, Relaxed);
        let end = off + len;
        let _order = self.order.read().expect("order lock poisoned");
        self.begin_write(off, end);
        let s = self.nas_sector;
        let (a0, a1) = (off.div_ceil(s) * s, end / s * s);
        let r = if a1 > a0 { self.nas.trim(self.nas_base + a0, a1 - a0) } else { Ok(()) };
        self.end_write(off, end);
        if let Err(e) = r {
            self.st.trim_errors.fetch_add(1, Relaxed);
            self.warn(|| format!("NAS trim of {} bytes at {} failed: {e}", a1 - a0, a0));
        }
        Ok(())
    }

    /// Waits for requests in flight, flushes the NAS, and saves the cache
    /// map so the next start is warm. Later requests fail.
    pub fn close(&self) -> io::Result<()> {
        let mut closed = self.gate.write().expect("gate lock poisoned");
        if *closed {
            return Ok(());
        }
        *closed = true;
        let nas_flushed = self.nas.flush();
        let entries = {
            let idx = self.lock_index();
            debug_assert!(idx.idle());
            idx.export()
        };
        let mut sb = self.sb.lock().expect("superblock lock poisoned");
        // The cached data must be durable before the map that describes it.
        self.ssd.flush()?;
        let sequence = sb.sequence + 1;
        let copy = (sequence % 2) as u32;
        let crc = save_checkpoint(&*self.ssd, &sb, copy, sequence, &entries)?;
        self.ssd.flush()?;
        sb.sequence = sequence;
        sb.state = STATE_CLEAN;
        sb.checkpoint_copy = copy;
        sb.checkpoint_entries = entries.len() as u64;
        sb.checkpoint_crc = crc;
        sb.closed = unix_now();
        format::write_superblock(&*self.ssd, &sb)?;
        self.ssd.flush()?;
        nas_flushed
    }
}

const CHECKPOINT_CHUNK: usize = 4 << 20;

/// Writes a cache map into checkpoint area `copy`; returns its CRC.
fn save_checkpoint(
    ssd: &dyn Storage,
    sb: &Superblock,
    copy: u32,
    sequence: u64,
    entries: &[MapEntry],
) -> io::Result<u32> {
    let area = sb.layout.checkpoint_offsets[copy as usize];
    if HEADER_SIZE as u64 + (entries.len() * ENTRY_SIZE) as u64 > sb.layout.checkpoint_size {
        return Err(io::Error::other("the cache map does not fit its area"));
    }
    let mut crc = 0u32;
    let mut buf = AlignedBuf::with_capacity(CHECKPOINT_CHUNK);
    let mut at = area + HEADER_SIZE as u64;
    for chunk in entries.chunks(CHECKPOINT_CHUNK / ENTRY_SIZE) {
        let len = chunk.len() * ENTRY_SIZE;
        buf.resize_zeroed(len.next_multiple_of(4096));
        for (e, b) in chunk.iter().zip(buf.chunks_exact_mut(ENTRY_SIZE)) {
            e.encode(b);
        }
        buf[len..].fill(0);
        crc = crc32c::update(crc, &buf[..len]);
        ssd.write_at(at, &buf)?;
        at += buf.len() as u64;
    }
    let mut header = AlignedBuf::zeroed(HEADER_SIZE);
    header.copy_from_slice(&format::checkpoint_header(sequence, entries.len() as u64, crc));
    ssd.write_at(area, &header)?;
    Ok(crc)
}

/// Reads the cache map the superblock points to and checks it.
fn load_checkpoint(ssd: &dyn Storage, sb: &Superblock) -> io::Result<Vec<MapEntry>> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
    let copy = sb.checkpoint_copy as usize;
    if copy > 1 {
        return Err(bad("no such checkpoint area"));
    }
    let area = sb.layout.checkpoint_offsets[copy];
    let mut header = AlignedBuf::zeroed(HEADER_SIZE);
    ssd.read_at(area, &mut header)?;
    let (sequence, n, crc) = format::parse_checkpoint_header(&header)?;
    if sequence != sb.sequence || n != sb.checkpoint_entries || crc != sb.checkpoint_crc {
        return Err(bad("the saved cache map does not match the superblock"));
    }
    let total = n.checked_mul(ENTRY_SIZE as u64).ok_or_else(|| bad("entry count overflows"))?;
    if HEADER_SIZE as u64 + total > sb.layout.checkpoint_size {
        return Err(bad("the saved cache map is larger than its area"));
    }
    let mut entries = Vec::with_capacity(n as usize);
    let mut c = 0u32;
    let mut buf = AlignedBuf::with_capacity(CHECKPOINT_CHUNK);
    let mut at = area + HEADER_SIZE as u64;
    let mut left = total as usize;
    while left > 0 {
        let len = left.min(CHECKPOINT_CHUNK);
        buf.set_len(len.next_multiple_of(4096));
        ssd.read_at(at, &mut buf)?;
        c = crc32c::update(c, &buf[..len]);
        entries.extend(buf[..len].chunks_exact(ENTRY_SIZE).map(MapEntry::decode));
        at += buf.len() as u64;
        left -= len;
    }
    if c != crc {
        return Err(bad("the saved cache map's checksum does not match"));
    }
    Ok(entries)
}

/// How to format a NAS volume.
#[derive(Clone, Debug)]
pub struct ImageParams {
    pub image_uuid: Uuid,
    /// Size of the virtual disk; by default as large as the volume allows.
    /// A multiple of 1 MiB.
    pub virtual_size: Option<u64>,
    pub label: String,
    /// Trim the whole volume first, freeing the NAS space it used.
    pub discard: bool,
}

/// Formats a NAS volume: writes a new header and clears the places where
/// partition tables live, so Windows sees a blank disk. Every byte the
/// volume held is lost.
pub fn format_image(nas: &dyn Storage, p: &ImageParams) -> io::Result<ImageHeader> {
    let max = nas.size().saturating_sub(IMAGE_DATA_OFFSET) / MIB * MIB;
    let size = p.virtual_size.unwrap_or(max);
    if size % MIB != 0 || size == 0 || size > max {
        return Err(invalid(format!(
            "the virtual disk must be a multiple of 1 MiB, at most {max} bytes for this volume"
        )));
    }
    if nas.sector_size() as u64 > 4096 {
        return Err(invalid("the NAS volume's sectors are larger than 4 KiB"));
    }
    if p.discard {
        nas.trim(IMAGE_DATA_OFFSET, size)?;
    }
    let zeros = AlignedBuf::zeroed(MIB as usize);
    nas.write_at(0, &zeros)?;
    nas.write_at(IMAGE_DATA_OFFSET, &zeros)?;
    nas.write_at(IMAGE_DATA_OFFSET + size - MIB, &zeros)?;
    let h = ImageHeader {
        version: FORMAT_VERSION,
        flags: 0,
        generation: 1,
        image_uuid: p.image_uuid,
        cache_uuid: Uuid::NIL,
        virtual_size: size,
        data_offset: IMAGE_DATA_OFFSET,
        logical_block: LOGICAL_BLOCK as u32,
        physical_block: 4096,
        created: unix_now(),
        attached: 0,
        label: p.label.clone(),
    };
    let mut block = AlignedBuf::zeroed(HEADER_SIZE);
    block.copy_from_slice(&h.encode());
    for off in IMAGE_HEADER_OFFSETS {
        nas.write_at(off, &block)?;
    }
    nas.flush()?;
    Ok(h)
}

/// Initializes a cache device (a partition or a preallocated file). Any
/// cached data on it is forgotten.
pub fn create_cache(ssd: &dyn Storage, cache_uuid: Uuid) -> io::Result<Superblock> {
    let layout = format::Layout::compute(ssd.size())
        .ok_or_else(|| invalid(format!("a cache device of {} bytes is too small", ssd.size())))?;
    if ssd.sector_size() as u64 > 4096 {
        return Err(invalid("the cache device's sectors are larger than 4 KiB"));
    }
    let sb = Superblock {
        version: FORMAT_VERSION,
        state: STATE_CLEAN,
        sequence: 1,
        cache_uuid,
        image_uuid: Uuid::NIL,
        image_generation: 0,
        layout,
        checkpoint_copy: NO_CHECKPOINT,
        checkpoint_entries: 0,
        checkpoint_crc: 0,
        created: unix_now(),
        closed: 0,
    };
    ssd.write_at(0, &AlignedBuf::zeroed(MIB as usize))?;
    let mut block = AlignedBuf::zeroed(HEADER_SIZE);
    block.copy_from_slice(&sb.encode());
    for off in format::SUPERBLOCK_OFFSETS {
        ssd.write_at(off, &block)?;
    }
    ssd.flush()?;
    Ok(sb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_helpers() {
        assert_eq!(bits(0, 64), u64::MAX);
        assert_eq!(bits(0, 1), 1);
        assert_eq!(bits(63, 64), 1 << 63);
        assert_eq!(bits(3, 3), 0);
        assert_eq!(block_mask(0, 0, LINE), u64::MAX);
        assert_eq!(block_mask(1, 0, LINE), 0);
        assert_eq!(block_mask(0, 512, 1024), 1);
        assert_eq!(block_mask(0, 4096 - 512, 4096 + 512), 0b11);
        assert_eq!(block_mask(2, 2 * LINE + 8192, 3 * LINE + 4096), bits(2, 64));
        assert_eq!(expand(1 << 17, 16), bits(16, 32));
        assert_eq!(expand((1 << 3) | (1 << 63), 16), bits(0, 16) | bits(48, 64));
        assert_eq!(expand(0, 16), 0);
        assert_eq!(expand(1 << 5, 64), u64::MAX);
        let r: Vec<_> = runs(0b1110_0110 | (1 << 63)).collect();
        assert_eq!(r, vec![(1, 3), (5, 8), (63, 64)]);
        assert_eq!(runs(u64::MAX).collect::<Vec<_>>(), vec![(0, 64)]);
        assert_eq!(runs(0).count(), 0);
    }
}
