//! Byte-addressed storage: the NAS volume and the SSD cache file or
//! partition.

use crate::align::{BufPool, ALIGN};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, RwLock};
use std::time::Duration;

/// A device addressed in bytes. Implementations are used from many threads
/// at once.
///
/// Every offset and length passed in is a multiple of [`Storage::sector_size`],
/// and every range lies within [`Storage::size`]. Buffers need no particular
/// alignment, but 4 KiB-aligned buffers are fastest.
pub trait Storage: Send + Sync {
    /// Size in bytes.
    fn size(&self) -> u64;

    /// The I/O granularity in bytes: a power of two between 512 and 4096.
    fn sector_size(&self) -> u32;

    /// Fills `buf` from `off`.
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()>;

    /// Writes all of `buf` at `off`. The data is visible to later reads when
    /// this returns, but durable only after [`Storage::flush`].
    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()>;

    /// Makes every completed write durable.
    fn flush(&self) -> io::Result<()>;

    /// Tells the device that a range is no longer used. Afterwards the range
    /// reads as zeros or as its old contents. Best effort.
    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        let _ = (off, len);
        Ok(())
    }
}

fn check_range(off: u64, len: u64, sector: u32, size: u64) -> io::Result<()> {
    let s = sector as u64;
    if off % s != 0 || len % s != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("I/O at {off} of {len} bytes is not aligned to {s}-byte sectors"),
        ));
    }
    if off.checked_add(len).map_or(true, |end| end > size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("I/O at {off} of {len} bytes is beyond the end ({size} bytes)"),
        ));
    }
    Ok(())
}

/// Switches that make a [`MemStorage`] fail, for tests.
#[derive(Default)]
pub struct Faults {
    pub fail_reads: AtomicBool,
    pub fail_writes: AtomicBool,
    pub fail_flushes: AtomicBool,
    pub fail_trims: AtomicBool,
    /// Reads that overlap this byte range `[start, end)` fail.
    pub bad_range: Mutex<Option<(u64, u64)>>,
}

/// Operation counters of a [`MemStorage`].
#[derive(Default)]
pub struct IoCounters {
    pub reads: AtomicU64,
    pub read_bytes: AtomicU64,
    pub writes: AtomicU64,
    pub write_bytes: AtomicU64,
    pub flushes: AtomicU64,
    pub trims: AtomicU64,
}

const CHUNK_SHIFT: u32 = 20;
const CHUNK: u64 = 1 << CHUNK_SHIFT;

/// Writes since the last flush, kept so that a power loss can be simulated.
#[derive(Default)]
struct Volatile {
    /// Every write since the last flush, in order.
    log: Vec<(u64, Vec<u8>)>,
    /// The flushed contents of every sector written since the last flush.
    durable: HashMap<u64, Box<[u8]>>,
}

/// Sparse in-memory storage for tests and the RAM disk target. Memory is
/// allocated in 1 MiB chunks on first write; untouched ranges read as zeros.
///
/// It can inject faults, add latency, and simulate a volatile write cache
/// that loses unflushed writes at a power loss.
pub struct MemStorage {
    size: u64,
    sector: u32,
    chunks: Vec<RwLock<Option<Box<[u8]>>>>,
    pub faults: Faults,
    pub io: IoCounters,
    delay_us: AtomicU64,
    volatile: Option<Mutex<Volatile>>,
}

impl MemStorage {
    pub fn new(size: u64, sector: u32) -> Self {
        assert!(sector.is_power_of_two() && (512..=4096).contains(&sector));
        assert_eq!(size % sector as u64, 0, "size must be a whole number of sectors");
        let n = size.div_ceil(CHUNK) as usize;
        MemStorage {
            size,
            sector,
            chunks: (0..n).map(|_| RwLock::new(None)).collect(),
            faults: Faults::default(),
            io: IoCounters::default(),
            delay_us: AtomicU64::new(0),
            volatile: None,
        }
    }

    /// Keeps unflushed writes apart so [`MemStorage::power_loss`] can drop
    /// them.
    pub fn with_volatile_cache(mut self) -> Self {
        self.volatile = Some(Mutex::new(Volatile::default()));
        self
    }

    /// Sleeps this long in every read and write, to widen race windows.
    pub fn set_delay(&self, d: Duration) {
        self.delay_us.store(d.as_micros() as u64, Relaxed);
    }

    fn pause(&self) {
        let us = self.delay_us.load(Relaxed);
        if us > 0 {
            std::thread::sleep(Duration::from_micros(us));
        }
    }

    /// Calls `f(chunk index, offset in chunk, range in the buffer)` for each
    /// piece of a byte range.
    fn split(&self, off: u64, len: usize, mut f: impl FnMut(usize, usize, std::ops::Range<usize>)) {
        let mut off = off;
        let mut pos = 0usize;
        while pos < len {
            let ci = (off >> CHUNK_SHIFT) as usize;
            let co = (off & (CHUNK - 1)) as usize;
            let n = (CHUNK as usize - co).min(len - pos);
            f(ci, co, pos..pos + n);
            pos += n;
            off += n as u64;
        }
    }

    fn raw_read(&self, off: u64, buf: &mut [u8]) {
        self.split(off, buf.len(), |ci, co, r| {
            let g = self.chunks[ci].read().unwrap();
            match g.as_deref() {
                Some(c) => buf[r.clone()].copy_from_slice(&c[co..co + r.len()]),
                None => buf[r].fill(0),
            }
        });
    }

    fn raw_write(&self, off: u64, buf: &[u8]) {
        self.split(off, buf.len(), |ci, co, r| {
            let mut g = self.chunks[ci].write().unwrap();
            let c = g.get_or_insert_with(|| vec![0u8; CHUNK as usize].into_boxed_slice());
            c[co..co + r.len()].copy_from_slice(&buf[r]);
        });
    }

    /// Applies a write, remembering the flushed contents of the sectors it
    /// covers when a volatile cache is simulated.
    fn tracked_write(&self, off: u64, buf: &[u8]) {
        match &self.volatile {
            None => self.raw_write(off, buf),
            Some(v) => {
                let mut v = v.lock().unwrap();
                let s = self.sector as u64;
                for sec in off / s..(off + buf.len() as u64) / s {
                    v.durable.entry(sec).or_insert_with(|| {
                        let mut old = vec![0u8; s as usize];
                        self.raw_read(sec * s, &mut old);
                        old.into_boxed_slice()
                    });
                }
                self.raw_write(off, buf);
                v.log.push((off, buf.to_vec()));
            }
        }
    }

    /// Writes made since the last flush (with a simulated volatile cache).
    pub fn unflushed_writes(&self) -> usize {
        self.volatile.as_ref().map_or(0, |v| v.lock().unwrap().log.len())
    }

    /// Simulates a power loss: of the writes since the last flush, only
    /// those for which `keep(index, offset, length)` returns true survive.
    /// Needs [`MemStorage::with_volatile_cache`].
    pub fn power_loss(&self, mut keep: impl FnMut(usize, u64, usize) -> bool) {
        let v = self.volatile.as_ref().expect("power_loss needs with_volatile_cache");
        let mut v = v.lock().unwrap();
        let s = self.sector as u64;
        for (&sec, old) in &v.durable {
            self.raw_write(sec * s, old);
        }
        for (i, (off, data)) in v.log.iter().enumerate() {
            if keep(i, *off, data.len()) {
                self.raw_write(*off, data);
            }
        }
        v.log.clear();
        v.durable.clear();
    }

    /// Like [`MemStorage::power_loss`], but decided sector by sector, so
    /// that writes can be torn: `keep(index, offset)` is asked for every
    /// sector of every write since the last flush, in order.
    pub fn power_loss_torn(&self, mut keep: impl FnMut(usize, u64) -> bool) {
        let v = self.volatile.as_ref().expect("power_loss_torn needs with_volatile_cache");
        let mut v = v.lock().unwrap();
        let s = self.sector as u64;
        for (&sec, old) in &v.durable {
            self.raw_write(sec * s, old);
        }
        for (i, (off, data)) in v.log.iter().enumerate() {
            for (j, piece) in data.chunks(s as usize).enumerate() {
                let at = off + j as u64 * s;
                if keep(i, at) {
                    self.raw_write(at, piece);
                }
            }
        }
        v.log.clear();
        v.durable.clear();
    }

    fn check(&self, off: u64, len: usize) -> io::Result<()> {
        check_range(off, len as u64, self.sector, self.size)
    }
}

fn injected(what: &str) -> io::Error {
    io::Error::other(format!("injected {what} failure"))
}

impl Storage for MemStorage {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check(off, buf.len())?;
        self.pause();
        if self.faults.fail_reads.load(Relaxed) {
            return Err(injected("read"));
        }
        if let Some((s, e)) = *self.faults.bad_range.lock().unwrap() {
            if off < e && s < off + buf.len() as u64 {
                return Err(injected("read"));
            }
        }
        self.raw_read(off, buf);
        self.io.reads.fetch_add(1, Relaxed);
        self.io.read_bytes.fetch_add(buf.len() as u64, Relaxed);
        Ok(())
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.check(off, buf.len())?;
        self.pause();
        if self.faults.fail_writes.load(Relaxed) {
            return Err(injected("write"));
        }
        self.tracked_write(off, buf);
        self.io.writes.fetch_add(1, Relaxed);
        self.io.write_bytes.fetch_add(buf.len() as u64, Relaxed);
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        if self.faults.fail_flushes.load(Relaxed) {
            return Err(injected("flush"));
        }
        if let Some(v) = &self.volatile {
            let mut v = v.lock().unwrap();
            v.log.clear();
            v.durable.clear();
        }
        self.io.flushes.fetch_add(1, Relaxed);
        Ok(())
    }

    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        check_range(off, len, self.sector, self.size)?;
        if self.faults.fail_trims.load(Relaxed) {
            return Err(injected("trim"));
        }
        self.io.trims.fetch_add(1, Relaxed);
        if self.volatile.is_some() {
            // Simulated as a write of zeros so a power loss can undo it.
            let zeros = vec![0u8; CHUNK as usize];
            let mut pos = off;
            while pos < off + len {
                let n = (off + len - pos).min(CHUNK);
                self.tracked_write(pos, &zeros[..n as usize]);
                pos += n;
            }
            return Ok(());
        }
        self.split(off, len as usize, |ci, co, r| {
            let mut g = self.chunks[ci].write().unwrap();
            if co == 0 && r.len() as u64 == CHUNK {
                *g = None;
            } else if let Some(c) = g.as_deref_mut() {
                c[co..co + r.len()].fill(0);
            }
        });
        Ok(())
    }
}

/// A file or device opened with the platform's positional I/O.
///
/// On Windows, I/O on one synchronous handle is serialized by the I/O
/// manager, so the file is either opened several times, each request
/// borrowing a handle ([`IoMode::Handles`]), or opened once for overlapped
/// I/O, where requests never wait for each other ([`IoMode::Overlapped`]).
pub struct FileStorage {
    io: Io,
    size: u64,
    sector: u32,
    /// Unbuffered I/O: buffers that are not 4 KiB-aligned are copied
    /// through aligned ones.
    aligned: bool,
    bounce: BufPool,
    trim: TrimMode,
}

/// How a [`FileStorage`] on Windows issues its I/O. Elsewhere both modes use
/// the positional I/O of one file descriptor, which never serializes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoMode {
    /// This many synchronous handles; each request borrows one.
    Handles(usize),
    /// One handle opened for overlapped I/O; each request waits for its own
    /// completion.
    Overlapped,
}

impl IoMode {
    /// Parses `handles`, `handles:N` or `overlapped`; plain `handles` uses
    /// `default_handles` handles.
    pub fn parse(s: &str, default_handles: usize) -> Option<IoMode> {
        match s.trim() {
            "overlapped" => Some(IoMode::Overlapped),
            "handles" => Some(IoMode::Handles(default_handles)),
            other => {
                let n: usize = other.strip_prefix("handles:")?.parse().ok()?;
                (1..=64).contains(&n).then_some(IoMode::Handles(n))
            }
        }
    }
}

impl std::fmt::Display for IoMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IoMode::Handles(n) => write!(f, "{n} synchronous handles"),
            IoMode::Overlapped => write!(f, "overlapped I/O"),
        }
    }
}

enum Io {
    Handles(Handles),
    #[cfg(windows)]
    Overlapped(crate::win::OverlappedFile),
}

/// How [`FileStorage`] passes trims on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrimMode {
    /// Trims are dropped.
    Ignore,
    /// A raw Windows disk: IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES.
    #[cfg(windows)]
    Disk,
}

struct Handles {
    files: Vec<File>,
    free: Mutex<Vec<usize>>,
    cv: std::sync::Condvar,
}

impl Handles {
    fn new(files: Vec<File>) -> Self {
        let free = Mutex::new((0..files.len()).collect());
        Handles { files, free, cv: std::sync::Condvar::new() }
    }

    fn with<R>(&self, f: impl FnOnce(&File) -> R) -> R {
        if self.files.len() == 1 {
            return f(&self.files[0]);
        }
        let i = {
            let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(i) = free.pop() {
                    break i;
                }
                free = self.cv.wait(free).unwrap_or_else(|e| e.into_inner());
            }
        };
        let r = f(&self.files[i]);
        self.free.lock().unwrap_or_else(|e| e.into_inner()).push(i);
        self.cv.notify_one();
        r
    }
}

impl FileStorage {
    /// Opens an existing regular file for reading and writing. Its size must
    /// be a whole number of sectors.
    pub fn open(path: &Path, sector: u32) -> io::Result<Self> {
        let open = || std::fs::OpenOptions::new().read(true).write(true).open(path);
        let first = open()?;
        let size = first.metadata()?.len();
        if !sector.is_power_of_two() || !(512..=4096).contains(&sector) || size % sector as u64 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}: size {size} is not a whole number of {sector}-byte sectors", path.display()),
            ));
        }
        let mut files = vec![first];
        if cfg!(windows) {
            for _ in 1..16 {
                files.push(open()?);
            }
        }
        Ok(Self::from_files(files, size, sector, false, TrimMode::Ignore))
    }

    /// Wraps handles that are all open on the same file or device.
    pub(crate) fn from_files(files: Vec<File>, size: u64, sector: u32, aligned: bool, trim: TrimMode) -> Self {
        assert!(!files.is_empty());
        Self::with_io(Io::Handles(Handles::new(files)), size, sector, aligned, trim)
    }

    /// Wraps one handle opened for overlapped I/O.
    #[cfg(windows)]
    pub(crate) fn from_overlapped(
        file: crate::win::OverlappedFile,
        size: u64,
        sector: u32,
        aligned: bool,
        trim: TrimMode,
    ) -> Self {
        Self::with_io(Io::Overlapped(file), size, sector, aligned, trim)
    }

    fn with_io(io: Io, size: u64, sector: u32, aligned: bool, trim: TrimMode) -> Self {
        FileStorage { io, size, sector, aligned, bounce: BufPool::new(32, 16 << 20), trim }
    }

    fn pread(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        match &self.io {
            Io::Handles(h) => h.with(|f| pread(f, off, buf)),
            #[cfg(windows)]
            Io::Overlapped(f) => f.read_at(off, buf),
        }
    }

    fn pwrite(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        match &self.io {
            Io::Handles(h) => h.with(|f| pwrite(f, off, buf)),
            #[cfg(windows)]
            Io::Overlapped(f) => f.write_at(off, buf),
        }
    }

    fn misaligned(&self, p: *const u8) -> bool {
        self.aligned && p as usize % ALIGN != 0
    }

    /// Creates a new file of `size` bytes (sparse where the file system
    /// allows) and opens it.
    pub fn create(path: &Path, size: u64, sector: u32) -> io::Result<Self> {
        let f = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
        f.set_len(size)?;
        drop(f);
        Self::open(path, sector)
    }
}

#[cfg(unix)]
fn pread(f: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, off)
}

#[cfg(unix)]
fn pwrite(f: &File, off: u64, buf: &[u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}

#[cfg(windows)]
fn pread(f: &File, mut off: u64, mut buf: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_read(buf, off) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn pwrite(f: &File, mut off: u64, mut buf: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_write(buf, off) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Storage for FileStorage {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(off, buf.len() as u64, self.sector, self.size)?;
        if self.misaligned(buf.as_ptr()) {
            let mut t = self.bounce.get(buf.len());
            self.pread(off, &mut t)?;
            buf.copy_from_slice(&t);
            return Ok(());
        }
        self.pread(off, buf)
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        check_range(off, buf.len() as u64, self.sector, self.size)?;
        if self.misaligned(buf.as_ptr()) {
            let mut t = self.bounce.get(buf.len());
            t.copy_from_slice(buf);
            return self.pwrite(off, &t);
        }
        self.pwrite(off, buf)
    }

    fn flush(&self) -> io::Result<()> {
        match &self.io {
            Io::Handles(h) => h.files[0].sync_data(),
            #[cfg(windows)]
            Io::Overlapped(f) => f.flush(),
        }
    }

    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        check_range(off, len, self.sector, self.size)?;
        match self.trim {
            TrimMode::Ignore => Ok(()),
            #[cfg(windows)]
            TrimMode::Disk => match &self.io {
                Io::Handles(h) => h.with(|f| crate::win::trim_disk(&crate::win::Ioctl::Sync(f), off, len)),
                Io::Overlapped(f) => crate::win::trim_disk(&crate::win::Ioctl::Overlapped(f), off, len),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_storage_roundtrip_and_alignment() {
        let m = MemStorage::new(4 << 20, 4096);
        let data: Vec<u8> = (0..8192).map(|i| (i % 253) as u8).collect();
        m.write_at(CHUNK - 4096, &data).unwrap();
        let mut back = vec![0u8; 8192];
        m.read_at(CHUNK - 4096, &mut back).unwrap();
        assert_eq!(back, data);
        assert!(m.read_at(512, &mut back[..512]).is_err());
        assert!(m.read_at(4 << 20, &mut back[..4096]).is_err());
        m.trim(CHUNK - 4096, 8192).unwrap();
        m.read_at(CHUNK - 4096, &mut back).unwrap();
        assert!(back.iter().all(|&b| b == 0));
    }

    #[test]
    fn power_loss_drops_unflushed_writes() {
        let m = MemStorage::new(1 << 20, 512).with_volatile_cache();
        m.write_at(0, &[1u8; 1024]).unwrap();
        m.flush().unwrap();
        m.write_at(512, &[2u8; 1024]).unwrap(); // sectors 1 and 2
        m.write_at(1024, &[3u8; 512]).unwrap(); // sector 2
        assert_eq!(m.unflushed_writes(), 2);
        // Keep only the second write.
        m.power_loss(|i, _, _| i == 1);
        let mut b = vec![0u8; 1536];
        m.read_at(0, &mut b).unwrap();
        assert!(b[..1024].iter().all(|&x| x == 1), "sector 1 reverts to its flushed contents");
        assert!(b[1024..].iter().all(|&x| x == 3));
    }

    #[test]
    fn file_storage_roundtrip() {
        let dir = std::env::temp_dir().join(format!("nasdisk-fs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.img");
        let _ = std::fs::remove_file(&p);
        let f = FileStorage::create(&p, 1 << 20, 4096).unwrap();
        assert_eq!(f.size(), 1 << 20);
        f.write_at(8192, &[9u8; 4096]).unwrap();
        let mut b = vec![0u8; 4096];
        f.read_at(8192, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 9));
        assert!(f.write_at(100, &b).is_err());
        f.flush().unwrap();
        drop(f);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
