//! Phase 3 safety: volumes rolled back to a snapshot, and a NAS that stops
//! answering. The crash simulator in `src/sim.rs` covers NAS outages,
//! removals, hidden restarts and rollbacks at every single I/O; these tests
//! run the real threads and deadlines.

use nasdisk_engine::format::IMAGE_DATA_OFFSET;
use nasdisk_engine::storage::{MemStorage, Storage};
use nasdisk_engine::{
    create_cache_with_log, discard_cache, fault_of, format_image, pending_log, Engine, Fault, ImageParams, LinkState,
    OpenReport, Options, Uuid,
};
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;
const MS: Duration = Duration::from_millis(1);

/// A formatted NAS volume of `virtual_mib` MiB and a cache device of
/// `cache_mib` MiB with a write log of `log_mib` MiB (0: write-through).
fn setup(virtual_mib: u64, cache_mib: u64, log_mib: u64) -> (Arc<MemStorage>, Arc<MemStorage>) {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + virtual_mib * MIB, 4096));
    let p =
        ImageParams { image_uuid: Uuid::from_random([7; 16]), virtual_size: None, label: "hd".into(), discard: false };
    format_image(&*nas, &p).unwrap();
    let ssd = Arc::new(MemStorage::new(cache_mib * MIB, 4096));
    create_cache_with_log(&*ssd, Uuid::from_random([9; 16]), log_mib * MIB).unwrap();
    (nas, ssd)
}

fn fast() -> Options {
    Options {
        verify_interval: 20 * MS,
        idle_verify: 2 * MS,
        writeback_flush_interval: MS,
        nas_probe_interval: 10 * MS,
        ..Options::default()
    }
}

fn open(nas: Arc<dyn Storage>, ssd: &Arc<MemStorage>, opts: Options) -> io::Result<(Arc<Engine>, OpenReport)> {
    Engine::open(nas, ssd.clone() as Arc<dyn Storage>, opts).map(|(e, r)| (Arc::new(e), r))
}

/// The whole NAS volume, header included, as a snapshot would keep it.
fn snapshot(nas: &MemStorage) -> Vec<u8> {
    let mut b = vec![0u8; nas.size() as usize];
    nas.read_at(0, &mut b).unwrap();
    b
}

fn roll_back(nas: &MemStorage, snap: &[u8]) {
    nas.write_at(0, snap).unwrap();
    nas.flush().unwrap();
}

fn read(e: &Engine, off: u64, len: usize) -> Vec<u8> {
    let mut b = vec![0u8; len];
    e.read(off, &mut b).unwrap();
    b
}

fn all(b: &[u8], v: u8) -> bool {
    b.iter().all(|&x| x == v)
}

#[test]
fn a_rolled_back_volume_is_refused_while_the_log_holds_data_and_used_after_a_discard() {
    let (nas, ssd) = setup(4, 8, 2);
    let (e, _) = open(nas.clone(), &ssd, fast()).unwrap();
    e.write(0, &[1u8; 4096], false).unwrap();
    e.drain().unwrap();
    let snap = snapshot(&nas);
    e.write(0, &[2u8; 4096], false).unwrap();
    e.drain().unwrap();
    e.write(4096, &[3u8; 4096], false).unwrap();
    e.flush().unwrap();
    drop(e); // a crash: the last write is only in the log
    roll_back(&nas, &snap);
    let err = open(nas.clone(), &ssd, fast()).err().expect("a rolled-back volume must be refused");
    assert!(err.to_string().contains("older than this cache"), "{err}");
    assert!(err.to_string().contains("cache-discard"), "{err}");
    // Refusing changed nothing; the log still holds the write.
    let (_, pending) = pending_log(&*ssd).unwrap();
    assert!(pending.records >= 1 && pending.dirty_bytes >= 4096, "{pending:?}");
    let r = discard_cache(&*nas, &*ssd, Uuid::from_random([4; 16])).unwrap();
    assert!(r.released);
    assert_eq!(r.pending, pending);
    // The volume is used as the snapshot left it.
    let (e, rep) = open(nas.clone(), &ssd, fast()).unwrap();
    assert!(!rep.warm);
    assert_eq!(rep.log_records, 0);
    let b = read(&e, 0, 8192);
    assert!(all(&b[..4096], 1) && all(&b[4096..], 0));
    e.close().unwrap();
}

#[test]
fn a_rollback_found_with_an_empty_log_starts_the_cache_cold() {
    let (nas, ssd) = setup(4, 8, 2);
    let (e, _) = open(nas.clone(), &ssd, fast()).unwrap();
    e.write(0, &[1u8; 4096], false).unwrap();
    e.drain().unwrap();
    let snap = snapshot(&nas);
    e.write(0, &[2u8; 4096], false).unwrap();
    e.drain().unwrap();
    assert!(all(&read(&e, 0, 4096), 2)); // now in the read cache
    e.close().unwrap();
    roll_back(&nas, &snap);
    let (e, rep) = open(nas.clone(), &ssd, fast()).unwrap();
    assert!(!rep.warm);
    assert!(rep.cold_reason.contains("older"), "{}", rep.cold_reason);
    assert!(all(&read(&e, 0, 4096), 1), "the snapshot's data, not the cache's");
    e.close().unwrap();
}

#[test]
fn a_write_through_cache_starts_cold_after_a_rollback_to_a_snapshot_taken_while_attached() {
    let (nas, ssd) = setup(4, 8, 0);
    let (e, _) = open(nas.clone(), &ssd, fast()).unwrap();
    assert!(!e.write_back());
    e.write(0, &[1u8; 4096], false).unwrap();
    e.flush().unwrap();
    let snap = snapshot(&nas);
    e.write(0, &[2u8; 4096], false).unwrap();
    assert!(all(&read(&e, 0, 4096), 2));
    e.close().unwrap();
    roll_back(&nas, &snap);
    let (e, rep) = open(nas.clone(), &ssd, fast()).unwrap();
    assert!(!rep.warm, "a clean close moves the generation on, so the snapshot's is older");
    assert!(all(&read(&e, 0, 4096), 1));
    e.close().unwrap();
}

/// A NAS volume whose requests can be held: they block until released, as
/// Windows holds requests while the NAS connection is down.
struct Held {
    mem: Arc<MemStorage>,
    hold: Mutex<bool>,
    released: Condvar,
}

impl Held {
    fn new(mem: Arc<MemStorage>) -> Arc<Held> {
        Arc::new(Held { mem, hold: Mutex::new(false), released: Condvar::new() })
    }

    fn hold(&self, on: bool) {
        *self.hold.lock().unwrap() = on;
        self.released.notify_all();
    }

    fn gate(&self) {
        let mut h = self.hold.lock().unwrap();
        while *h {
            h = self.released.wait(h).unwrap();
        }
    }
}

impl Storage for Held {
    fn size(&self) -> u64 {
        self.mem.size()
    }
    fn sector_size(&self) -> u32 {
        self.mem.sector_size()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.gate();
        self.mem.read_at(off, buf)
    }
    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.gate();
        self.mem.write_at(off, buf)
    }
    fn flush(&self) -> io::Result<()> {
        self.gate();
        self.mem.flush()
    }
    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        self.gate();
        self.mem.trim(off, len)
    }
}

fn wait_for(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < limit, "timed out waiting for {what}");
        thread::sleep(MS);
    }
}

#[test]
fn reads_that_need_an_unreachable_nas_fail_with_not_ready_in_time_then_at_once() {
    let (mem, ssd) = setup(4, 8, 0);
    let nas = Held::new(mem);
    let opts = Options { nas_wait: 200 * MS, nas_writeback_wait: 200 * MS, nas_fail_fast: 800 * MS, ..fast() };
    let (e, _) = open(nas.clone(), &ssd, opts).unwrap();
    e.start().unwrap();
    nas.hold(true);
    let t0 = Instant::now();
    let mut b = vec![0u8; 4096];
    let err = e.read(0, &mut b).unwrap_err();
    let took = t0.elapsed();
    assert_eq!(fault_of(&err), Some(Fault::NasWaiting), "{err}");
    assert!(took >= 150 * MS && took < 2000 * MS, "took {took:?}");
    assert_eq!(e.link_status().state, LinkState::Down);
    // Writes in write-through mode need the NAS too.
    let err = e.write(0, &[1u8; 4096], false).unwrap_err();
    assert_eq!(fault_of(&err), Some(Fault::NasWaiting), "{err}");
    // Down longer than nas_fail_fast: requests fail at once.
    wait_for("fail-fast", Duration::from_secs(5), || e.link_status().duration >= 800 * MS);
    let t1 = Instant::now();
    let err = e.read(0, &mut b).unwrap_err();
    assert_eq!(fault_of(&err), Some(Fault::NasDown), "{err}");
    assert!(t1.elapsed() < 100 * MS, "took {:?}", t1.elapsed());
    // The NAS answers again: the link comes back by itself.
    nas.hold(false);
    wait_for("the link", Duration::from_secs(5), || e.link_status().state == LinkState::Up);
    e.write(0, &[1u8; 4096], false).unwrap();
    assert!(all(&read(&e, 0, 4096), 1));
    assert!(e.link_status().outages >= 1);
    e.close().unwrap();
}

#[test]
fn writes_fail_with_not_ready_when_the_log_is_full_and_the_nas_does_not_answer() {
    let (mem, ssd) = setup(8, 16, 2);
    let nas = Held::new(mem.clone());
    let opts = Options { nas_wait: 200 * MS, nas_writeback_wait: 200 * MS, ..fast() };
    let (e, _) = open(nas.clone(), &ssd, opts).unwrap();
    e.start().unwrap();
    nas.hold(true);
    // Fill the log: writes complete from the log until it is full.
    let chunk = vec![5u8; 256 << 10];
    let mut written = 0u64;
    let err = loop {
        let t0 = Instant::now();
        match e.write(written, &chunk, false) {
            Ok(()) => written += chunk.len() as u64,
            Err(err) => {
                let took = t0.elapsed();
                assert!(took >= 150 * MS && took < 2000 * MS, "took {took:?}");
                break err;
            }
        }
        assert!(written < 8 * MIB, "a 2 MiB log took all writes with the NAS held");
    };
    assert_eq!(fault_of(&err), Some(Fault::NasWaiting), "{err}");
    assert!(written >= MIB, "only {written} bytes fit in the log");
    // Reads of logged data do not need the NAS.
    assert!(all(&read(&e, 0, 4096), 5));
    // The NAS answers again: writeback empties the log and writes go on.
    nas.hold(false);
    wait_for("writeback", Duration::from_secs(10), || {
        let log = e.stats().log;
        log.unsent == 0 && log.unverified == 0
    });
    e.write(written, &chunk, false).unwrap();
    e.drain().unwrap();
    let mut b = vec![0u8; (written + chunk.len() as u64) as usize];
    mem.read_at(IMAGE_DATA_OFFSET, &mut b).unwrap();
    assert!(all(&b, 5));
    e.close().unwrap();
}
