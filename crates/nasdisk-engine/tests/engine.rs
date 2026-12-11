//! Engine tests against in-memory devices: data correctness under random
//! operations, concurrent races, restarts, crashes during shutdown, and I/O
//! errors on the cache device.

use nasdisk_engine::format::{self, IMAGE_DATA_OFFSET};
use nasdisk_engine::storage::{MemStorage, Storage};
use nasdisk_engine::{create_cache, format_image, Engine, ImageParams, OpenReport, Options, Uuid};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const MIB: u64 = 1 << 20;

/// xorshift64*: deterministic randomness for reproducible tests.
struct Rng(u64);

impl Rng {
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

    fn fill(&mut self, b: &mut [u8]) {
        for c in b.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
}

fn image_uuid() -> Uuid {
    Uuid::from_random([7; 16])
}

/// A formatted NAS volume with a virtual disk of `virtual_mib` MiB, and a
/// fresh cache device of `cache_mib` MiB.
fn setup(virtual_mib: u64, cache_mib: u64, nas_sector: u32) -> (Arc<MemStorage>, Arc<MemStorage>) {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + virtual_mib * MIB, nas_sector));
    let p = ImageParams { image_uuid: image_uuid(), virtual_size: None, label: "test".into(), discard: false };
    let h = format_image(&*nas, &p).unwrap();
    assert_eq!(h.virtual_size, virtual_mib * MIB);
    let ssd = Arc::new(MemStorage::new(cache_mib * MIB, 4096));
    create_cache(&*ssd, Uuid::from_random([9; 16])).unwrap();
    (nas, ssd)
}

fn open_with(nas: &Arc<MemStorage>, ssd: Arc<dyn Storage>, opts: Options) -> (Engine, OpenReport) {
    Engine::open(nas.clone() as Arc<dyn Storage>, ssd, opts).unwrap()
}

fn open(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>) -> (Engine, OpenReport) {
    open_with(nas, ssd.clone() as Arc<dyn Storage>, Options::default())
}

/// The virtual disk's contents straight from the NAS.
fn nas_contents(nas: &MemStorage, size: u64) -> Vec<u8> {
    let mut b = vec![0u8; size as usize];
    nas.read_at(IMAGE_DATA_OFFSET, &mut b).unwrap();
    b
}

/// Reads the whole disk through the engine in odd-sized pieces and compares.
fn verify_all(e: &Engine, model: &[u8]) {
    let mut off = 0usize;
    let mut i = 0;
    while off < model.len() {
        let len = [512 * 3, 4096, 64 << 10, 300 * 512, 1 << 20][i % 5].min(model.len() - off);
        let mut b = vec![0u8; len];
        e.read(off as u64, &mut b).unwrap();
        assert!(b == model[off..off + len], "mismatch in {len} bytes at {off}");
        off += len;
        i += 1;
    }
}

fn random_range(rng: &mut Rng, size: u64) -> (u64, u64) {
    let len = match rng.below(6) {
        0 => 512,
        1 => 4096,
        2 => 64 << 10,
        3 => 256 << 10,
        4 => (1 + rng.below(2048)) * 512,
        _ => (1 + rng.below(16)) * 4096,
    };
    let len = len.min(size);
    let off = if rng.below(2) == 0 {
        rng.below((size - len) / 4096 + 1) * 4096
    } else {
        rng.below((size - len) / 512 + 1) * 512
    };
    (off, len)
}

#[test]
fn random_operations_match_a_model_across_restarts() {
    let size = 32 * MIB;
    let (nas, ssd) = setup(32, 8, 4096);
    let mut model = vec![0u8; size as usize];
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let (mut e, rep) = open(&nas, &ssd);
    assert!(!rep.warm);
    let mut warm_starts = 0;
    for op in 1..=3000u32 {
        let (off, len) = random_range(&mut rng, size);
        let r = off as usize..(off + len) as usize;
        match rng.below(10) {
            0..=4 => {
                let mut b = vec![0u8; len as usize];
                e.read(off, &mut b).unwrap();
                assert!(b == model[r], "read of {len} at {off} differs (op {op})");
            }
            5..=7 => {
                let mut b = vec![0u8; len as usize];
                rng.fill(&mut b);
                e.write(off, &b, rng.below(10) == 0).unwrap();
                model[r].copy_from_slice(&b);
            }
            8 => {
                e.unmap(off, len).unwrap();
                // MemStorage zeroes trimmed sectors; partial sectors keep
                // their data.
                let (a0, a1) = (off.div_ceil(4096) * 4096, (off + len) / 4096 * 4096);
                if a1 > a0 {
                    model[a0 as usize..a1 as usize].fill(0);
                }
            }
            _ => e.flush().unwrap(),
        }
        if op % 500 == 0 {
            e.close().unwrap();
            let (e2, rep) = open(&nas, &ssd);
            assert!(rep.warm, "{}", rep.cold_reason);
            warm_starts += 1;
            e = e2;
            verify_all(&e, &model);
        } else if op % 700 == 0 {
            // A crash: no close. The next start must be cold.
            drop(e);
            let (e2, rep) = open(&nas, &ssd);
            assert!(!rep.warm);
            assert_eq!(rep.cold_reason, "the cache was not closed cleanly");
            e = e2;
        }
    }
    verify_all(&e, &model);
    assert_eq!(nas_contents(&nas, size), model);
    let st = e.stats();
    assert!(st.hit_bytes > 0 && st.miss_bytes > 0, "{st:?}");
    assert!(st.index.evictions > 0, "{st:?}");
    assert!(warm_starts >= 5);
    e.close().unwrap();
}

#[test]
fn warm_restart_serves_hits_without_the_nas() {
    let (nas, ssd) = setup(16, 16, 4096);
    let (e, _) = open(&nas, &ssd);
    let mut b = vec![0u8; 4 * MIB as usize];
    e.write(MIB, &vec![0x5a; 4 * MIB as usize], false).unwrap();
    e.read(MIB, &mut b).unwrap();
    e.read(MIB, &mut b).unwrap();
    let st = e.stats();
    assert_eq!(st.hit_bytes, 4 * MIB, "{st:?}");
    e.close().unwrap();
    assert!(e.read(0, &mut b[..512]).is_err(), "a closed engine refuses I/O");

    let (e, rep) = open(&nas, &ssd);
    assert!(rep.warm, "{}", rep.cold_reason);
    assert_eq!(rep.lines, 16);
    let before = nas.io.read_bytes.load(SeqCst);
    b.fill(0);
    e.read(MIB, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 0x5a));
    assert_eq!(nas.io.read_bytes.load(SeqCst), before, "no NAS reads for cached data");
    assert_eq!(e.stats().hit_bytes, 4 * MIB);
    e.close().unwrap();
}

#[test]
fn attaching_elsewhere_makes_the_next_start_cold() {
    let (nas, ssd) = setup(8, 8, 4096);
    let (e, _) = open(&nas, &ssd);
    let mut b = vec![0u8; MIB as usize];
    e.read(0, &mut b).unwrap();
    e.close().unwrap();

    // Another cache attaches the volume and changes data the first cache
    // holds.
    let other = Arc::new(MemStorage::new(8 * MIB, 4096));
    create_cache(&*other, Uuid::from_random([3; 16])).unwrap();
    let (e2, rep) = open(&nas, &other);
    assert_eq!(rep.previous_cache.map(|u| u.0), Some(Uuid::from_random([9; 16]).0));
    e2.write(0, &vec![0xee; MIB as usize], false).unwrap();
    e2.close().unwrap();

    let (e, rep) = open(&nas, &ssd);
    assert!(!rep.warm);
    assert!(rep.cold_reason.contains("attached elsewhere"), "{}", rep.cold_reason);
    e.read(0, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 0xee));
    e.close().unwrap();
}

#[test]
fn a_cache_refuses_another_volume_unless_rebound() {
    let (nas, ssd) = setup(8, 8, 4096);
    open(&nas, &ssd).0.close().unwrap();
    let nas2 = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + 8 * MIB, 4096));
    let p =
        ImageParams { image_uuid: Uuid::from_random([1; 16]), virtual_size: None, label: String::new(), discard: true };
    format_image(&*nas2, &p).unwrap();
    let err = Engine::open(nas2.clone(), ssd.clone(), Options::default()).err().unwrap();
    assert!(err.to_string().contains("holds data of volume"), "{err}");
    let opts = Options { allow_rebind: true, ..Options::default() };
    let (e, rep) = Engine::open(nas2.clone(), ssd.clone(), opts).unwrap();
    assert!(!rep.warm);
    e.close().unwrap();
    // The cache now belongs to the second volume.
    assert!(Engine::open(nas.clone(), ssd.clone(), Options::default()).is_err());
}

#[test]
fn blank_and_dirty_volumes_are_refused() {
    let nas = Arc::new(MemStorage::new(16 * MIB, 4096));
    let ssd = Arc::new(MemStorage::new(8 * MIB, 4096));
    create_cache(&*ssd, Uuid::from_random([9; 16])).unwrap();
    let err = Engine::open(nas.clone(), ssd.clone(), Options::default()).err().unwrap();
    assert!(err.to_string().contains("blank"), "{err}");

    let p = ImageParams { image_uuid: image_uuid(), virtual_size: Some(10 * MIB), label: "x".into(), discard: false };
    let h = format_image(&*nas, &p).unwrap();
    assert_eq!(h.virtual_size, 10 * MIB);
    format::write_next_image(&*nas, &h, 0, |h| {
        h.flags = format::IMAGE_DIRTY;
        h.generation += 1;
    })
    .unwrap();
    let err = Engine::open(nas.clone(), ssd.clone(), Options::default()).err().unwrap();
    assert!(err.to_string().contains("has not reached the NAS"), "{err}");

    let too_big = ImageParams { virtual_size: Some(64 * MIB), ..p };
    assert!(format_image(&*nas, &too_big).is_err());
    let tiny = Arc::new(MemStorage::new(2 * MIB, 4096));
    assert!(create_cache(&*tiny, Uuid::NIL).is_err());
}

#[test]
fn cache_read_errors_fall_back_to_the_nas() {
    let (nas, ssd) = setup(8, 8, 4096);
    let (e, _) = open(&nas, &ssd);
    let pattern: Vec<u8> = (0..2 * MIB).map(|i| (i % 251) as u8).collect();
    e.write(0, &pattern, false).unwrap();
    let mut b = vec![0u8; 2 * MIB as usize];
    e.read(0, &mut b).unwrap();
    // Every slot's data area fails to read from now on.
    let sb = format::read_superblock(&*ssd).unwrap();
    *ssd.faults.bad_range.lock().unwrap() = Some((sb.layout.data_offset, sb.layout.total));
    b.fill(0);
    e.read(0, &mut b).unwrap();
    assert_eq!(b, pattern);
    let st = e.stats();
    assert!(st.ssd_read_errors > 0, "{st:?}");
    // The failed blocks were dropped, so the next read fetches them again.
    *ssd.faults.bad_range.lock().unwrap() = None;
    let nas_before = e.stats().nas_read_bytes;
    e.read(0, &mut b).unwrap();
    assert_eq!(b, pattern);
    assert_eq!(e.stats().nas_read_bytes - nas_before, 2 * MIB);
    e.close().unwrap();
}

#[test]
fn cache_write_errors_leave_blocks_uncached() {
    let (nas, ssd) = setup(8, 8, 4096);
    let (e, _) = open(&nas, &ssd);
    ssd.faults.fail_writes.store(true, SeqCst);
    let mut b = vec![0u8; MIB as usize];
    e.read(0, &mut b).unwrap();
    e.read(0, &mut b).unwrap();
    let st = e.stats();
    assert_eq!(st.hit_bytes, 0, "{st:?}");
    assert!(st.ssd_write_errors > 0);
    assert_eq!(st.index.used, 0, "slots with no valid data are freed");
    ssd.faults.fail_writes.store(false, SeqCst);
    e.read(0, &mut b).unwrap();
    e.read(0, &mut b).unwrap();
    assert_eq!(e.stats().hit_bytes, MIB);
    e.close().unwrap();
}

#[test]
fn concurrent_reads_and_writes_never_cache_stale_data() {
    const THREADS: usize = 8;
    let size = 4 * MIB;
    // 4 slots (1 MiB) of cache for 4 MiB of data: constant eviction.
    let (nas, ssd) = setup(4, 4, 4096);
    nas.set_delay(Duration::from_micros(30));
    let (e, _) = open(&nas, &ssd);
    let e = Arc::new(e);
    let region_blocks = (size / 4096) as usize;
    // Thread t owns the 4 KiB blocks whose index is t modulo THREADS, so
    // neighbors share fetch units and lines and their fills race each
    // other's writes.
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let e = e.clone();
            thread::spawn(move || {
                let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ ((t as u64 + 1) * 0x1000_0001));
                let mine: Vec<usize> = (0..region_blocks).filter(|b| b % THREADS == t).collect();
                let mut model: Vec<u64> = vec![0; mine.len()]; // 0 = never written (zeros)
                let expect = |v: u64| -> Vec<u8> {
                    if v == 0 {
                        vec![0u8; 4096]
                    } else {
                        let mut b = vec![0u8; 4096];
                        for c in b.chunks_mut(8) {
                            c.copy_from_slice(&v.to_le_bytes());
                        }
                        b
                    }
                };
                for i in 0..4000u64 {
                    let k = rng.below(mine.len() as u64) as usize;
                    let blk = mine[k] as u64;
                    match rng.below(20) {
                        0..=7 => {
                            let v = ((t as u64) << 48) | (i + 1);
                            e.write(blk * 4096, &expect(v), false).unwrap();
                            model[k] = v;
                        }
                        8 => {
                            e.unmap(blk * 4096, 4096).unwrap();
                            model[k] = 0;
                        }
                        9..=15 => {
                            let mut b = vec![0u8; 4096];
                            e.read(blk * 4096, &mut b).unwrap();
                            assert!(b == expect(model[k]), "thread {t} block {blk} is stale");
                        }
                        _ => {
                            // A large read across everyone's blocks; check
                            // only our own.
                            let len = (1 + rng.below(64)) * 4096;
                            let off = rng.below((size - len) / 4096 + 1) * 4096;
                            let mut b = vec![0u8; len as usize];
                            e.read(off, &mut b).unwrap();
                            for (j, &mb) in mine.iter().enumerate() {
                                let o = mb as u64 * 4096;
                                if o >= off && o < off + len {
                                    let s = (o - off) as usize;
                                    assert!(
                                        b[s..s + 4096] == expect(model[j]),
                                        "thread {t} block {mb} is stale in a large read"
                                    );
                                }
                            }
                        }
                    }
                }
                (mine, model)
            })
        })
        .collect();
    let mut model = vec![0u8; size as usize];
    for h in handles {
        let (mine, vals) = h.join().unwrap();
        for (blk, v) in mine.into_iter().zip(vals) {
            if v != 0 {
                for c in model[blk * 4096..(blk + 1) * 4096].chunks_mut(8) {
                    c.copy_from_slice(&v.to_le_bytes());
                }
            }
        }
    }
    nas.set_delay(Duration::ZERO);
    verify_all(&e, &model);
    let st = e.stats();
    assert!(st.hit_bytes > 0, "{st:?}");
    e.close().unwrap();
    let (e, rep) = open(&nas, &ssd);
    assert!(rep.warm);
    verify_all(&e, &model);
}

#[test]
fn small_writes_into_shared_nas_sectors_are_not_lost() {
    const THREADS: u64 = 8;
    let (nas, ssd) = setup(2, 8, 4096);
    nas.set_delay(Duration::from_micros(20));
    let (e, _) = open(&nas, &ssd);
    let e = Arc::new(e);
    // Thread t owns the 512-byte block t of each of 16 NAS sectors.
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let e = e.clone();
            thread::spawn(move || {
                let mut rng = Rng(t * 77 + 5);
                let mut last = [0u8; 16];
                for i in 1..=300u64 {
                    let sector = rng.below(16);
                    let v = ((i % 255) + 1) as u8;
                    e.write(sector * 4096 + t * 512, &[v; 512], false).unwrap();
                    last[sector as usize] = v;
                    let mut b = vec![0u8; 4096];
                    e.read(sector * 4096, &mut b).unwrap();
                    assert!(b[(t * 512) as usize..((t + 1) * 512) as usize].iter().all(|&x| x == v));
                }
                last
            })
        })
        .collect();
    let lasts: Vec<[u8; 16]> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let mut b = vec![0u8; 16 * 4096];
    e.read(0, &mut b).unwrap();
    for (t, last) in lasts.iter().enumerate() {
        for (s, &v) in last.iter().enumerate() {
            let at = s * 4096 + t * 512;
            assert!(b[at..at + 512].iter().all(|&x| x == v), "thread {t} sector {s}");
        }
    }
    assert!(e.stats().rmw_ops >= 2400);
}

#[test]
fn a_read_waits_for_a_fill_in_flight_instead_of_fetching_again() {
    let (nas, ssd) = setup(4, 8, 4096);
    let (e, _) = open(&nas, &ssd);
    let e = Arc::new(e);
    nas.set_delay(Duration::from_millis(150));
    let a = {
        let e = e.clone();
        thread::spawn(move || {
            let mut b = vec![0u8; 4096];
            e.read(0, &mut b).unwrap();
        })
    };
    thread::sleep(Duration::from_millis(50));
    let mut b = vec![0u8; 4096];
    e.read(8192, &mut b).unwrap(); // the same 64 KiB unit
    a.join().unwrap();
    let st = e.stats();
    assert_eq!(st.nas_read_bytes, 64 << 10, "{st:?}");
    assert!(st.waits >= 1);
    assert_eq!(st.hit_bytes, 4096);
}

#[test]
fn a_write_during_a_fill_keeps_the_fill_out_of_the_cache() {
    let (nas, ssd) = setup(4, 8, 4096);
    let (e, _) = open(&nas, &ssd);
    let e = Arc::new(e);
    nas.set_delay(Duration::from_millis(100));
    let reader = {
        let e = e.clone();
        thread::spawn(move || {
            let mut b = vec![0u8; 4096];
            e.read(0, &mut b).unwrap();
            b
        })
    };
    thread::sleep(Duration::from_millis(30));
    // Lands on the NAS while the reader's fetch of the unit is in flight.
    e.write(4096, &[0x77; 4096], false).unwrap();
    reader.join().unwrap();
    nas.set_delay(Duration::ZERO);
    let st = e.stats();
    assert_eq!(st.fills_dropped, 1, "{st:?}");
    let mut b = vec![0u8; 4096];
    e.read(4096, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 0x77));
}

#[test]
fn a_fill_inside_a_slow_write_is_not_cached() {
    let (nas, ssd) = setup(4, 8, 4096);
    let (e, _) = open(&nas, &ssd);
    let e = Arc::new(e);
    nas.set_delay(Duration::from_millis(100));
    // An unaligned write reads, merges and writes its NAS sector: two slow
    // NAS operations, so it starts before the read below and ends after it.
    let writer = {
        let e = e.clone();
        thread::spawn(move || e.write(512, &[0x44; 512], false).unwrap())
    };
    thread::sleep(Duration::from_millis(30));
    let mut b = vec![0u8; 4096];
    e.read(0, &mut b).unwrap();
    writer.join().unwrap();
    nas.set_delay(Duration::ZERO);
    assert_eq!(e.stats().fills_dropped, 1, "{:?}", e.stats());
    e.read(0, &mut b).unwrap();
    assert!(b[512..1024].iter().all(|&x| x == 0x44), "the cache kept data the write replaced");
}

/// Wraps a device and simulates a power loss after a given number of
/// writes and flushes: unflushed writes survive or not at random, and every
/// later operation fails.
struct PowerCut {
    inner: Arc<MemStorage>,
    ops: AtomicUsize,
    limit: AtomicUsize,
    cut: AtomicBool,
    seed: Mutex<Rng>,
}

impl PowerCut {
    fn tick(&self) -> io::Result<()> {
        if self.cut.load(SeqCst) {
            return Err(io::Error::other("power is off"));
        }
        let n = self.ops.fetch_add(1, SeqCst);
        if n >= self.limit.load(SeqCst) {
            self.cut.store(true, SeqCst);
            let mut rng = self.seed.lock().unwrap();
            self.inner.power_loss(|_, _, _| rng.below(2) == 0);
            return Err(io::Error::other("power is off"));
        }
        Ok(())
    }
}

impl Storage for PowerCut {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        if self.cut.load(SeqCst) {
            return Err(io::Error::other("power is off"));
        }
        self.inner.read_at(off, buf)
    }
    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.tick()?;
        self.inner.write_at(off, buf)
    }
    fn flush(&self) -> io::Result<()> {
        self.tick()?;
        self.inner.flush()
    }
}

#[test]
fn power_loss_at_any_point_of_open_or_close_never_serves_wrong_data() {
    let size = 8 * MIB;
    let mut warm = 0;
    let mut cold = 0;
    for cut_at in 0..40usize {
        for seed in 1..=3u64 {
            let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + size, 4096));
            let p = ImageParams { image_uuid: image_uuid(), virtual_size: None, label: String::new(), discard: false };
            format_image(&*nas, &p).unwrap();
            let raw = Arc::new(MemStorage::new(4 * MIB + 3 * MIB, 4096).with_volatile_cache());
            create_cache(&*raw, Uuid::from_random([9; 16])).unwrap();
            let mut rng = Rng(seed * 1000 + cut_at as u64);
            let mut model = vec![0u8; size as usize];
            let mut data = vec![0u8; size as usize];
            rng.fill(&mut data);
            nas.write_at(IMAGE_DATA_OFFSET, &data).unwrap();
            model.copy_from_slice(&data);

            // Session 1 fills the cache and closes cleanly.
            let (e, _) = open(&nas, &raw);
            let mut b = vec![0u8; 2 * MIB as usize];
            e.read(0, &mut b).unwrap();
            e.read(0, &mut b).unwrap();
            e.close().unwrap();

            // Session 2 changes data and the cache, and loses power at
            // `cut_at` writes or flushes into its life.
            let cut = Arc::new(PowerCut {
                inner: raw.clone(),
                ops: AtomicUsize::new(0),
                limit: AtomicUsize::new(cut_at),
                cut: AtomicBool::new(false),
                seed: Mutex::new(Rng(seed)),
            });
            if let Ok((e, _)) = Engine::open(nas.clone(), cut.clone(), Options::default()) {
                let mut w = vec![0u8; 256 << 10];
                rng.fill(&mut w);
                let _ = e.write(MIB, &w, false);
                model[MIB as usize..MIB as usize + w.len()].copy_from_slice(&w);
                let _ = e.read(2 * MIB, &mut b);
                let _ = e.read(MIB, &mut b[..1 << 20]);
                let _ = e.read(0, &mut b);
                let _ = e.close();
            }
            if !cut.cut.load(SeqCst) {
                // The cut came after the session; still lose what's unflushed.
                raw.power_loss(|_, _, _| false);
            }

            // Whatever survived, the next start serves correct data.
            let (e, rep) = open(&nas, &raw);
            if rep.warm {
                warm += 1;
            } else {
                cold += 1;
            }
            verify_all(&e, &model);
            e.close().unwrap();
        }
    }
    assert!(warm > 0 && cold > 0, "warm {warm}, cold {cold}");
}
