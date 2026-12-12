//! `nasdisk bench-read`: random reads from a file, made the way `serve`
//! reads its cache file, so the SSD's own speed can be told apart from the
//! rest of the stack (the engine, the iSCSI target and the initiator).
//!
//! It only reads. It may run on the cache file itself while `serve` is
//! stopped (the cache file is readable by administrators only).

use crate::admin::fmt_size;
use crate::{parse_size, value};
use nasdisk_engine::align::AlignedBuf;
use nasdisk_engine::{IoMode, Storage};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Opts {
    threads: usize,
    block: u64,
    span: Option<u64>,
    seconds: u64,
    aligned: bool,
    modes: Vec<IoMode>,
}

pub fn bench_read(args: &[String]) -> Result<(), String> {
    let mut path = None;
    let mut handles = 16usize;
    let mut mode = "both".to_string();
    let mut o = Opts { threads: 8, block: 4096, span: None, seconds: 10, aligned: false, modes: Vec::new() };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let number = |v: &str| v.parse::<u64>().map_err(|_| format!("{a} needs a number"));
        match a.as_str() {
            "--threads" => o.threads = number(value(&mut it, a)?)? as usize,
            "--handles" => handles = number(value(&mut it, a)?)? as usize,
            "--mode" => mode = value(&mut it, a)?.to_string(),
            "--block" => o.block = parse_size(value(&mut it, a)?)?,
            "--span" => o.span = Some(parse_size(value(&mut it, a)?)?),
            "--seconds" => o.seconds = number(value(&mut it, a)?)?,
            "--aligned" => o.aligned = true,
            s if s.starts_with('-') => return Err(format!("unknown option {s:?}")),
            s => {
                if path.replace(s.to_string()).is_some() {
                    return Err("bench-read takes one file".into());
                }
            }
        }
    }
    let path = path.ok_or("bench-read needs a file to read")?;
    if !(1..=256).contains(&o.threads) {
        return Err("--threads must be between 1 and 256".into());
    }
    if !(1..=64).contains(&handles) {
        return Err("--handles must be between 1 and 64".into());
    }
    if o.block == 0 || o.block % 4096 != 0 || o.block > 16 << 20 {
        return Err("--block must be a multiple of 4K, at most 16M".into());
    }
    if !(1..=3600).contains(&o.seconds) {
        return Err("--seconds must be between 1 and 3600".into());
    }
    o.modes = match mode.as_str() {
        "handles" => vec![IoMode::Handles(handles)],
        "overlapped" => vec![IoMode::Overlapped],
        "both" => vec![IoMode::Handles(handles), IoMode::Overlapped],
        _ => return Err("--mode must be handles, overlapped or both".into()),
    };
    if !cfg!(windows) {
        // One file descriptor serves every thread; the modes are the same.
        o.modes.truncate(1);
    }

    let mut first = true;
    for &m in &o.modes {
        let storage = open(Path::new(&path), m)?;
        let span = o.span.unwrap_or(2 << 30).min(storage.size()) / o.block * o.block;
        if span == 0 {
            return Err(format!("{path} is smaller than one {} block", fmt_size(o.block)));
        }
        if first {
            println!(
                "bench-read {path}: {} thread{}, {} random reads within the first {}, {} s per mode, {} buffers",
                o.threads,
                if o.threads == 1 { "" } else { "s" },
                fmt_size(o.block),
                fmt_size(span),
                o.seconds,
                if o.aligned { "aligned" } else { "unaligned (copied through aligned ones, as in serve)" }
            );
            first = false;
        }
        let r = run(Arc::new(storage), &o, span);
        let label = if cfg!(windows) { m.to_string() } else { "positional I/O".to_string() };
        println!("  {label}: {}", r);
    }
    Ok(())
}

fn open(path: &Path, mode: IoMode) -> Result<nasdisk_engine::FileStorage, String> {
    #[cfg(windows)]
    let f = nasdisk_engine::win::open_cache_file(path, mode);
    #[cfg(not(windows))]
    let f = {
        let _ = mode;
        nasdisk_engine::FileStorage::open(path, 4096)
    };
    f.map_err(|e| format!("cannot open {}: {e}", path.display()))
}

struct Report {
    reads: u64,
    secs: f64,
    block: u64,
    errors: u64,
    /// Latencies in units of 100 ns, sorted.
    lat: Vec<u32>,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let iops = self.reads as f64 / self.secs;
        let ms = |v: u32| v as f64 / 1e4;
        let pct = |p: f64| self.lat.get(((self.lat.len() as f64 * p) as usize).min(self.lat.len().saturating_sub(1)));
        let avg = if self.lat.is_empty() {
            0.0
        } else {
            self.lat.iter().map(|&v| v as f64).sum::<f64>() / self.lat.len() as f64 / 1e4
        };
        write!(
            f,
            "{:.0} IOPS, {:.1} MiB/s; latency avg {:.3} ms, p50 {:.3} ms, p99 {:.3} ms, max {:.3} ms",
            iops,
            iops * self.block as f64 / (1u64 << 20) as f64,
            avg,
            pct(0.50).map_or(0.0, |&v| ms(v)),
            pct(0.99).map_or(0.0, |&v| ms(v)),
            self.lat.last().map_or(0.0, |&v| ms(v))
        )?;
        if self.errors > 0 {
            write!(f, "; {} READS FAILED", self.errors)?;
        }
        Ok(())
    }
}

/// xorshift64*.
fn next(x: &mut u64) -> u64 {
    *x ^= *x >> 12;
    *x ^= *x << 25;
    *x ^= *x >> 27;
    x.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

fn run(s: Arc<nasdisk_engine::FileStorage>, o: &Opts, span: u64) -> Report {
    let blocks = span / o.block;
    let measuring = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..o.threads)
        .map(|t| {
            let (s, measuring, stop) = (s.clone(), measuring.clone(), stop.clone());
            let (block, aligned) = (o.block as usize, o.aligned);
            std::thread::spawn(move || {
                let mut rng = 0x9e37_79b9_7f4a_7c15u64 ^ ((t as u64 + 1) << 32);
                let mut abuf = AlignedBuf::zeroed(block);
                // A heap buffer 16 bytes into its allocation: not 4 KiB
                // aligned, like the buffers serve gets from the target.
                let mut vbuf = vec![0u8; block + 64];
                let mut lat: Vec<u32> = Vec::with_capacity(1 << 20);
                let mut errors = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let off = next(&mut rng) % blocks * block as u64;
                    let t0 = Instant::now();
                    let r = if aligned { s.read_at(off, &mut abuf) } else { s.read_at(off, &mut vbuf[16..16 + block]) };
                    let us10 = (t0.elapsed().as_nanos() / 100).min(u32::MAX as u128) as u32;
                    if measuring.load(Ordering::Relaxed) {
                        lat.push(us10);
                        if r.is_err() {
                            errors += 1;
                        }
                    }
                }
                (lat, errors)
            })
        })
        .collect();
    // One second of warm-up, then the measured part.
    std::thread::sleep(Duration::from_secs(1));
    measuring.store(true, Ordering::Relaxed);
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(o.seconds));
    measuring.store(false, Ordering::Relaxed);
    let secs = t0.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    let mut lat = Vec::new();
    let mut errors = 0;
    for w in workers {
        if let Ok((l, e)) = w.join() {
            lat.extend(l);
            errors += e;
        }
    }
    lat.sort_unstable();
    Report { reads: lat.len() as u64, secs, block: o.block, errors, lat }
}

/// `nasdisk bench-nas`: sequential reads straight from the NAS volume, the
/// way serve logs in to it, so that serve's own cold reads can be compared
/// with what the NAS and the network give. It only reads, and refuses while
/// serve uses the volume.
pub fn bench_nas(args: &[String]) -> Result<(), String> {
    let (mut threads, mut block, mut seconds, mut span) = (4usize, 1u64 << 20, 10u64, None);
    let cfg = crate::admin::parse_args(args, |a, it| {
        let number = |v: &str| v.parse::<u64>().map_err(|_| format!("{a} needs a number"));
        match a {
            "--threads" => threads = number(value(it, a)?)? as usize,
            "--block" => block = parse_size(value(it, a)?)?,
            "--seconds" => seconds = number(value(it, a)?)?,
            "--span" => span = Some(parse_size(value(it, a)?)?),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    if !(1..=64).contains(&threads) {
        return Err("--threads must be between 1 and 64".into());
    }
    if block == 0 || block % 4096 != 0 || block > 8 << 20 {
        return Err("--block must be a multiple of 4K, at most 8M".into());
    }
    if !(1..=3600).contains(&seconds) {
        return Err("--seconds must be between 1 and 3600".into());
    }
    let _lock = crate::lock::lock_nas(&cfg)?;
    let (nas, desc) = crate::admin::open_nas(&cfg, false)?;
    // The virtual disk starts 1 MiB in.
    let end = span.map_or(nas.size(), |s| (s + (1 << 20)).min(nas.size())) / block * block;
    if end < (1 << 20) + block * threads as u64 {
        return Err(format!("the volume is too small for {threads} streams of {}", fmt_size(block)));
    }
    println!(
        "bench-nas: {desc}\n  {threads} stream{} of sequential {} reads over {}, {seconds} s",
        if threads == 1 { "" } else { "s" },
        fmt_size(block),
        fmt_size(end - (1 << 20))
    );
    let stop = Arc::new(AtomicBool::new(false));
    let per = (end - (1 << 20)) / threads as u64 / block * block;
    let workers: Vec<_> = (0..threads as u64)
        .map(|i| {
            let (nas, stop) = (nas.clone(), stop.clone());
            std::thread::spawn(move || -> Result<(u64, Duration), String> {
                let mut buf = AlignedBuf::zeroed(block as usize);
                let start = (1 << 20) + i * per;
                let (mut at, mut n, mut busy) = (start, 0u64, Duration::ZERO);
                while !stop.load(Ordering::Relaxed) {
                    let t = Instant::now();
                    nas.read_at(at, &mut buf).map_err(|e| format!("a read at {at} failed: {e}"))?;
                    busy += t.elapsed();
                    n += 1;
                    at += block;
                    if at + block > start + per {
                        at = start;
                    }
                }
                Ok((n, busy))
            })
        })
        .collect();
    let t = Instant::now();
    std::thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Ordering::Relaxed);
    let (mut reads, mut busy) = (0u64, Duration::ZERO);
    for w in workers {
        let (n, b) = w.join().map_err(|_| "a reading thread panicked".to_string())??;
        reads += n;
        busy += b;
    }
    let secs = t.elapsed().as_secs_f64();
    println!(
        "  {:.0} MiB/s, {:.0} reads/s, {:.2} ms per read",
        (reads * block) as f64 / secs / (1 << 20) as f64,
        reads as f64 / secs,
        if reads == 0 { 0.0 } else { busy.as_secs_f64() * 1e3 / reads as f64 }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_file() {
        let dir = std::env::temp_dir().join(format!("nasdisk-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.bin");
        std::fs::write(&p, vec![7u8; 4 << 20]).unwrap();
        let o = Opts { threads: 2, block: 4096, span: None, seconds: 1, aligned: false, modes: vec![] };
        let s = Arc::new(open(&p, IoMode::Handles(2)).unwrap());
        let r = run(s, &o, 4 << 20);
        assert!(r.reads > 0 && r.errors == 0);
        let line = r.to_string();
        assert!(line.contains("IOPS") && line.contains("p99"), "{line}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
