//! The cache engine.
//!
//! Reads go through the SSD read cache: blocks found there are read from the
//! SSD, the rest are fetched from the NAS in whole aligned units (64 KiB by
//! default, the zvol's block size), returned, and written to the SSD for next
//! time.
//!
//! Without a write log (a write-through cache), writes go straight through
//! to the NAS and drop the cached copies of the blocks they change; the SSD
//! never holds data the NAS lacks, so losing the SSD loses nothing.
//!
//! With a write log (write-back), a write completes once its record is on
//! the SSD, and a flush costs one SSD flush. A background task copies the
//! log to the NAS epoch by epoch. Reads see logged data through the dirty
//! map until the NAS has it durably. See `docs/write-back.md`.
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
use crate::dirty::{DirtyMap, Extent, Src};
use crate::format::{
    self, ImageHeader, ImageState, MapEntry, Superblock, Uuid, ENTRY_SIZE, FORMAT_VERSION, HEADER_SIZE,
    IMAGE_DATA_OFFSET, IMAGE_DIRTY, IMAGE_HEADER_OFFSETS, NO_CHECKPOINT, STATE_CLEAN, STATE_OPEN,
};
use crate::index::{Busy, Index, IndexStats};
use crate::link::{fault_error, Class, Due, Fault, FixedNas, LinkOptions, LinkState, LinkStatus, NasDevice, NasLink};
use crate::log::{self, Entry, Header, Kind, Ring, LOG_ALIGN, MAX_RECORD_DATA, RECORD_HEADER};
use crate::storage::Storage;
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod writeback;
#[cfg(test)]
pub(crate) use writeback::SimAction;
pub use writeback::Step;

const LINE_SHIFT: u32 = 18;
const LINE: u64 = 1 << LINE_SHIFT;
const BLOCK_SHIFT: u32 = 12;
const MIB: u64 = 1 << 20;
/// A cache flush this slow is logged: every write that waits for a flush
/// (a COMMIT, a FUA write) waits that long.
const SLOW_CACHE_FLUSH: Duration = Duration::from_secs(2);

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
    /// (its contents are discarded). Never when its write log still holds
    /// data for the other volume.
    pub allow_rebind: bool,
    /// Write-back: how often writeback flushes the NAS while data flows, to
    /// free log space.
    pub verify_interval: Duration,
    /// Write-back: writeback also flushes the NAS once this much was sent
    /// since the last time (at most a quarter of the log).
    pub verify_bytes: u64,
    /// Write-back: how long writeback waits after its last batch before it
    /// flushes the NAS.
    pub idle_verify: Duration,
    /// Write-back: the shortest time between two SSD flushes that writeback
    /// makes so that logged data becomes durable and can be sent.
    pub writeback_flush_interval: Duration,
    /// Write-back: NAS writes writeback keeps in flight at once.
    pub writeback_parallel: u32,
    /// Write-back: most log bytes writeback reads and sends as one batch.
    pub writeback_batch: u64,
    /// Write-back: data written back is also copied into the read cache, and
    /// becomes valid there once the NAS has it durably.
    pub cache_writes: bool,
    /// How long a request Windows waits for may wait for the NAS before it
    /// fails with "not ready" (Windows retries those). Zero runs NAS
    /// requests on the caller's thread without deadlines (tests).
    pub nas_wait: Duration,
    /// How long one writeback request may take before the NAS counts as
    /// unreachable.
    pub nas_writeback_wait: Duration,
    /// Once the NAS has been unreachable this long, requests that need it
    /// fail at once.
    pub nas_fail_fast: Duration,
    /// Least time between two attempts to reach the NAS while it is down.
    pub nas_probe_interval: Duration,
    /// How often the background thread reads the volume header back to
    /// check that the volume is still the one attached (zero: never).
    pub nas_check_interval: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            fetch_unit: 64 << 10,
            small_percent: 10,
            promote_min_freq: 1,
            warm_start: true,
            allow_rebind: false,
            verify_interval: Duration::from_secs(5),
            verify_bytes: 1 << 30,
            idle_verify: Duration::from_secs(1),
            writeback_flush_interval: Duration::from_millis(10),
            writeback_parallel: 8,
            writeback_batch: 32 << 20,
            cache_writes: true,
            nas_wait: Duration::from_secs(15),
            nas_writeback_wait: Duration::from_secs(60),
            nas_fail_fast: Duration::from_secs(120),
            nas_probe_interval: Duration::from_secs(1),
            nas_check_interval: Duration::from_secs(10),
        }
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
    /// The cache has a write log: writes are written back.
    pub write_back: bool,
    /// Size of the write log.
    pub log_size: u64,
    /// Records found in the write log and not yet verified on the NAS.
    pub log_records: u64,
    /// Bytes of the virtual disk whose newest data is in the log.
    pub log_dirty_bytes: u64,
}

static WARN_SINK: OnceLock<fn(&str)> = OnceLock::new();

/// Sends the engine's warnings (I/O errors it worked around) to `f`. Only
/// the first call has an effect.
pub fn set_warning_sink(f: fn(&str)) {
    let _ = WARN_SINK.set(f);
}

/// Sends a warning to the sink without rate limiting (rare events).
pub(crate) fn warn_now(msg: &str) {
    if let Some(f) = WARN_SINK.get() {
        f(msg);
    }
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
            pub log: LogStats,
        }

        impl Counters {
            fn snapshot(&self, index: IndexStats, log: LogStats) -> Stats {
                Stats { $($name: self.$name.load(Relaxed),)* index, log }
            }
        }

        impl Stats {
            /// The counters' growth since `earlier`; the index and log
            /// figures are this snapshot's.
            pub fn since(&self, earlier: &Stats) -> Stats {
                Stats { $($name: self.$name.wrapping_sub(earlier.$name),)* index: self.index, log: self.log }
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
    /// Write-back: records appended to the log and the data bytes they hold.
    log_records,
    log_bytes,
    /// Write-back: FUA writes.
    log_fua,
    /// Write-back: SSD flushes that made log records durable, and the time
    /// they took in nanoseconds.
    log_flushes,
    log_flush_ns,
    /// Write-back: writes that waited for log space.
    log_waits,
    /// Write-back: writes whose record was on the SSD before an earlier
    /// record was, and that waited for it (writes complete in log order).
    log_order_waits,
    /// Writeback: batches, bytes and NAS writes sent, NAS TRIMs, and NAS
    /// sectors read to merge 512-byte writes.
    wb_batches,
    wb_bytes,
    wb_writes,
    wb_trims,
    wb_rmw_reads,
    /// Writeback: NAS flushes that freed log space, and those of them that
    /// the overlap rule forced.
    wb_verifies,
    wb_overlap_verifies,
    /// Writeback: errors; each restarts writeback from the verified point.
    wb_errors,
    /// Writeback: verifies that found the NAS connection made again (or the
    /// NAS unreachable) since the previous one, so that what was sent in
    /// between was sent again.
    wb_reconnects,
    /// Writeback: time spent in verifies and, of it, in NAS flushes, in
    /// nanoseconds.
    wb_verify_ns,
    wb_flush_ns,
    /// Writeback: NAS writes' time in flight, summed, in nanoseconds (over
    /// the elapsed time: the writes in flight on average).
    wb_send_ns,
    /// Writeback: batches that waited at an epoch boundary for the writes
    /// before it, and batches that waited for a running verify.
    wb_epoch_waits,
    wb_verify_waits,
    /// Writeback: bytes copied into the read cache as they were written
    /// back, and bytes of such copies dropped instead of becoming valid.
    wb_cache_bytes,
    wb_cache_dropped,
}

/// The write log's state (all zero for a write-through cache).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogStats {
    /// Size of the log.
    pub size: u64,
    /// Log bytes in use, from the tail to the head.
    pub used: u64,
    /// Log bytes not yet sent to the NAS.
    pub unsent: u64,
    /// Log bytes sent to the NAS but not yet verified there.
    pub unverified: u64,
    /// Log bytes after `sent` in batches whose NAS writes were queued, some
    /// of which may have reached the NAS.
    pub in_flight: u64,
    /// Ranges of the virtual disk whose newest data is in the log, and the
    /// bytes they cover.
    pub dirty_extents: u64,
    pub dirty_bytes: u64,
    /// The epoch new writes join.
    pub epoch: u64,
    /// Log bytes writeback must send again before the NAS image alone is
    /// known to be consistent (after a restart, or a NAS restart that lost
    /// writes it had acknowledged).
    pub resending: u64,
    /// Log positions: where the next record goes, and how far writeback
    /// has sent.
    pub head: u64,
    pub sent: u64,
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

/// The write log's fixed parameters.
struct LogCfg {
    ring: Ring,
    cache_uuid: Uuid,
    boot: u64,
    /// Largest data part of a record: writes are split into records of at
    /// most this size, so that one always fits in the log.
    max_data: u64,
    /// End of the records found at open: those after it are this boot's.
    recovered_head: u64,
}

/// The write log's moving parts. All positions are LSNs.
#[derive(Default)]
struct LogState {
    /// Where the next record goes.
    head: u64,
    next_seq: u64,
    /// The epoch new records join.
    epoch: u64,
    /// A record joined `epoch` since it began.
    epoch_used: bool,
    /// Records being written to the SSD: start -> end.
    in_flight: BTreeMap<u64, u64>,
    /// Every record before it is written.
    complete: u64,
    /// Every record before it is written and covered by an SSD flush.
    durable: u64,
    /// An SSD flush for the log is in progress.
    flushing: bool,
    /// A record write or SSD flush failed here: nothing at or after it can
    /// become durable.
    broken: Option<u64>,
    /// Every record before it is durable on the NAS; and the sequence number
    /// of the record there.
    verified: u64,
    verified_seq: u64,
    /// Writeback's progress (a copy, for statistics).
    sent: u64,
    /// The NAS may hold data sent from the log up to here, some of it out
    /// of epoch order (a NAS that restarted without an error lost writes
    /// before data sent after them). Writeback sends again from the
    /// verified point; the NAS image alone is consistent again once it has
    /// sent past this point.
    resend_until: u64,
    /// The oldest position still needed: `verified`, or earlier while a read
    /// uses a record before it. Space before it is free.
    tail: u64,
    /// Records reads are using: start -> count.
    pins: BTreeMap<u64, u32>,
    /// `close` has begun: writes waiting for space give up.
    closing: bool,
    /// The writeback thread should exit.
    stop: bool,
}

impl LogState {
    fn advance_complete(&mut self) {
        let first_busy = self.in_flight.keys().next().copied().unwrap_or(self.head);
        self.complete = first_busy.min(self.broken.unwrap_or(u64::MAX));
    }

    /// Moves the tail up to the verified point, as far as pinned records
    /// allow. True if it moved.
    fn update_tail(&mut self) -> bool {
        let t = self.pins.keys().next().map_or(self.verified, |&p| p.min(self.verified));
        if t > self.tail {
            self.tail = t;
            true
        } else {
            false
        }
    }
}

/// Everything the engine lock guards.
struct State {
    index: Index,
    dirty: DirtyMap,
    log: LogState,
    wb: writeback::Writeback,
}

/// An SSD cache in front of a NAS volume.
pub struct Engine {
    link: NasLink,
    ssd: Arc<dyn Storage>,
    nas_base: u64,
    nas_sector: u64,
    virtual_size: u64,
    ssd_data: u64,
    unit_blocks: u32,
    image: ImageHeader,
    sb: Mutex<Superblock>,
    state: Mutex<State>,
    /// A fill finished.
    filled: Condvar,
    /// Log space was freed, or `close` began.
    space: Condvar,
    /// Log records completed, an SSD flush finished, or writeback should
    /// look for work.
    progress: Condvar,
    /// Writes that read-modify-write NAS sectors run alone.
    order: RwLock<()>,
    /// Held shared by every request; `close` takes it exclusively.
    gate: RwLock<bool>,
    bufs: BufPool,
    st: Counters,
    /// The write log; `None` for a write-through cache.
    wlog: Option<LogCfg>,
    /// Writeback's threads.
    wb_threads: Mutex<Vec<JoinHandle<()>>>,
    /// Held by whoever decides what writeback does next: its driver
    /// thread, or a caller running it inline (drain, close).
    wb_exec: Mutex<()>,
    /// Writeback's senders and verify thread wait here for work.
    wb_work: Condvar,
    /// Buffers of batches read from the log.
    wb_bufs: BufPool,
    /// Foreground NAS reads in progress: writeback holds back while there
    /// are some.
    nas_readers: AtomicU64,
    opts: Options,
}

fn closed_error() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "the cache engine is closed")
}

fn broken_error() -> io::Error {
    fault_error(Fault::CacheDevice, "the write log is unusable after a cache device error")
}

/// A cache device error, which the initiator sees as a hardware failure.
fn cache_error(what: &str, e: io::Error) -> io::Error {
    if crate::link::fault_of(&e).is_some() {
        return e;
    }
    fault_error(Fault::CacheDevice, format!("{what}: {e}"))
}

/// Why the volume looks older than this cache's record of it, if it does:
/// its generation went back, or (write-back, attached here) its marker is
/// behind the cache's verified point. Headers written before the marker
/// existed (sequence 0) are only checked by generation.
fn older_than_cache(image: &ImageHeader, sb: &Superblock, bound_here: bool) -> Option<String> {
    if sb.image_uuid != image.image_uuid {
        return None;
    }
    if image.generation < sb.image_generation {
        return Some(format!(
            "its generation is {}, but this cache attached generation {}",
            image.generation, sb.image_generation
        ));
    }
    let write_back = sb.layout.log_size > 0;
    if write_back && bound_here && image.sequence > 0 && image.marker < sb.log_tail {
        return Some(format!(
            "its header says it holds the write log up to position {}, but this cache verified it up to {}",
            image.marker, sb.log_tail
        ));
    }
    None
}

/// Registers a write on its lines and drops their cached blocks, so that
/// fills racing it are not published.
fn begin_write(idx: &mut Index, start: u64, end: u64) {
    for line in start >> LINE_SHIFT..=(end - 1) >> LINE_SHIFT {
        let b = idx.busy_mut(line);
        b.writes += 1;
        b.gen += 1;
        idx.invalidate(line, block_mask(line, start, end));
    }
}

fn end_write(idx: &mut Index, start: u64, end: u64) {
    for line in start >> LINE_SHIFT..=(end - 1) >> LINE_SHIFT {
        let b: &mut Busy = idx.busy_mut(line);
        b.writes -= 1;
        b.gen += 1;
        idx.busy_done(line);
    }
}

/// Blocks of `line` fully inside dirty extents, and blocks touched by them.
fn dirty_masks(line: u64, dirty: &[Extent]) -> (u64, u64) {
    let base = line << LINE_SHIFT;
    let (mut full, mut any) = (0, 0);
    for e in dirty {
        if e.end <= base || e.start >= base + LINE {
            continue;
        }
        any |= block_mask(line, e.start, e.end);
        let s = e.start.max(base) - base;
        let t = e.end.min(base + LINE) - base;
        let (b0, b1) = (s.div_ceil(1 << BLOCK_SHIFT), t >> BLOCK_SHIFT);
        if b0 < b1 {
            full |= bits(b0, b1);
        }
    }
    (full, any)
}

impl Engine {
    /// Attaches a formatted NAS volume and a cache device. Loads the saved
    /// cache map when the cache was closed cleanly and the volume was not
    /// attached anywhere else since. With a write log, replays it: data not
    /// yet verified on the NAS is served from the log and written back.
    ///
    /// Writeback runs only once [`Engine::start_writeback`] is called (or
    /// when the caller drives [`Engine::writeback_step`]).
    pub fn open(nas: Arc<dyn Storage>, ssd: Arc<dyn Storage>, opts: Options) -> io::Result<(Engine, OpenReport)> {
        Engine::open_device(Arc::new(FixedNas(nas)), ssd, opts)
    }

    /// Like [`Engine::open`], for a NAS volume that can go away and come
    /// back: when its handle fails, the engine opens it again through
    /// `device`.
    pub fn open_device(
        device: Arc<dyn NasDevice>,
        ssd: Arc<dyn Storage>,
        opts: Options,
    ) -> io::Result<(Engine, OpenReport)> {
        let nas = device.open()?;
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

        let probe = nas.clone();
        let read = crate::link::with_deadline(opts.nas_wait, move || format::read_image(&*probe))
            .ok_or_else(|| fault_error(Fault::NasWaiting, "the NAS did not answer when its volume header was read"))?;
        let (image, image_copy) = match read? {
            ImageState::Blank => return Err(invalid("the NAS volume is blank; format it first")),
            ImageState::Formatted { header, copy } => (header, copy),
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

        let mut sb = format::read_superblock(&*ssd)?;
        sb.layout.validate(ssd.size())?;
        let write_back = sb.layout.log_size > 0;
        let bound_here = image.cache_uuid == sb.cache_uuid && sb.image_uuid == image.image_uuid;
        if image.flags & IMAGE_DIRTY != 0 && !(write_back && bound_here) {
            return Err(invalid(format!(
                "cache {} still holds data for this volume that has not reached the NAS; attach that cache (if it \
                 is lost, nasdisk image-release --force unties the volume from it)",
                image.cache_uuid
            )));
        }
        if !sb.image_uuid.is_nil() && sb.image_uuid != image.image_uuid && !opts.allow_rebind {
            return Err(invalid(format!(
                "this cache holds data of volume {}, not {}; create the cache again to reuse it",
                sb.image_uuid, image.image_uuid
            )));
        }
        let previous_cache =
            (!image.cache_uuid.is_nil() && image.cache_uuid != sb.cache_uuid).then_some(image.cache_uuid);

        // Replay the write log: rebuild the dirty map from every intact
        // record after the verified point.
        let ring = Ring { offset: sb.layout.log_offset, size: sb.layout.log_size };
        let boot = sb.boot + 1;
        let mut dirty = DirtyMap::new();
        let mut logst = LogState::default();
        let mut log_records = 0;
        if write_back {
            let tail = log::Tail { lsn: sb.log_tail, seq: sb.log_tail_seq, boot: sb.log_tail_boot };
            let scan = log::scan(&*ssd, ring, sb.cache_uuid, tail, boot, |h| {
                for (e, pos) in h.placed() {
                    let src = if e.kind == Kind::Write { Src::Log { pos } } else { Src::Zero };
                    dirty.insert(e.off, e.off + e.len, h.lsn, src);
                }
            })?;
            if scan.records > 0 && sb.image_uuid != image.image_uuid {
                return Err(invalid(format!(
                    "this cache's write log holds data of volume {} that has not reached it; attach that volume",
                    sb.image_uuid
                )));
            }
            if let (Some(why), true) = (older_than_cache(&image, &sb, bound_here), scan.records > 0) {
                return Err(invalid(format!(
                    "the NAS volume is older than this cache's record of it ({why}): it was rolled back to a \
                     snapshot or restored. The {} records in the write log cannot be written back over it. Either \
                     keep the volume as it is and drop what the cache holds for it (nasdisk cache-discard), or roll \
                     the zvol forward to its newest snapshot and start again",
                    scan.records
                )));
            }
            if scan.records > 0 && image.flags & IMAGE_DIRTY == 0 {
                // Only a close with an empty log releases the volume, so it
                // was released by something else: the log may be older than
                // what the volume holds now.
                return Err(invalid(format!(
                    "this cache's write log holds {} records for the volume, but the volume was released since; \
                     they are not replayed over what it holds now (nasdisk cache-discard drops them)",
                    scan.records
                )));
            }
            if sb.state == STATE_CLEAN && scan.head < sb.log_head {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "the write log is damaged: it was closed with records up to {} but they end at {} ({})",
                        sb.log_head, scan.head, scan.reason
                    ),
                ));
            }
            if dirty.extents().any(|e| e.end > image.virtual_size) {
                return Err(invalid("the write log holds data beyond the end of the volume"));
            }
            log_records = scan.records;
            logst = LogState {
                head: scan.head,
                next_seq: scan.next_seq,
                epoch: sb.log_epoch.max(scan.last_epoch.map_or(0, |e| e + 1)),
                complete: scan.head,
                durable: scan.head,
                verified: sb.log_tail,
                verified_seq: sb.log_tail_seq,
                sent: sb.log_tail,
                resend_until: scan.head,
                tail: sb.log_tail,
                ..LogState::default()
            };
            if scan.records > 0 {
                // A record found after a process crash may still sit in the
                // SSD's volatile cache; it must be durable before records
                // are written after it.
                ssd.flush()?;
            }
        }

        let lines = image.virtual_size / LINE;
        let new_index = || Index::new(sb.layout.slots as u32, opts.small_percent, opts.promote_min_freq);
        let mut index = new_index();
        let older = older_than_cache(&image, &sb, bound_here);
        let cold_reason = if !opts.warm_start {
            "warm start is turned off".to_string()
        } else if sb.image_uuid != image.image_uuid {
            "the cache held no data of this volume".to_string()
        } else if let Some(why) = older {
            format!("the volume is older than this cache's record of it ({why}); was it rolled back or restored?")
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
        // its copy of the volume may be stale; the dirty flag keeps every
        // other cache away while this one may hold data the NAS lacks. The
        // marker is the verified point, which the volume (as accepted
        // above) holds.
        let link_opts = LinkOptions {
            wait: opts.nas_wait,
            writeback_wait: opts.nas_writeback_wait,
            fail_fast: opts.nas_fail_fast,
            probe_interval: opts.nas_probe_interval,
            check_interval: opts.nas_check_interval,
            write_back,
        };
        let link = NasLink::new(device, nas, image, image_copy, link_opts);
        let (cache_uuid, log_tail) = (sb.cache_uuid, sb.log_tail);
        let due = link.due_flush(Class::Foreground);
        let img = link.write_header(
            |h| {
                h.generation += 1;
                h.cache_uuid = cache_uuid;
                h.attached = unix_now();
                h.marker = if write_back { log_tail } else { 0 };
                if write_back {
                    h.flags |= IMAGE_DIRTY;
                }
            },
            due,
        )?;
        link.flush(due)?;
        link.header_durable(img.sequence);

        // From here until a clean close the saved map is not trusted.
        sb.sequence += 1;
        sb.state = STATE_OPEN;
        sb.image_uuid = img.image_uuid;
        sb.image_generation = img.generation;
        sb.checkpoint_copy = NO_CHECKPOINT;
        sb.checkpoint_entries = 0;
        sb.checkpoint_crc = 0;
        sb.boot = boot;
        sb.log_head = 0;
        format::write_superblock(&*ssd, &sb)?;
        ssd.flush()?;

        let report = OpenReport {
            warm,
            cold_reason,
            lines: loaded,
            image: img.clone(),
            cache_uuid: sb.cache_uuid,
            previous_cache,
            write_back,
            log_size: ring.size,
            log_records,
            log_dirty_bytes: dirty.bytes(),
        };
        let conn = if write_back { link.connection() } else { None };
        let wb = writeback::Writeback::new(logst.verified, logst.verified_seq, conn, link.up_epoch());
        let max_data = MAX_RECORD_DATA.min(ring.size / 4 / LOG_ALIGN * LOG_ALIGN);
        let recovered_head = logst.head;
        let wlog = write_back.then_some(LogCfg { ring, cache_uuid: sb.cache_uuid, boot, max_data, recovered_head });
        let engine = Engine {
            link,
            ssd,
            nas_base: img.data_offset,
            nas_sector,
            virtual_size: img.virtual_size,
            ssd_data: sb.layout.data_offset,
            unit_blocks: (unit >> BLOCK_SHIFT) as u32,
            image: img,
            sb: Mutex::new(sb),
            state: Mutex::new(State { index, dirty, log: logst, wb }),
            filled: Condvar::new(),
            space: Condvar::new(),
            progress: Condvar::new(),
            order: RwLock::new(()),
            gate: RwLock::new(false),
            bufs: BufPool::new(64, 16 * MIB as usize),
            st: Counters::default(),
            wlog,
            wb_threads: Mutex::new(Vec::new()),
            wb_exec: Mutex::new(()),
            wb_work: Condvar::new(),
            wb_bufs: BufPool::new(4, 64 * MIB as usize),
            nas_readers: AtomicU64::new(0),
            opts,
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

    /// Whether writes go to a write log (write-back) or to the NAS.
    pub fn write_back(&self) -> bool {
        self.wlog.is_some()
    }

    /// The state of the connection to the NAS volume.
    pub fn link_status(&self) -> LinkStatus {
        self.link.status()
    }

    /// Starts the background threads: writeback (write-back caches), and
    /// the one that reconnects the NAS while it is unreachable and checks
    /// the volume header while it is not. They stop at [`Engine::close`].
    pub fn start(self: &Arc<Self>) -> io::Result<()> {
        self.link.start_monitor()?;
        self.start_writeback()
    }

    pub fn stats(&self) -> Stats {
        let st = self.lock();
        let index = st.index.stats();
        let log = match &self.wlog {
            None => LogStats::default(),
            Some(cfg) => LogStats {
                size: cfg.ring.size,
                used: st.log.head - st.log.tail,
                unsent: st.log.head - st.log.sent,
                unverified: st.log.sent - st.log.verified,
                in_flight: st.wb.in_flight(),
                dirty_extents: st.dirty.len() as u64,
                dirty_bytes: st.dirty.bytes(),
                epoch: st.log.epoch,
                resending: st.log.resend_until.saturating_sub(st.log.sent),
                head: st.log.head,
                sent: st.log.sent,
            },
        };
        drop(st);
        self.st.snapshot(index, log)
    }

    /// Checks that no block with data in the log is valid in the read
    /// cache (tests).
    #[cfg(test)]
    pub(crate) fn check_invariants(&self) {
        let st = self.lock();
        for x in st.dirty.extents() {
            for line in x.start >> LINE_SHIFT..=(x.end - 1) >> LINE_SHIFT {
                if let Some(s) = st.index.lookup(line) {
                    let both = st.index.slot(s).valid & block_mask(line, x.start, x.end);
                    assert_eq!(both, 0, "line {line} caches blocks {both:#x} that have data in the log: {x:?}");
                }
            }
        }
        assert!(st.log.tail <= st.log.verified && st.log.verified <= st.log.durable);
        assert!(st.log.durable <= st.log.complete && st.log.complete <= st.log.head);
        assert!(st.log.head - st.log.tail <= self.wlog.as_ref().map_or(0, |c| c.ring.size));
        if self.wlog.is_some() {
            st.wb.check(&st.log);
        }
    }

    /// Checks that every valid block of the read cache that has no newer
    /// data in the log holds what the NAS holds (tests). `ssd` and `nas`
    /// are the devices' contents, read without going through the engine.
    #[cfg(test)]
    pub(crate) fn check_read_cache(&self, ssd: &dyn Storage, nas: &dyn Storage) {
        let st = self.lock();
        let mut a = vec![0u8; 1 << BLOCK_SHIFT];
        let mut b = vec![0u8; 1 << BLOCK_SHIFT];
        for (s, line, valid) in st.index.cached() {
            let base = line << LINE_SHIFT;
            let (_, any) = dirty_masks(line, &st.dirty.overlapping(base, base + LINE));
            for (b0, b1) in runs(valid & !any) {
                for blk in b0..b1 {
                    ssd.read_at(self.slot_offset(s, blk), &mut a).unwrap();
                    nas.read_at(self.nas_base + base + (blk << BLOCK_SHIFT), &mut b).unwrap();
                    assert!(a == b, "line {line} block {blk} (slot {s}) differs from the NAS");
                }
            }
        }
    }

    /// Where the engine thinks a byte of the virtual disk lives (tests).
    #[cfg(test)]
    pub(crate) fn debug_where(&self, off: u64) -> String {
        let st = self.lock();
        let dirty = st.dirty.overlapping(off, off + 512);
        let line = off >> LINE_SHIFT;
        let block = (off >> BLOCK_SHIFT) & 63;
        let slot = st.index.lookup(line);
        let valid = slot.map(|s| st.index.slot(s).valid >> block & 1);
        format!(
            "dirty {dirty:?}, line {line} slot {slot:?} block {block} valid {valid:?}, log head {} durable {} verified {} tail {}",
            st.log.head, st.log.durable, st.log.verified, st.log.tail
        )
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("cache engine lock poisoned")
    }

    fn enter(&self) -> io::Result<RwLockReadGuard<'_, bool>> {
        let g = self.gate.read().expect("gate lock poisoned");
        if *g {
            return Err(closed_error());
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
        let (plan, dirty) = self.plan_read(off, off + buf.len() as u64);
        let mut moved = Moved { filled: vec![0; plan.len()], failed: vec![0; plan.len()] };
        let due = self.link.due(Class::Foreground);
        let r = self
            .read_hits(off, buf, &plan, &mut moved, due)
            .and_then(|()| self.read_misses(off, buf, &plan, &mut moved, due))
            .and_then(|()| self.read_dirty(off, buf, &dirty));
        self.finish_read(&plan, &moved, &dirty);
        self.st.read_ns.fetch_add(nanos(t0), Relaxed);
        r
    }

    /// Copies the dirty ranges of a read from the log (or zeros for TRIMs)
    /// over what the cache and the NAS returned.
    fn read_dirty(&self, start: u64, buf: &mut [u8], dirty: &[Extent]) -> io::Result<()> {
        for e in dirty {
            let dst = &mut buf[(e.start - start) as usize..(e.end - start) as usize];
            let Src::Log { pos } = e.src else {
                dst.fill(0);
                continue;
            };
            let cfg = self.wlog.as_ref().expect("dirty data without a write log");
            let a0 = pos / LOG_ALIGN * LOG_ALIGN;
            let a1 = (pos + dst.len() as u64).next_multiple_of(LOG_ALIGN);
            let mut t = self.bufs.get((a1 - a0) as usize);
            let t0 = Instant::now();
            let r = cfg.ring.read(&*self.ssd, a0, &mut t);
            self.st.ssd_reads.fetch_add(1, Relaxed);
            self.st.ssd_read_ns.fetch_add(nanos(t0), Relaxed);
            if let Err(e) = r {
                self.st.ssd_read_errors.fetch_add(1, Relaxed);
                return Err(cache_error("reading the write log failed", e));
            }
            self.st.ssd_read_bytes.fetch_add(a1 - a0, Relaxed);
            self.st.hit_bytes.fetch_add(dst.len() as u64, Relaxed);
            let at = (pos - a0) as usize;
            dst.copy_from_slice(&t[at..at + dst.len()]);
        }
        Ok(())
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
    fn nas_read_aligned(&self, off: u64, buf: &mut [u8], due: Due) -> io::Result<()> {
        let t0 = Instant::now();
        self.nas_readers.fetch_add(1, Relaxed);
        let r = self.link.read(self.nas_base + off, buf, due);
        self.nas_readers.fetch_sub(1, Relaxed);
        self.st.nas_reads.fetch_add(1, Relaxed);
        self.st.nas_read_ns.fetch_add(nanos(t0), Relaxed);
        r
    }

    /// Decides, under the engine lock, where each block of a read comes
    /// from: finds the dirty ranges and pins the log records they are in,
    /// pins the cache slots used, allocates slots for misses, and claims the
    /// blocks this read will fill. Blocks with dirty data are never filled:
    /// the NAS copy of them is stale.
    fn plan_read(&self, start: u64, end: u64) -> (Vec<PlanLine>, Vec<Extent>) {
        let first = start >> LINE_SHIFT;
        let last = (end - 1) >> LINE_SHIFT;
        let mut st = self.lock();
        loop {
            let blocked = (first..=last)
                .any(|line| st.index.busy(line).is_some_and(|b| b.filling & block_mask(line, start, end) != 0));
            if !blocked {
                break;
            }
            self.st.waits.fetch_add(1, Relaxed);
            st = self.filled.wait(st).expect("cache engine lock poisoned");
        }
        let st = &mut *st;
        // Dirty data inside the read is served from the log; dirty blocks
        // anywhere in the units fetched from the NAS must not be cached.
        let (dirty, near) = if self.wlog.is_some() && st.dirty.len() > 0 {
            let unit = self.unit_blocks as u64 * (1 << BLOCK_SHIFT);
            (st.dirty.overlapping(start, end), st.dirty.overlapping(start / unit * unit, end.div_ceil(unit) * unit))
        } else {
            (Vec::new(), Vec::new())
        };
        for e in &dirty {
            if let Src::Log { .. } = e.src {
                *st.log.pins.entry(e.lsn).or_default() += 1;
            }
        }
        let idx = &mut st.index;
        let mut plan = Vec::with_capacity((last - first + 1) as usize);
        for line in first..=last {
            let (full, _) = dirty_masks(line, &dirty);
            let (_, any) = dirty_masks(line, &near);
            let need = block_mask(line, start, end) & !full;
            if need == 0 {
                plan.push(PlanLine { line, slot: None, need: 0, hits: 0, fetch: 0, fill: 0, gen: 0 });
                continue;
            }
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
                    fill = fetch & !valid & !b.filling & !any;
                    debug_assert!(fill & need == need & !valid & !any);
                    if fill != 0 {
                        b.fills += 1;
                        b.filling |= fill;
                        gen = b.gen;
                    } else {
                        idx.busy_done(line);
                    }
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
        (plan, dirty)
    }

    /// Copies the blocks found in the cache from the SSD. Blocks the SSD
    /// fails to read come from the NAS instead.
    fn read_hits(&self, start: u64, buf: &mut [u8], plan: &[PlanLine], moved: &mut Moved, due: Due) -> io::Result<()> {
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
                        self.nas_read(cs, dst, due)?;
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
    fn read_misses(
        &self,
        start: u64,
        buf: &mut [u8],
        plan: &[PlanLine],
        moved: &mut Moved,
        due: Due,
    ) -> io::Result<()> {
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
            self.nas_read_aligned(rs, &mut t, due)?;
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
    fn finish_read(&self, plan: &[PlanLine], moved: &Moved, dirty: &[Extent]) {
        let mut st = self.lock();
        let st = &mut *st;
        let idx = &mut st.index;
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
        let mut freed = false;
        for e in dirty {
            if let Src::Log { .. } = e.src {
                let n = st.log.pins.get_mut(&e.lsn).expect("pinned record");
                *n -= 1;
                if *n == 0 {
                    st.log.pins.remove(&e.lsn);
                    freed = true;
                }
            }
        }
        let tail_moved = freed && st.log.update_tail();
        if wake {
            self.filled.notify_all();
        }
        if tail_moved {
            self.space.notify_all();
        }
    }

    /// Reads from the NAS at any 512-byte alignment.
    fn nas_read(&self, off: u64, buf: &mut [u8], due: Due) -> io::Result<()> {
        let s = self.nas_sector;
        let end = off + buf.len() as u64;
        let (a0, a1) = (off / s * s, end.div_ceil(s) * s);
        if (a0, a1) == (off, end) {
            return self.nas_read_aligned(off, buf, due);
        }
        let mut t = self.bufs.get((a1 - a0) as usize);
        self.nas_read_aligned(a0, &mut t, due)?;
        buf.copy_from_slice(&t[(off - a0) as usize..(end - a0) as usize]);
        Ok(())
    }

    /// Writes to the NAS at any 512-byte alignment, reading and merging the
    /// partial sectors at the ends.
    fn nas_write(&self, off: u64, data: &[u8], due: Due) -> io::Result<()> {
        let s = self.nas_sector;
        let end = off + data.len() as u64;
        let (a0, a1) = (off / s * s, end.div_ceil(s) * s);
        if (a0, a1) == (off, end) {
            return self.link.write(self.nas_base + off, data, due);
        }
        let mut t = self.bufs.get((a1 - a0) as usize);
        let head = a0 != off;
        if head {
            self.link.read(self.nas_base + a0, &mut t[..s as usize], due)?;
        }
        if a1 != end && !(head && a1 - s == a0) {
            let at = (a1 - s - a0) as usize;
            self.link.read(self.nas_base + a1 - s, &mut t[at..], due)?;
        }
        t[(off - a0) as usize..(end - a0) as usize].copy_from_slice(data);
        self.link.write(self.nas_base + a0, &t, due)
    }

    /// Writes `data` to the virtual disk at `off`. With `fua` the data is
    /// durable on return. Write-through: straight to the NAS. Write-back:
    /// into the log; the write completes when the SSD has it.
    pub fn write(&self, off: u64, data: &[u8], fua: bool) -> io::Result<()> {
        self.check_io(off, data.len() as u64)?;
        let _gate = self.enter()?;
        let t0 = Instant::now();
        if !data.is_empty() {
            self.st.write_ops.fetch_add(1, Relaxed);
            self.st.write_bytes.fetch_add(data.len() as u64, Relaxed);
        }
        let r = match &self.wlog {
            Some(cfg) => self.log_write(cfg, off, data, fua),
            None => self.write_through(off, data, fua),
        };
        self.st.write_ns.fetch_add(nanos(t0), Relaxed);
        r
    }

    fn write_through(&self, off: u64, data: &[u8], fua: bool) -> io::Result<()> {
        let due = if fua { self.link.due_flush(Class::Foreground) } else { self.link.due(Class::Foreground) };
        if !data.is_empty() {
            let end = off + data.len() as u64;
            let _order = if off % self.nas_sector == 0 && end % self.nas_sector == 0 {
                Order::Shared(self.order.read().expect("order lock poisoned"))
            } else {
                self.st.rmw_ops.fetch_add(1, Relaxed);
                Order::Exclusive(self.order.write().expect("order lock poisoned"))
            };
            begin_write(&mut self.lock().index, off, end);
            let r = self.nas_write(off, data, due);
            end_write(&mut self.lock().index, off, end);
            r?;
        }
        if fua {
            self.link.flush(due)?;
        }
        Ok(())
    }

    fn log_write(&self, cfg: &LogCfg, off: u64, data: &[u8], fua: bool) -> io::Result<()> {
        let mut end = None;
        for (i, chunk) in data.chunks(cfg.max_data as usize).enumerate() {
            let at = off + (i as u64) * cfg.max_data;
            let last = at + chunk.len() as u64 == off + data.len() as u64;
            end = Some(self.append(cfg, at, chunk.len() as u64, Some(chunk), fua && last)?);
        }
        if fua {
            self.st.log_fua.fetch_add(1, Relaxed);
            match end {
                Some(e) => self.make_durable(e)?,
                None => self.log_flush()?,
            }
        }
        Ok(())
    }

    /// Appends one record (a write of `data`, or a TRIM of `len` bytes when
    /// `data` is `None`) to the log; returns the end of the record once the
    /// SSD has it. With `close_epoch`, records reserved after this one join
    /// the next epoch.
    fn append(&self, cfg: &LogCfg, off: u64, len: u64, data: Option<&[u8]>, close_epoch: bool) -> io::Result<u64> {
        let data_len = log::data_len_for(data.map_or(0, |d| d.len() as u64));
        let rec_len = RECORD_HEADER + data_len;
        let mut buf = self.bufs.get(rec_len as usize);
        if let Some(d) = data {
            let body = &mut buf[RECORD_HEADER as usize..];
            body[..d.len()].copy_from_slice(d);
            body[d.len()..].fill(0);
        }
        let data_crc = crc32c::crc32c(&buf[RECORD_HEADER as usize..]);
        let end = off + len;
        let (lsn, seq, epoch) = {
            let mut st = self.lock();
            let mut deadline = None;
            loop {
                if st.log.closing {
                    return Err(closed_error());
                }
                if st.log.broken.is_some() {
                    return Err(broken_error());
                }
                if st.log.head + rec_len - st.log.tail <= cfg.ring.size {
                    break;
                }
                // The log is full: wait for writeback to free space, but no
                // longer than a request may take.
                let now = Instant::now();
                let deadline = *deadline.get_or_insert_with(|| {
                    self.st.log_waits.fetch_add(1, Relaxed);
                    now + self.opts.nas_wait
                });
                self.progress.notify_all();
                if self.opts.nas_wait.is_zero() {
                    st = self.space.wait(st).expect("cache engine lock poisoned");
                    continue;
                }
                let link = self.link.status();
                let gone = match link.state {
                    LinkState::Fenced => true,
                    LinkState::Down => link.duration >= self.opts.nas_fail_fast,
                    LinkState::Up => false,
                };
                if gone || now >= deadline {
                    let why = match link.state {
                        LinkState::Up => "writeback has not freed space in time".to_string(),
                        _ => format!("the NAS is not reachable ({})", link.reason),
                    };
                    let fault = if gone { Fault::NasDown } else { Fault::NasWaiting };
                    return Err(fault_error(fault, format!("the write log is full: {why}")));
                }
                st = self.space.wait_timeout(st, deadline - now).expect("cache engine lock poisoned").0;
            }
            let st = &mut *st;
            let lsn = st.log.head;
            st.log.head += rec_len;
            let seq = st.log.next_seq;
            st.log.next_seq += 1;
            let epoch = st.log.epoch;
            st.log.epoch_used = true;
            if close_epoch {
                st.log.epoch += 1;
                st.log.epoch_used = false;
            }
            st.log.in_flight.insert(lsn, lsn + rec_len);
            begin_write(&mut st.index, off, end);
            (lsn, seq, epoch)
        };
        let kind = if data.is_some() { Kind::Write } else { Kind::Trim };
        let h = Header {
            cache_uuid: cfg.cache_uuid,
            seq,
            lsn,
            epoch,
            boot: cfg.boot,
            data_len,
            data_crc,
            entries: vec![Entry { off, len, kind }],
        };
        h.encode(&mut buf);
        let r = cfg.ring.write(&*self.ssd, lsn, &buf);
        drop(buf);
        {
            let mut st = self.lock();
            let st = &mut *st;
            st.log.in_flight.remove(&lsn);
            match &r {
                Ok(()) => {
                    let src = if data.is_some() { Src::Log { pos: lsn + RECORD_HEADER } } else { Src::Zero };
                    st.dirty.insert(off, end, lsn, src);
                }
                Err(_) => {
                    st.log.broken = Some(st.log.broken.map_or(lsn, |b| b.min(lsn)));
                }
            }
            st.log.advance_complete();
            end_write(&mut st.index, off, end);
        }
        self.progress.notify_all();
        if let Err(e) = r {
            self.st.ssd_write_errors.fetch_add(1, Relaxed);
            self.warn(|| format!("write log record at {lsn} failed; the log takes no more writes: {e}"));
            return Err(cache_error("writing the write log failed", e));
        }
        self.st.log_records.fetch_add(1, Relaxed);
        self.st.log_bytes.fetch_add(data.map_or(0, |d| d.len() as u64), Relaxed);
        // Writes complete in log order. Recovery replays only the unbroken
        // start of the log, and if this process dies while Windows keeps
        // running, Windows still counts on every write it was told had
        // completed, flushed or not. So a record is acknowledged only once
        // every record before it is on the device too.
        let end = lsn + rec_len;
        let mut st = self.lock();
        if st.log.complete < end {
            self.st.log_order_waits.fetch_add(1, Relaxed);
            while st.log.complete < end {
                if st.log.broken.is_some_and(|b| b < end) {
                    return Err(broken_error());
                }
                st = self.progress.wait(st).expect("cache engine lock poisoned");
            }
        }
        Ok(end)
    }

    /// Closes the epoch and makes every record reserved so far durable.
    fn log_flush(&self) -> io::Result<()> {
        let target = {
            let mut st = self.lock();
            if st.log.epoch_used {
                st.log.epoch += 1;
                st.log.epoch_used = false;
            }
            st.log.head
        };
        self.make_durable(target)
    }

    /// Waits until every record before `target` is written, then makes them
    /// durable with an SSD flush, shared with concurrent callers.
    fn make_durable(&self, target: u64) -> io::Result<()> {
        let mut st = self.lock();
        loop {
            if st.log.durable >= target {
                return Ok(());
            }
            if st.log.broken.is_some_and(|b| b < target) {
                return Err(broken_error());
            }
            if st.log.complete < target || st.log.flushing {
                st = self.progress.wait(st).expect("cache engine lock poisoned");
                continue;
            }
            st.log.flushing = true;
            let covered = st.log.complete;
            drop(st);
            let t = Instant::now();
            let r = self.ssd.flush();
            let took = t.elapsed();
            self.st.log_flushes.fetch_add(1, Relaxed);
            self.st.log_flush_ns.fetch_add(took.as_nanos() as u64, Relaxed);
            if took >= SLOW_CACHE_FLUSH {
                self.warn(|| {
                    format!(
                        "flushing the cache device took {:.1} s; writes that wait for a flush waited as long",
                        took.as_secs_f64()
                    )
                });
            }
            st = self.lock();
            st.log.flushing = false;
            match r {
                Ok(()) => st.log.durable = st.log.durable.max(covered),
                Err(e) => {
                    let d = st.log.durable;
                    st.log.broken = Some(st.log.broken.map_or(d, |b| b.min(d)));
                    drop(st);
                    self.progress.notify_all();
                    self.warn(|| format!("cache flush failed; the log takes no more writes: {e}"));
                    return Err(cache_error("flushing the cache device failed", e));
                }
            }
            self.progress.notify_all();
        }
    }

    /// Makes every completed write durable: on the NAS (write-through) or
    /// in the log (write-back).
    pub fn flush(&self) -> io::Result<()> {
        let _gate = self.enter()?;
        self.st.flush_ops.fetch_add(1, Relaxed);
        if self.wlog.is_some() {
            return self.log_flush();
        }
        self.link.flush(self.link.due_flush(Class::Foreground))
    }

    /// Deallocates a range (TRIM). Cached copies are dropped and the whole
    /// NAS sectors inside the range are trimmed (write-back: when the TRIM
    /// is written back); afterwards the range reads as zeros or as its old
    /// contents.
    pub fn unmap(&self, off: u64, len: u64) -> io::Result<()> {
        self.check_io(off, len)?;
        let _gate = self.enter()?;
        if len == 0 {
            return Ok(());
        }
        self.st.unmap_ops.fetch_add(1, Relaxed);
        let end = off + len;
        if let Some(cfg) = &self.wlog {
            let mut at = off;
            while at < end {
                let n = (end - at).min(log::MAX_TRIM / MIB * MIB);
                self.append(cfg, at, n, None, false)?;
                at += n;
            }
            return Ok(());
        }
        let _order = self.order.read().expect("order lock poisoned");
        begin_write(&mut self.lock().index, off, end);
        let s = self.nas_sector;
        let (a0, a1) = (off.div_ceil(s) * s, end / s * s);
        let due = self.link.due(Class::Advisory);
        let r = if a1 > a0 { self.link.trim(self.nas_base + a0, a1 - a0, due) } else { Ok(()) };
        end_write(&mut self.lock().index, off, end);
        if let Err(e) = r {
            self.st.trim_errors.fetch_add(1, Relaxed);
            if self.link.state() == LinkState::Up {
                self.warn(|| format!("NAS trim of {} bytes at {} failed: {e}", a1 - a0, a0));
            }
        }
        Ok(())
    }

    /// Waits for requests in flight, saves the cache map so the next start
    /// is warm, and (write-through) flushes the NAS. Later requests fail.
    ///
    /// Write-back: stops writeback, makes the whole log durable on the SSD
    /// and verifies what was already sent. The log is kept; the next open
    /// continues it. If nothing is left in it, the volume's dirty flag is
    /// cleared.
    ///
    /// Either way the volume gets a new generation when it is left with
    /// nothing in the log, and the saved map is only used again with that
    /// generation: a rollback to a snapshot taken while the cache was
    /// attached then means a cold start.
    pub fn close(&self) -> io::Result<()> {
        self.lock().log.closing = true;
        self.space.notify_all();
        let mut closed = self.gate.write().expect("gate lock poisoned");
        if *closed {
            return Ok(());
        }
        *closed = true;
        self.stop_writeback();
        self.link.stop_monitor();
        let mut clean_generation = None;
        let mut log_failed = None;
        let mut nas_flushed = Ok(());
        let new_generation = |flags_off: u32| -> io::Result<u64> {
            let due = self.link.due_flush(Class::Writeback);
            let h = self.link.write_header(
                |h| {
                    h.flags &= !flags_off;
                    h.generation += 1;
                },
                due,
            )?;
            self.link.flush(due)?;
            self.link.header_durable(h.sequence);
            Ok(h.generation)
        };
        if self.wlog.is_some() {
            let complete = self.lock().log.complete;
            if let Err(e) = self.make_durable(complete) {
                log_failed = Some(e);
            }
            if let Err(e) = self.final_verify() {
                self.warn(|| format!("could not flush the NAS at close (writeback continues at the next start): {e}"));
            }
            let (verified, head) = {
                let st = self.lock();
                (st.log.verified, st.log.head)
            };
            if verified == head && log_failed.is_none() {
                // Nothing is left for the NAS: release the volume.
                clean_generation = new_generation(IMAGE_DIRTY).ok();
            }
        } else {
            nas_flushed = self.link.flush(self.link.due_flush(Class::Foreground));
            if nas_flushed.is_ok() {
                match new_generation(0) {
                    Ok(g) => clean_generation = Some(g),
                    Err(e) => self.warn(|| format!("could not give the volume a new generation at close: {e}")),
                }
            }
        }
        // Write-through: without a new generation the volume may later be
        // rolled back to a state the map does not describe.
        let map_trusted = self.wlog.is_some() || clean_generation.is_some();
        let (entries, epoch, durable) = {
            let st = self.lock();
            debug_assert!(st.index.idle());
            (st.index.export(), st.log.epoch, st.log.durable)
        };
        let mut sb = self.sb.lock().expect("superblock lock poisoned");
        // The cached data must be durable before the map that describes it.
        self.ssd.flush()?;
        let sequence = sb.sequence + 1;
        let copy = (sequence % 2) as u32;
        if map_trusted {
            let crc = save_checkpoint(&*self.ssd, &sb, copy, sequence, &entries)?;
            self.ssd.flush()?;
            sb.checkpoint_copy = copy;
            sb.checkpoint_entries = entries.len() as u64;
            sb.checkpoint_crc = crc;
        } else {
            sb.checkpoint_copy = NO_CHECKPOINT;
            sb.checkpoint_entries = 0;
            sb.checkpoint_crc = 0;
        }
        sb.sequence = sequence;
        sb.state = STATE_CLEAN;
        sb.closed = unix_now();
        if let Some(g) = clean_generation {
            sb.image_generation = g;
        }
        if self.wlog.is_some() {
            // Every record before it must be found again at the next open.
            sb.log_epoch = epoch;
            sb.log_head = durable;
        }
        format::write_superblock(&*self.ssd, &sb)?;
        self.ssd.flush()?;
        match log_failed {
            Some(e) => Err(e),
            None => nas_flushed,
        }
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
        sequence: 0,
        marker: 0,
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

/// What a cache's write log holds that is not yet verified on the NAS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PendingLog {
    /// Records after the verified point.
    pub records: u64,
    /// Bytes of the virtual disk whose newest data is in them.
    pub dirty_bytes: u64,
}

/// Reads a cache device's superblock and what its write log holds after
/// the verified point, changing nothing (nothing for a write-through
/// cache).
pub fn pending_log(ssd: &dyn Storage) -> io::Result<(Superblock, PendingLog)> {
    let sb = format::read_superblock(ssd)?;
    sb.layout.validate(ssd.size())?;
    if sb.layout.log_size == 0 {
        return Ok((sb, PendingLog::default()));
    }
    let ring = Ring { offset: sb.layout.log_offset, size: sb.layout.log_size };
    let tail = log::Tail { lsn: sb.log_tail, seq: sb.log_tail_seq, boot: sb.log_tail_boot };
    let mut dirty = DirtyMap::new();
    let scan = log::scan(ssd, ring, sb.cache_uuid, tail, sb.boot + 1, |h| {
        for (e, pos) in h.placed() {
            let src = if e.kind == Kind::Write { Src::Log { pos } } else { Src::Zero };
            dirty.insert(e.off, e.off + e.len, h.lsn, src);
        }
    })?;
    Ok((sb, PendingLog { records: scan.records, dirty_bytes: dirty.bytes() }))
}

/// What [`discard_cache`] dropped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscardReport {
    /// What the write log held that had not reached the NAS.
    pub pending: PendingLog,
    /// The volume was marked as having data in this cache and was released.
    pub released: bool,
}

/// Drops everything a cache holds: its write log (data not yet on the NAS
/// is lost) and its saved map. A volume marked as having data in this
/// cache is released first, so that it can be used as it is. The cache
/// gets the identity `new_uuid`, so nothing left in its log can be taken
/// for a record of the new one.
pub fn discard_cache(nas: &dyn Storage, ssd: &dyn Storage, new_uuid: Uuid) -> io::Result<DiscardReport> {
    let (sb, pending) = pending_log(ssd)?;
    let released = release_image(nas, Some(&sb))?.is_some();
    create_cache_with_log(ssd, new_uuid, sb.layout.log_size)?;
    ssd.flush()?;
    Ok(DiscardReport { pending, released })
}

/// Releases a volume marked as having data in a cache's write log, so that
/// any cache may attach it as it is: clears the mark and moves the
/// generation on (caches that knew the volume start cold). With `cache`,
/// only if that cache is the one it is marked for. Returns the header as it
/// was, if it was released. Whatever the log held for the volume is then
/// lost to it.
pub fn release_image(nas: &dyn Storage, cache: Option<&Superblock>) -> io::Result<Option<ImageHeader>> {
    let ImageState::Formatted { header, copy } = format::read_image(nas)? else { return Ok(None) };
    let ours = cache.map_or(true, |sb| header.cache_uuid == sb.cache_uuid && header.image_uuid == sb.image_uuid);
    if !ours || header.flags & IMAGE_DIRTY == 0 {
        return Ok(None);
    }
    format::write_next_image(nas, &header, copy, |h| {
        h.flags &= !IMAGE_DIRTY;
        h.generation += 1;
    })?;
    nas.flush()?;
    Ok(Some(header))
}

/// Initializes a write-through cache device (a partition or a preallocated
/// file). Any cached data on it is forgotten.
pub fn create_cache(ssd: &dyn Storage, cache_uuid: Uuid) -> io::Result<Superblock> {
    create_cache_with_log(ssd, cache_uuid, 0)
}

/// Initializes a cache device with a write log of `log_size` bytes (0 for
/// write-through; otherwise a multiple of 1 MiB of at least 64 MiB). Any
/// cached data on it is forgotten.
pub fn create_cache_with_log(ssd: &dyn Storage, cache_uuid: Uuid, log_size: u64) -> io::Result<Superblock> {
    let layout = format::Layout::compute_with_log(ssd.size(), log_size).ok_or_else(|| {
        invalid(format!("a cache device of {} bytes is too small for a write log of {log_size} bytes", ssd.size()))
    })?;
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
        log_tail: 0,
        log_tail_seq: 1,
        log_epoch: 1,
        log_head: 0,
        boot: 0,
        log_tail_boot: 0,
    };
    ssd.write_at(0, &AlignedBuf::zeroed(MIB as usize))?;
    if log_size > 0 {
        // A fresh log must not start on a valid-looking record.
        ssd.write_at(layout.log_offset, &AlignedBuf::zeroed(log::RECORD_HEADER as usize))?;
    }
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
