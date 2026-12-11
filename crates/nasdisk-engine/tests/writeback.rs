//! Write-back tests with writeback running in the background: concurrent
//! I/O, a full log, restarts, power loss on the cache device, NAS and cache
//! device errors, and who may attach a volume. The crash simulator in
//! `src/sim.rs` covers crashes at every single I/O.

use nasdisk_engine::format::{self, ImageState, IMAGE_DATA_OFFSET, IMAGE_DIRTY};
use nasdisk_engine::storage::{MemStorage, Storage};
use nasdisk_engine::{
    create_cache, create_cache_with_log, format_image, Engine, ImageParams, OpenReport, Options, Step, Uuid,
};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;

/// xorshift64*.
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

/// A formatted NAS volume of `virtual_mib` MiB and a cache device of
/// `cache_mib` MiB with a write log of `log_mib` MiB.
fn setup(virtual_mib: u64, cache_mib: u64, log_mib: u64, ssd: MemStorage) -> (Arc<MemStorage>, Arc<MemStorage>) {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + virtual_mib * MIB, 4096));
    let p =
        ImageParams { image_uuid: Uuid::from_random([7; 16]), virtual_size: None, label: "wb".into(), discard: false };
    format_image(&*nas, &p).unwrap();
    assert_eq!(ssd.size(), cache_mib * MIB);
    create_cache_with_log(&ssd, Uuid::from_random([9; 16]), log_mib * MIB).unwrap();
    ssd.flush().unwrap();
    (nas, Arc::new(ssd))
}

/// Writeback timers short enough for tests.
fn fast() -> Options {
    Options {
        verify_interval: Duration::from_millis(20),
        idle_verify: Duration::from_millis(2),
        writeback_flush_interval: Duration::from_millis(1),
        ..Options::default()
    }
}

fn open_with(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>, opts: Options) -> (Arc<Engine>, OpenReport) {
    let (e, rep) = Engine::open(nas.clone() as Arc<dyn Storage>, ssd.clone() as Arc<dyn Storage>, opts).unwrap();
    assert!(rep.write_back && e.write_back());
    (Arc::new(e), rep)
}

fn open(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>) -> (Arc<Engine>, OpenReport) {
    open_with(nas, ssd, fast())
}

fn nas_contents(nas: &MemStorage, size: u64) -> Vec<u8> {
    let mut b = vec![0u8; size as usize];
    nas.read_at(IMAGE_DATA_OFFSET, &mut b).unwrap();
    b
}

fn image_dirty(nas: &MemStorage) -> bool {
    match format::read_image(nas).unwrap() {
        ImageState::Formatted { header, .. } => header.flags & IMAGE_DIRTY != 0,
        ImageState::Blank => panic!("blank volume"),
    }
}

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

/// A test thread calling `writeback_step` until stopped, so that a test can
/// stop writeback before simulating a crash.
struct Driver {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Driver {
    fn start(e: &Arc<Engine>) -> Driver {
        let (e, stop) = (e.clone(), Arc::new(AtomicBool::new(false)));
        let s = stop.clone();
        let handle = thread::spawn(move || {
            while !s.load(SeqCst) {
                match e.writeback_step() {
                    Ok(Step::Sent | Step::Flushed | Step::Verified) => {}
                    _ => thread::sleep(Duration::from_millis(1)),
                }
            }
        });
        Driver { stop, handle: Some(handle) }
    }

    fn stop(mut self) {
        self.stop.store(true, SeqCst);
        self.handle.take().unwrap().join().unwrap();
    }
}

/// Waits until writeback has sent and verified everything.
fn wait_written_back(e: &Engine, limit: Duration) {
    let t0 = Instant::now();
    loop {
        let log = e.stats().log;
        if log.unsent == 0 && log.unverified == 0 && log.dirty_bytes == 0 {
            return;
        }
        assert!(t0.elapsed() < limit, "writeback did not finish: {log:?}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn random_operations_with_writeback_running_match_a_model_across_restarts() {
    let size = 16 * MIB;
    let (nas, ssd) = setup(16, 8, 2, MemStorage::new(8 * MIB, 4096));
    let mut model = vec![0u8; size as usize];
    let mut rng = Rng(0x5eed_0bad_cafe_f00d);
    let (mut e, _) = open(&nas, &ssd);
    e.start_writeback().unwrap();
    for op in 1..=3000u32 {
        let (off, len) = random_range(&mut rng, size);
        let r = off as usize..(off + len) as usize;
        match rng.below(10) {
            0..=3 => {
                let mut b = vec![0u8; len as usize];
                e.read(off, &mut b).unwrap();
                assert!(b == model[r], "read of {len} at {off} differs (op {op})");
            }
            4..=7 => {
                let mut b = vec![0u8; len as usize];
                rng.fill(&mut b);
                e.write(off, &b, rng.below(10) == 0).unwrap();
                model[r].copy_from_slice(&b);
            }
            // Write-back TRIMs read as zeros, to the byte.
            8 => {
                e.unmap(off, len).unwrap();
                model[r].fill(0);
            }
            _ => e.flush().unwrap(),
        }
        if op % 600 == 0 && op < 3000 {
            e.close().unwrap();
            let (e2, rep) = open(&nas, &ssd);
            assert!(rep.warm, "{}", rep.cold_reason);
            e = e2;
            verify_all(&e, &model);
            e.start_writeback().unwrap();
        }
    }
    verify_all(&e, &model);
    e.drain().unwrap();
    assert!(nas_contents(&nas, size) == model, "the NAS differs after writing everything back");
    let st = e.stats();
    assert!(st.wb_batches > 0 && st.wb_verifies > 0 && st.log_flushes > 0, "{st:?}");
    assert_eq!((st.log.unsent, st.log.unverified, st.log.dirty_bytes), (0, 0, 0), "{:?}", st.log);
    e.close().unwrap();
    assert!(!image_dirty(&nas), "a close with an empty log releases the volume");
}

#[test]
fn concurrent_io_with_a_tiny_log_survives_a_crash() {
    const THREADS: usize = 8;
    let size = 4 * MIB;
    let (nas, ssd) = setup(4, 6, 1, MemStorage::new(6 * MIB, 4096));
    nas.set_delay(Duration::from_micros(20));
    let opts = Options { writeback_parallel: 8, ..fast() };
    let (e, _) = open_with(&nas, &ssd, opts.clone());
    let driver = Driver::start(&e);
    let blocks = (size / 4096) as usize;
    // Thread t owns the 4 KiB blocks whose index is t modulo THREADS, so
    // neighbours share fetch units, lines, records and batches.
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let e = e.clone();
            thread::spawn(move || {
                let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ ((t as u64 + 1) * 0x1000_0001));
                let mine: Vec<usize> = (0..blocks).filter(|b| b % THREADS == t).collect();
                let mut model: Vec<u64> = vec![0; mine.len()];
                let expect = |v: u64| -> Vec<u8> {
                    let mut b = vec![0u8; 4096];
                    if v != 0 {
                        for c in b.chunks_mut(8) {
                            c.copy_from_slice(&v.to_le_bytes());
                        }
                    }
                    b
                };
                for i in 0..3000u64 {
                    let k = rng.below(mine.len() as u64) as usize;
                    let blk = mine[k] as u64;
                    match rng.below(20) {
                        0..=7 => {
                            let v = ((t as u64) << 48) | (i + 1);
                            e.write(blk * 4096, &expect(v), rng.below(50) == 0).unwrap();
                            model[k] = v;
                        }
                        8 => {
                            e.unmap(blk * 4096, 4096).unwrap();
                            model[k] = 0;
                        }
                        9 => e.flush().unwrap(),
                        10..=15 => {
                            let mut b = vec![0u8; 4096];
                            e.read(blk * 4096, &mut b).unwrap();
                            assert!(b == expect(model[k]), "thread {t} block {blk} is stale");
                        }
                        _ => {
                            let len = (1 + rng.below(64)) * 4096;
                            let off = rng.below((size - len) / 4096 + 1) * 4096;
                            let mut b = vec![0u8; len as usize];
                            e.read(off, &mut b).unwrap();
                            for (j, &mb) in mine.iter().enumerate() {
                                let o = mb as u64 * 4096;
                                if o >= off && o < off + len {
                                    let s = (o - off) as usize;
                                    assert!(b[s..s + 4096] == expect(model[j]), "thread {t} block {mb} is stale");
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
    assert!(st.log_waits > 0, "a 1 MiB log must have filled up: {st:?}");
    // A crash: writeback stops, no close. The cache device keeps every
    // write it acknowledged, so nothing is lost.
    driver.stop();
    drop(e);
    let (e, rep) = open_with(&nas, &ssd, opts);
    assert!(!rep.warm);
    verify_all(&e, &model);
    e.drain().unwrap();
    assert!(nas_contents(&nas, size) == model);
    e.close().unwrap();
}

#[test]
fn writes_wait_for_log_space_and_all_reach_the_nas() {
    let size = 8 * MIB;
    let (nas, ssd) = setup(8, 6, 1, MemStorage::new(6 * MIB, 4096));
    nas.set_delay(Duration::from_micros(50));
    let (e, _) = open(&nas, &ssd);
    e.start_writeback().unwrap();
    let mut model = vec![0u8; size as usize];
    let mut rng = Rng(77);
    // 32 MiB through a 1 MiB log, in writes larger than a record may be.
    for _ in 0..64 {
        let len = 512 << 10;
        let off = rng.below((size - len) / 4096 + 1) * 4096;
        let mut b = vec![0u8; len as usize];
        rng.fill(&mut b);
        e.write(off, &b, false).unwrap();
        model[off as usize..(off + len) as usize].copy_from_slice(&b);
    }
    e.flush().unwrap();
    verify_all(&e, &model);
    wait_written_back(&e, Duration::from_secs(20));
    assert!(nas_contents(&nas, size) == model);
    let st = e.stats();
    assert!(st.log_waits > 0 && st.log_records >= 128, "{st:?}");
    e.close().unwrap();
    assert!(!image_dirty(&nas));
}

#[test]
fn flushed_and_fua_writes_survive_losing_the_cache_devices_write_cache() {
    for keep_unflushed in [false, true] {
        let (nas, ssd) = setup(4, 8, 2, MemStorage::new(8 * MIB, 4096).with_volatile_cache());
        let (e, _) = open(&nas, &ssd);
        // No writeback: the data stays in the log.
        e.write(0, &[1u8; 8192], false).unwrap();
        e.flush().unwrap();
        e.write(MIB, &[2u8; 4096], true).unwrap();
        e.write(2 * MIB, &[3u8; 4096], false).unwrap();
        assert!(ssd.unflushed_writes() > 0);
        drop(e);
        ssd.power_loss(|_, _, _| keep_unflushed);
        let (e, rep) = open(&nas, &ssd);
        assert_eq!(rep.log_records, if keep_unflushed { 3 } else { 2 }, "{rep:?}");
        let mut b = vec![0u8; 8192];
        e.read(0, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 1), "a flushed write was lost");
        e.read(MIB, &mut b[..4096]).unwrap();
        assert!(b[..4096].iter().all(|&x| x == 2), "a FUA write was lost");
        e.read(2 * MIB, &mut b[..4096]).unwrap();
        let want = if keep_unflushed { 3 } else { 0 };
        assert!(b[..4096].iter().all(|&x| x == want));
        assert!(nas_contents(&nas, 4 * MIB).iter().all(|&x| x == 0), "nothing was written back");
        e.drain().unwrap();
        let n = nas_contents(&nas, 4 * MIB);
        assert!(n[..8192].iter().all(|&x| x == 1) && n[MIB as usize..MIB as usize + 4096].iter().all(|&x| x == 2));
        e.close().unwrap();
    }
}

#[test]
fn a_close_keeps_the_log_and_the_next_start_writes_it_back() {
    let (nas, ssd) = setup(4, 8, 2, MemStorage::new(8 * MIB, 4096));
    let (e, _) = open(&nas, &ssd);
    e.write(4096, &[9u8; 65536], false).unwrap();
    e.unmap(MIB, 4096).unwrap();
    e.close().unwrap();
    assert!(image_dirty(&nas), "data not yet on the NAS keeps the volume dirty");
    let (e, rep) = open(&nas, &ssd);
    assert!(rep.warm, "{}", rep.cold_reason);
    assert_eq!((rep.log_records, rep.log_dirty_bytes), (2, 65536 + 4096));
    let mut b = vec![0u8; 65536];
    e.read(4096, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 9));
    e.start_writeback().unwrap();
    wait_written_back(&e, Duration::from_secs(10));
    assert!(nas_contents(&nas, 4 * MIB)[4096..4096 + 65536].iter().all(|&x| x == 9));
    e.close().unwrap();
    assert!(!image_dirty(&nas));
}

#[test]
fn a_volume_with_data_in_a_log_is_refused_by_other_caches() {
    let (nas, ssd) = setup(4, 8, 2, MemStorage::new(8 * MIB, 4096));
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[5u8; 4096], false).unwrap();
    drop(e); // a crash
    let other = Arc::new(MemStorage::new(8 * MIB, 4096));
    create_cache(&*other, Uuid::from_random([3; 16])).unwrap();
    let err = Engine::open(nas.clone() as Arc<dyn Storage>, other.clone() as Arc<dyn Storage>, Options::default())
        .err()
        .expect("another cache must not attach a dirty volume");
    assert!(err.to_string().contains("has not reached the NAS"), "{err}");
    // The owner writes everything back and releases the volume.
    let (e, rep) = open(&nas, &ssd);
    assert_eq!(rep.log_records, 1);
    e.drain().unwrap();
    e.close().unwrap();
    assert!(!image_dirty(&nas));
    let (e, rep) =
        Engine::open(nas.clone() as Arc<dyn Storage>, other as Arc<dyn Storage>, Options::default()).unwrap();
    assert!(!rep.write_back);
    let mut b = vec![0u8; 4096];
    e.read(0, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 5));
    e.close().unwrap();
    // The first cache's copy is stale now: its next start is cold, and its
    // log is empty, so it may attach again.
    let (_, rep) = open(&nas, &ssd);
    assert!(!rep.warm);
}

#[test]
fn writeback_retries_while_the_nas_fails() {
    let (nas, ssd) = setup(4, 8, 2, MemStorage::new(8 * MIB, 4096));
    let (e, _) = open(&nas, &ssd);
    e.start_writeback().unwrap();
    nas.faults.fail_writes.store(true, SeqCst);
    e.write(0, &[7u8; 1 << 20], false).unwrap();
    e.flush().unwrap();
    let t0 = Instant::now();
    while e.stats().wb_errors < 2 {
        assert!(t0.elapsed() < Duration::from_secs(10), "writeback never tried");
        thread::sleep(Duration::from_millis(5));
    }
    // Reads and writes carry on from the log meanwhile.
    let mut b = vec![0u8; 1 << 20];
    e.read(0, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 7));
    assert!(nas_contents(&nas, 4 * MIB).iter().all(|&x| x == 0));
    nas.faults.fail_writes.store(false, SeqCst);
    wait_written_back(&e, Duration::from_secs(30));
    assert!(nas_contents(&nas, 4 * MIB)[..1 << 20].iter().all(|&x| x == 7));
    e.close().unwrap();
}

#[test]
fn a_failed_log_write_stops_the_log_but_keeps_what_was_logged() {
    let (nas, ssd) = setup(4, 8, 2, MemStorage::new(8 * MIB, 4096));
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[1u8; 4096], false).unwrap();
    ssd.faults.fail_writes.store(true, SeqCst);
    assert!(e.write(4096, &[2u8; 4096], false).is_err());
    ssd.faults.fail_writes.store(false, SeqCst);
    assert!(e.write(8192, &[3u8; 4096], false).is_err(), "no writes after a failed record");
    assert!(e.flush().is_err());
    let mut b = vec![0u8; 4096];
    e.read(0, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 1));
    e.close().unwrap();
    // The next start finds the record before the failed one.
    let (e, rep) = open(&nas, &ssd);
    assert_eq!(rep.log_records, 1);
    let mut b = vec![0u8; 12288];
    e.read(0, &mut b).unwrap();
    assert!(b[..4096].iter().all(|&x| x == 1) && b[4096..].iter().all(|&x| x == 0));
    e.write(4096, &[4u8; 4096], false).unwrap();
    e.drain().unwrap();
    let n = nas_contents(&nas, 12288);
    assert!(n[..4096].iter().all(|&x| x == 1) && n[4096..8192].iter().all(|&x| x == 4));
    e.close().unwrap();
}

#[test]
fn small_writes_into_shared_nas_sectors_are_merged_by_writeback() {
    const THREADS: u64 = 8;
    let (nas, ssd) = setup(2, 8, 2, MemStorage::new(8 * MIB, 4096));
    nas.set_delay(Duration::from_micros(20));
    let (e, _) = open_with(&nas, &ssd, Options { writeback_parallel: 8, ..fast() });
    e.start_writeback().unwrap();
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
                    if i % 10 == 0 {
                        e.flush().unwrap();
                    }
                    let mut b = vec![0u8; 4096];
                    e.read(sector * 4096, &mut b).unwrap();
                    assert!(b[(t * 512) as usize..((t + 1) * 512) as usize].iter().all(|&x| x == v));
                }
                last
            })
        })
        .collect();
    let lasts: Vec<[u8; 16]> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    e.flush().unwrap();
    nas.set_delay(Duration::ZERO);
    wait_written_back(&e, Duration::from_secs(30));
    let n = nas_contents(&nas, 16 * 4096);
    for (t, last) in lasts.iter().enumerate() {
        for (s, &v) in last.iter().enumerate() {
            let at = s * 4096 + t * 512;
            assert!(n[at..at + 512].iter().all(|&x| x == v), "thread {t} sector {s} on the NAS");
        }
    }
    assert!(e.stats().wb_rmw_reads > 0);
    e.close().unwrap();
}

/// A cache device for a crash of the nasdisk process while Windows keeps
/// running. Once killed it takes no more I/O, but what reached it stays (no
/// power is lost). Each write waits a random moment before it lands, so
/// writes land out of order and a kill finds some still on their way: those
/// never land.
struct Killable {
    mem: Arc<MemStorage>,
    killed: AtomicBool,
    rng: Mutex<Rng>,
}

impl Killable {
    fn gate(&self) -> io::Result<()> {
        if self.killed.load(SeqCst) {
            return Err(io::Error::other("the process was killed"));
        }
        Ok(())
    }
}

impl Storage for Killable {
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
        let us = self.rng.lock().unwrap().below(300);
        thread::sleep(Duration::from_micros(us));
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

/// A 4 KiB block filled with `v` (zeros for 0).
fn block_of(v: u64) -> Vec<u8> {
    let mut b = vec![0u8; 4096];
    if v != 0 {
        for c in b.chunks_mut(8) {
            c.copy_from_slice(&v.to_le_bytes());
        }
    }
    b
}

#[test]
fn a_killed_process_loses_no_acknowledged_write() {
    // Unlike a power cut, a crash of the nasdisk process leaves Windows
    // running with its view of the disk, and the initiator resends only the
    // commands that had not completed. So every write that completed must
    // read back after the restart, flushed or not, although records are
    // written in parallel and recovery replays only the unbroken start of
    // the log.
    const THREADS: usize = 8;
    let size = 4 * MIB;
    let blocks = (size / 4096) as usize;
    for round in 0..12u64 {
        let (nas, mem) = setup(4, 8, 4, MemStorage::new(8 * MIB, 4096));
        let ssd =
            Arc::new(Killable { mem: mem.clone(), killed: AtomicBool::new(false), rng: Mutex::new(Rng(round + 1)) });
        let (e, _) = Engine::open(nas.clone() as Arc<dyn Storage>, ssd.clone() as Arc<dyn Storage>, fast()).unwrap();
        let e = Arc::new(e);
        let driver = Driver::start(&e);
        let writers: Vec<_> = (0..THREADS)
            .map(|t| {
                let e = e.clone();
                thread::spawn(move || {
                    let mut rng = Rng(0x51ed ^ (round << 8) ^ (t as u64 + 1));
                    let mine: Vec<usize> = (0..blocks).filter(|b| b % THREADS == t).collect();
                    // Per block: the last acknowledged value, and the value
                    // of the write the kill cut short (it may have landed).
                    let mut acked = vec![0u64; mine.len()];
                    let mut cut = vec![None; mine.len()];
                    for i in 0u64.. {
                        let k = rng.below(mine.len() as u64) as usize;
                        let v = ((t as u64 + 1) << 48) | (i + 1);
                        match e.write(mine[k] as u64 * 4096, &block_of(v), false) {
                            Ok(()) => acked[k] = v,
                            Err(_) => {
                                cut[k] = Some(v);
                                break;
                            }
                        }
                        if i % 64 == 63 {
                            let _ = e.flush();
                        }
                    }
                    (mine, acked, cut)
                })
            })
            .collect();
        thread::sleep(Duration::from_millis(5 + 3 * round));
        ssd.killed.store(true, SeqCst);
        let results: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
        driver.stop();
        // No close: the process is gone. serve starts again on the devices.
        drop(e);
        let (e, rep) = Engine::open(nas.clone() as Arc<dyn Storage>, mem.clone() as Arc<dyn Storage>, fast()).unwrap();
        assert!(rep.write_back && !rep.warm);
        let mut writes = 0;
        for (mine, acked, cut) in &results {
            writes += acked.iter().filter(|&&v| v != 0).count();
            for (k, &blk) in mine.iter().enumerate() {
                let mut b = vec![0u8; 4096];
                e.read(blk as u64 * 4096, &mut b).unwrap();
                let found = u64::from_le_bytes(b[..8].try_into().unwrap());
                let fine = b == block_of(acked[k]) || cut[k].is_some_and(|c| b == block_of(c));
                assert!(
                    fine,
                    "round {round}: block {blk} reads {found:#x}, but write {:#x} to it was acknowledged{}",
                    acked[k],
                    cut[k].map_or(String::new(), |c| format!(" (and {c:#x} was cut short)"))
                );
            }
        }
        assert!(writes > 0, "round {round}: no write completed before the kill");
        e.drain().unwrap();
        e.close().unwrap();
    }
}

/// A NAS volume whose data writes, flushes and reads of one range are slow,
/// and that counts the data writes running at once: in all, while a flush
/// runs, and while a slow read runs.
struct Slow {
    mem: Arc<MemStorage>,
    write_us: AtomicU64,
    flush_us: AtomicU64,
    read_us: AtomicU64,
    /// Reads that overlap these bytes take `read_us`.
    slow: (u64, u64),
    flushing: AtomicU64,
    /// When the slow read running now began.
    reading: Mutex<Option<Instant>>,
    writes_now: AtomicU64,
    max_writes: AtomicU64,
    writes_during_flush: AtomicU64,
    writes_during_read: AtomicU64,
    /// Most data writes running at once while a slow read runs, counted
    /// from `settle` after it began (writes begun before it have ended).
    max_writes_during_read: AtomicU64,
    settle: Duration,
}

impl Slow {
    fn new(mem: Arc<MemStorage>, slow: (u64, u64)) -> Arc<Slow> {
        Arc::new(Slow {
            mem,
            write_us: AtomicU64::new(0),
            flush_us: AtomicU64::new(0),
            read_us: AtomicU64::new(0),
            slow,
            flushing: AtomicU64::new(0),
            reading: Mutex::new(None),
            writes_now: AtomicU64::new(0),
            max_writes: AtomicU64::new(0),
            writes_during_flush: AtomicU64::new(0),
            writes_during_read: AtomicU64::new(0),
            max_writes_during_read: AtomicU64::new(0),
            settle: Duration::from_millis(50),
        })
    }

    fn open(self: &Arc<Self>, ssd: &Arc<MemStorage>, opts: Options) -> Arc<Engine> {
        let (e, rep) = Engine::open(self.clone() as Arc<dyn Storage>, ssd.clone() as Arc<dyn Storage>, opts).unwrap();
        assert!(rep.write_back);
        Arc::new(e)
    }

    fn sleep(us: &AtomicU64) {
        let us = us.load(SeqCst);
        if us > 0 {
            thread::sleep(Duration::from_micros(us));
        }
    }
}

impl Storage for Slow {
    fn size(&self) -> u64 {
        self.mem.size()
    }

    fn sector_size(&self) -> u32 {
        self.mem.sector_size()
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        if off < self.slow.1 && self.slow.0 < off + buf.len() as u64 {
            *self.reading.lock().unwrap() = Some(Instant::now());
            Slow::sleep(&self.read_us);
            *self.reading.lock().unwrap() = None;
        }
        self.mem.read_at(off, buf)
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        if off < IMAGE_DATA_OFFSET {
            // The volume header, which verifies write.
            return self.mem.write_at(off, buf);
        }
        let now = self.writes_now.fetch_add(1, SeqCst) + 1;
        self.max_writes.fetch_max(now, SeqCst);
        if self.flushing.load(SeqCst) > 0 {
            self.writes_during_flush.fetch_add(1, SeqCst);
        }
        if let Some(t) = *self.reading.lock().unwrap() {
            self.writes_during_read.fetch_add(1, SeqCst);
            if t.elapsed() >= self.settle {
                self.max_writes_during_read.fetch_max(now, SeqCst);
            }
        }
        Slow::sleep(&self.write_us);
        let r = self.mem.write_at(off, buf);
        self.writes_now.fetch_sub(1, SeqCst);
        r
    }

    fn flush(&self) -> io::Result<()> {
        self.flushing.fetch_add(1, SeqCst);
        Slow::sleep(&self.flush_us);
        let r = self.mem.flush();
        self.flushing.fetch_sub(1, SeqCst);
        r
    }

    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        self.mem.trim(off, len)
    }
}

/// Writes `count` random 64 KiB blocks to distinct places of the first
/// `area` bytes (a multiple of 64 KiB), flushing every 16, into `model`.
fn write_scattered(e: &Engine, rng: &mut Rng, area: u64, count: usize, model: &mut [u8]) {
    const BLOCK: u64 = 64 << 10;
    let mut order: Vec<u64> = (0..area / BLOCK).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below(i as u64 + 1) as usize);
    }
    assert!(count <= order.len());
    let mut b = vec![0u8; BLOCK as usize];
    for (i, &k) in order[..count].iter().enumerate() {
        rng.fill(&mut b);
        e.write(k * BLOCK, &b, false).unwrap();
        model[(k * BLOCK) as usize..((k + 1) * BLOCK) as usize].copy_from_slice(&b);
        if i % 16 == 15 {
            e.flush().unwrap();
        }
    }
    e.flush().unwrap();
}

#[test]
fn writeback_keeps_sending_while_the_nas_flushes() {
    // Each NAS flush takes 200 ms. Writeback sends on meanwhile: a flush
    // makes durable only what was sent before it began, so it may run while
    // later data goes out.
    let size = 64 * MIB;
    let (mem, ssd) = setup(64, 16, 8, MemStorage::new(16 * MIB, 4096));
    let nas = Slow::new(mem.clone(), (0, 0));
    nas.write_us.store(1000, SeqCst);
    nas.flush_us.store(200_000, SeqCst);
    let e = nas.open(&ssd, Options { writeback_batch: 256 << 10, ..fast() });
    e.start_writeback().unwrap();
    let mut model = vec![0u8; size as usize];
    // 24 MiB through an 8 MiB log.
    write_scattered(&e, &mut Rng(11), size, 384, &mut model);
    wait_written_back(&e, Duration::from_secs(60));
    let st = e.stats();
    assert!(nas.writes_during_flush.load(SeqCst) > 0, "nothing was sent while the NAS flushed: {st:?}");
    assert!(st.wb_verifies >= 3 && st.log_waits > 0, "{st:?}");
    // The timing counters.
    assert!(st.wb_flush_ns >= st.wb_verifies * 150_000_000, "{st:?}");
    assert!(st.wb_verify_ns >= st.wb_flush_ns && st.wb_send_ns > 0, "{st:?}");
    assert!(nas_contents(&mem, size) == model);
    verify_all(&e, &model);
    e.close().unwrap();
}

#[test]
fn writeback_holds_back_while_reads_wait_for_the_nas() {
    let size = 64 * MIB;
    // Nothing is written here, so reads of it go to the NAS: 600 ms each.
    let slow = (IMAGE_DATA_OFFSET + 48 * MIB, IMAGE_DATA_OFFSET + 64 * MIB);
    let (mem, ssd) = setup(64, 64, 32, MemStorage::new(64 * MIB, 4096));
    let nas = Slow::new(mem.clone(), slow);
    nas.write_us.store(3000, SeqCst);
    nas.read_us.store(600_000, SeqCst);
    let e = nas.open(&ssd, Options { writeback_batch: 512 << 10, ..fast() });
    let mut model = vec![0u8; size as usize];
    let mut rng = Rng(23);
    // Without reads waiting, writeback keeps up to `writeback_parallel`
    // (8) writes in flight.
    write_scattered(&e, &mut rng, 16 * MIB, 128, &mut model);
    e.start_writeback().unwrap();
    wait_written_back(&e, Duration::from_secs(30));
    let most = nas.max_writes.load(SeqCst);
    assert!(most > 2, "only {most} NAS writes ran at once");
    // With a read waiting for the NAS (and the log less than 3/4 full), at
    // most 2, but writeback goes on.
    let reader = {
        let e = e.clone();
        thread::spawn(move || {
            let mut b = vec![1u8; 64 << 10];
            e.read(48 * MIB, &mut b).unwrap();
            assert!(b.iter().all(|&x| x == 0));
        })
    };
    let t0 = Instant::now();
    while nas.reading.lock().unwrap().is_none() {
        assert!(t0.elapsed() < Duration::from_secs(10), "the read never reached the NAS");
        thread::sleep(Duration::from_millis(1));
    }
    write_scattered(&e, &mut rng, 40 * MIB, 192, &mut model);
    reader.join().unwrap();
    let (during, most) = (nas.writes_during_read.load(SeqCst), nas.max_writes_during_read.load(SeqCst));
    assert!(during > 0, "writeback stopped while the read waited");
    assert!(most <= 2, "{most} NAS writes ran at once while a read waited");
    wait_written_back(&e, Duration::from_secs(30));
    assert!(nas_contents(&mem, size) == model);
    e.close().unwrap();
}

#[test]
fn written_back_data_is_read_from_the_cache() {
    let size = 4 * MIB;
    for cache_writes in [true, false] {
        let (nas, ssd) = setup(16, 32, 8, MemStorage::new(32 * MIB, 4096));
        let (e, _) = open_with(&nas, &ssd, Options { cache_writes, ..fast() });
        let mut model = vec![0u8; size as usize];
        Rng(5).fill(&mut model);
        for (i, c) in model.chunks(256 << 10).enumerate() {
            e.write(i as u64 * (256 << 10), c, false).unwrap();
        }
        e.flush().unwrap();
        e.start_writeback().unwrap();
        wait_written_back(&e, Duration::from_secs(20));
        let before = e.stats();
        verify_all(&e, &model);
        let d = e.stats().since(&before);
        if cache_writes {
            assert_eq!((d.nas_read_bytes, d.hit_bytes), (0, size), "{d:?}");
            assert!(d.wb_cache_bytes == 0 && before.wb_cache_bytes >= size, "{before:?}");
        } else {
            assert!(d.nas_read_bytes >= size && before.wb_cache_bytes == 0, "{d:?}");
        }
        e.close().unwrap();
        // The copies are part of the saved cache map.
        let (e, rep) = open_with(&nas, &ssd, Options { cache_writes, ..fast() });
        assert!(rep.warm, "{}", rep.cold_reason);
        let before = e.stats();
        verify_all(&e, &model);
        let d = e.stats().since(&before);
        assert_eq!((d.nas_read_bytes, d.hit_bytes), (0, size), "{d:?}");
        e.close().unwrap();
    }
}

#[test]
fn a_trim_the_nas_refuses_is_written_back_as_zeros() {
    let (nas, ssd) = setup(4, 8, 2, MemStorage::new(8 * MIB, 4096));
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[7u8; 256 << 10], false).unwrap();
    e.drain().unwrap();
    nas.faults.fail_trims.store(true, SeqCst);
    // A write and then a trim over it: writeback sends only the trim. If
    // the NAS kept its old data there, it would hold data older than the
    // write, which the disk never held after it.
    e.write(64 << 10, &[8u8; 64 << 10], false).unwrap();
    e.unmap(0, 192 << 10).unwrap();
    e.drain().unwrap();
    let n = nas_contents(&nas, 256 << 10);
    assert!(n[..192 << 10].iter().all(|&x| x == 0), "the NAS kept data the trim covered");
    assert!(n[192 << 10..].iter().all(|&x| x == 7));
    let st = e.stats();
    assert!(st.trim_errors > 0 && st.wb_trims == 0 && st.wb_errors == 0, "{st:?}");
    let mut b = vec![1u8; 256 << 10];
    e.read(0, &mut b).unwrap();
    assert!(b == n);
    e.close().unwrap();
}
