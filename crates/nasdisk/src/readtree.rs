//! `nasdisk read-tree`: reads every file under a folder once, with several
//! threads, the way a game loads its files, and reports the rate.
//!
//! The trial's hash checks open one file at a time and hash it, so on a
//! folder of many small files they mostly time Windows' per-file costs. This
//! command reads the same files without hashing, one file per thread at a
//! time, so it shows what the drive under the folder delivers to parallel
//! readers. With `--unbuffered` (Windows) it bypasses the file cache, so
//! repeated runs read the drive every time.
//!
//! It only reads, and it does not follow symbolic links or junctions.

use crate::admin::fmt_size;
use crate::{parse_size, value};
use nasdisk_engine::align::AlignedBuf;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

struct Opts {
    threads: usize,
    block: usize,
    unbuffered: bool,
}

pub fn read_tree(args: &[String]) -> Result<(), String> {
    let mut dirs = Vec::new();
    let mut o = Opts { threads: 8, block: 1 << 20, unbuffered: false };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--threads" => {
                o.threads = value(&mut it, a)?.parse().map_err(|_| format!("{a} needs a number"))?;
            }
            "--block" => o.block = parse_size(value(&mut it, a)?)? as usize,
            "--unbuffered" => o.unbuffered = true,
            s if s.starts_with('-') => return Err(format!("unknown option {s:?}")),
            s => dirs.push(PathBuf::from(s)),
        }
    }
    if dirs.is_empty() {
        return Err("read-tree needs a folder to read".into());
    }
    if !(1..=256).contains(&o.threads) {
        return Err("--threads must be between 1 and 256".into());
    }
    if o.block == 0 || o.block % 4096 != 0 || o.block > 64 << 20 {
        return Err("--block must be a multiple of 4K, at most 64M".into());
    }
    if o.unbuffered && !cfg!(windows) {
        return Err("--unbuffered is only available on Windows".into());
    }
    for dir in &dirs {
        let files = list_files(dir).map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
        let r = run(files, &o);
        println!(
            "read-tree {}: {} with {} thread{}, {} {} reads",
            dir.display(),
            r,
            o.threads,
            if o.threads == 1 { "" } else { "s" },
            if o.unbuffered { "unbuffered" } else { "buffered" },
            fmt_size(o.block as u64)
        );
        if let Some(e) = r.first_error {
            return Err(format!("{} file(s) could not be read; the first: {e}", r.errors));
        }
    }
    Ok(())
}

/// Every regular file under `dir` with its size, in directory order.
fn list_files(dir: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&d)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        // Folders are pushed in reverse so they are visited in name order.
        let mut subdirs = Vec::new();
        for e in entries {
            let t = e.file_type()?;
            if t.is_symlink() {
                continue;
            }
            if t.is_dir() {
                subdirs.push(e.path());
            } else if t.is_file() {
                out.push((e.path(), e.metadata()?.len()));
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }
    Ok(out)
}

struct Report {
    files: usize,
    bytes: u64,
    secs: f64,
    errors: u64,
    first_error: Option<String>,
    /// Time to read each file, in units of 10 us, sorted.
    per_file: Vec<u32>,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pct = |p: f64| {
            self.per_file
                .get(((self.per_file.len() as f64 * p) as usize).min(self.per_file.len().saturating_sub(1)))
                .map_or(0.0, |&v| v as f64 / 100.0)
        };
        write!(
            f,
            "{} files, {} in {:.1} s: {:.0} MiB/s, {:.0} files/s; per file p50 {:.2} ms, p99 {:.2} ms",
            self.files,
            fmt_size(self.bytes),
            self.secs,
            self.bytes as f64 / (1u64 << 20) as f64 / self.secs.max(1e-9),
            self.files as f64 / self.secs.max(1e-9),
            pct(0.50),
            pct(0.99)
        )?;
        if self.errors > 0 {
            write!(f, "; {} FILES FAILED", self.errors)?;
        }
        Ok(())
    }
}

fn run(files: Vec<(PathBuf, u64)>, o: &Opts) -> Report {
    let files = Arc::new(files);
    let next = Arc::new(AtomicUsize::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    let first_error = Arc::new(Mutex::new(None::<String>));
    let t0 = Instant::now();
    let workers: Vec<_> = (0..o.threads.min(files.len().max(1)))
        .map(|_| {
            let (files, next, bytes, first_error) = (files.clone(), next.clone(), bytes.clone(), first_error.clone());
            let (block, unbuffered) = (o.block, o.unbuffered);
            std::thread::spawn(move || {
                let mut buf = AlignedBuf::zeroed(block);
                let mut per_file = Vec::new();
                let mut errors = 0u64;
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((path, _)) = files.get(i) else { break };
                    let t = Instant::now();
                    match read_whole(path, unbuffered, &mut buf) {
                        Ok(n) => {
                            bytes.fetch_add(n, Ordering::Relaxed);
                            per_file.push((t.elapsed().as_micros() / 10).min(u32::MAX as u128) as u32);
                        }
                        Err(e) => {
                            errors += 1;
                            let mut fe = first_error.lock().unwrap();
                            if fe.is_none() {
                                *fe = Some(format!("{}: {e}", path.display()));
                            }
                        }
                    }
                }
                (per_file, errors)
            })
        })
        .collect();
    let mut per_file = Vec::with_capacity(files.len());
    let mut errors = 0;
    for w in workers {
        let (p, e) = w.join().expect("a read-tree thread panicked");
        per_file.extend(p);
        errors += e;
    }
    let secs = t0.elapsed().as_secs_f64();
    per_file.sort_unstable();
    let first_error = first_error.lock().unwrap().take();
    Report { files: files.len(), bytes: bytes.load(Ordering::Relaxed), secs, errors, first_error, per_file }
}

/// Reads `path` to its end in `buf`-sized pieces and returns its length.
fn read_whole(path: &Path, unbuffered: bool, buf: &mut [u8]) -> io::Result<u64> {
    let mut f = open(path, unbuffered)?;
    let mut total = 0u64;
    loop {
        // Unbuffered reads need whole sectors into an aligned buffer; at the
        // end of the file Windows returns the bytes that are left.
        let n = f.read(buf)?;
        if n == 0 {
            return Ok(total);
        }
        total += n as u64;
    }
}

#[cfg(windows)]
fn open(path: &Path, unbuffered: bool) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
    let mut oo = std::fs::OpenOptions::new();
    oo.read(true);
    oo.custom_flags(if unbuffered { FILE_FLAG_NO_BUFFERING } else { FILE_FLAG_SEQUENTIAL_SCAN });
    oo.open(path)
}

#[cfg(not(windows))]
fn open(path: &Path, unbuffered: bool) -> io::Result<File> {
    debug_assert!(!unbuffered);
    File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_file_once_and_skips_nothing() {
        let dir = std::env::temp_dir().join(format!("nasdisk-readtree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::create_dir_all(dir.join("c")).unwrap();
        let sizes = [0usize, 1, 4095, 4096, 4097, 3 << 20];
        let mut want = 0u64;
        for (i, &n) in sizes.iter().enumerate() {
            let sub = ["", "a", "a/b", "c"][i % 4];
            std::fs::write(dir.join(sub).join(format!("f{i}.bin")), vec![i as u8; n]).unwrap();
            want += n as u64;
        }
        let files = list_files(&dir).unwrap();
        assert_eq!(files.len(), sizes.len());
        assert_eq!(files.iter().map(|f| f.1).sum::<u64>(), want);
        for threads in [1, 3, 16] {
            let r = run(files.clone(), &Opts { threads, block: 1 << 20, unbuffered: false });
            assert_eq!((r.files, r.bytes, r.errors), (sizes.len(), want, 0));
            assert_eq!(r.per_file.len(), sizes.len());
            let line = r.to_string();
            assert!(line.contains("files/s") && line.contains("p99"), "{line}");
        }
        // A file that disappears is reported, not skipped.
        let mut missing = files.clone();
        missing.push((dir.join("gone.bin"), 1));
        let r = run(missing, &Opts { threads: 2, block: 4096, unbuffered: false });
        assert_eq!(r.errors, 1);
        assert!(r.first_error.unwrap().contains("gone.bin"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn options_are_checked() {
        let a = |v: &[&str]| read_tree(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(a(&[]).unwrap_err().contains("needs a folder"));
        assert!(a(&["--threads", "0", "x"]).unwrap_err().contains("--threads"));
        assert!(a(&["--block", "1000", "x"]).unwrap_err().contains("--block"));
        assert!(a(&["--bogus", "x"]).unwrap_err().contains("unknown option"));
        if !cfg!(windows) {
            assert!(a(&["--unbuffered", "x"]).unwrap_err().contains("only available on Windows"));
        }
        assert!(a(&["/nonexistent/nasdisk/folder"]).unwrap_err().contains("cannot list"));
    }
}
