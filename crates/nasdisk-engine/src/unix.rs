//! Linux and macOS: the cache file or partition, opened so that its I/O
//! bypasses the page cache (O_DIRECT on Linux, F_NOCACHE on macOS). The
//! cache is far larger than memory, and the page cache would only hold a
//! second copy of what the engine reads, pushing out everything else.

use crate::align::AlignedBuf;
use crate::storage::{FileStorage, TrimMode};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
use std::path::Path;

/// The cache's sector size: offsets, lengths and buffers are multiples of
/// it, which suits direct I/O on any device with sectors up to 4 KiB.
const SECTOR: u32 = 4096;

const EINVAL: i32 = 22;
const EBUSY: i32 = 16;
const O_EXCL: i32 = 0o200;

#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const O_DIRECT: Option<i32> = Some(0o200_000);
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")))]
const O_DIRECT: Option<i32> = Some(0o40_000);
#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "riscv64"
    ))
))]
const O_DIRECT: Option<i32> = None;

extern "C" {
    fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
    #[cfg(target_os = "linux")]
    fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
    #[cfg(target_os = "linux")]
    fn fstatfs(fd: i32, buf: *mut u8) -> i32;
    #[cfg(target_os = "macos")]
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

/// How a new cache file got its space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allocation {
    /// Reserved up front without being written (fallocate, F_PREALLOCATE).
    Preallocated,
    /// The file system cannot reserve space: the file is sparse and fills
    /// up as the cache does.
    Sparse,
}

/// How a cache was opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheIo {
    /// Bypassing the page cache.
    Direct,
    /// Through the page cache, because the file system refused direct I/O.
    Buffered(String),
}

/// Whether `path` is a block device (a partition or a whole disk).
pub fn is_block_device(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device())
}

/// The size of the block device open as `f`, and its logical sector size.
pub fn block_device_size(f: &File) -> io::Result<(u64, u32)> {
    #[cfg(target_os = "linux")]
    {
        const BLKSSZGET: std::ffi::c_ulong = 0x1268;
        const BLKGETSIZE64: std::ffi::c_ulong = 0x8008_1272;
        let mut size = 0u64;
        let mut sector = 0i32;
        // SAFETY: each request writes one value of the type passed.
        unsafe {
            if ioctl(f.as_raw_fd(), BLKGETSIZE64, &mut size as *mut u64) != 0
                || ioctl(f.as_raw_fd(), BLKSSZGET, &mut sector as *mut i32) != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok((size, sector as u32))
    }
    #[cfg(target_os = "macos")]
    {
        const DKIOCGETBLOCKSIZE: std::ffi::c_ulong = 0x4004_6418;
        const DKIOCGETBLOCKCOUNT: std::ffi::c_ulong = 0x4008_6419;
        let mut sector = 0u32;
        let mut count = 0u64;
        // SAFETY: each request writes one value of the type passed.
        unsafe {
            if ioctl(f.as_raw_fd(), DKIOCGETBLOCKSIZE, &mut sector as *mut u32) != 0
                || ioctl(f.as_raw_fd(), DKIOCGETBLOCKCOUNT, &mut count as *mut u64) != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok((count * sector as u64, sector))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = f;
        Err(io::Error::new(io::ErrorKind::Unsupported, "block devices as caches work on Linux and macOS only"))
    }
}

/// Opens `path` for reading and writing, bypassing the page cache where
/// the platform can; a block device is claimed exclusively (Linux), so it
/// cannot be mounted while nasdisk uses it.
fn open_raw(path: &Path, direct: bool, block: bool) -> io::Result<File> {
    let _ = direct;
    let mut flags = 0;
    #[cfg(target_os = "linux")]
    if direct {
        flags |= O_DIRECT.unwrap_or(0);
    }
    if block && cfg!(target_os = "linux") {
        flags |= O_EXCL;
    }
    let f = OpenOptions::new().read(true).write(true).custom_flags(flags).open(path)?;
    #[cfg(target_os = "macos")]
    if direct {
        const F_NOCACHE: i32 = 48;
        // SAFETY: fcntl on an open descriptor with an integer argument.
        if unsafe { fcntl(f.as_raw_fd(), F_NOCACHE, 1) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(f)
}

/// Opens the cache file or partition. A file system that refuses direct I/O
/// (at open or at the first read) gets buffered I/O instead, which the
/// result says.
pub fn open_cache_file(path: &Path) -> io::Result<(FileStorage, CacheIo)> {
    let block = is_block_device(path);
    let can_direct = cfg!(target_os = "macos") || (cfg!(target_os = "linux") && O_DIRECT_SUPPORTED);
    let (f, io) = match open_raw(path, can_direct, block) {
        Ok(f) if can_direct => match probe(&f) {
            Ok(()) => (f, CacheIo::Direct),
            Err(e) if e.raw_os_error() == Some(EINVAL) => {
                drop(f);
                (open_raw(path, false, block)?, CacheIo::Buffered(format!("direct reads fail: {e}")))
            }
            Err(e) => return Err(e),
        },
        Ok(f) => (f, CacheIo::Buffered("this platform has no direct I/O here".into())),
        Err(e) if e.raw_os_error() == Some(EINVAL) && can_direct => {
            (open_raw(path, false, block)?, CacheIo::Buffered(format!("the file system refuses direct I/O: {e}")))
        }
        Err(e) if e.raw_os_error() == Some(EBUSY) && block => {
            return Err(io::Error::new(
                e.kind(),
                format!("{} is in use (mounted, or claimed by another program): {e}", path.display()),
            ))
        }
        Err(e) => return Err(e),
    };
    let size = if block {
        let (size, sector) = block_device_size(&f)?;
        if sector > SECTOR {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} has {sector}-byte sectors; at most {SECTOR} are supported", path.display()),
            ));
        }
        size
    } else {
        f.metadata()?.len()
    };
    let size = size / SECTOR as u64 * SECTOR as u64;
    let direct = io == CacheIo::Direct;
    Ok((FileStorage::from_files(vec![f], size, SECTOR, direct, TrimMode::Ignore), io))
}

#[cfg(target_os = "linux")]
const O_DIRECT_SUPPORTED: bool = O_DIRECT.is_some();
#[cfg(not(target_os = "linux"))]
const O_DIRECT_SUPPORTED: bool = false;

/// One aligned read at the start: some file systems accept O_DIRECT at open
/// and refuse it at the first I/O.
fn probe(f: &File) -> io::Result<()> {
    let mut b = AlignedBuf::zeroed(SECTOR as usize);
    f.read_at(&mut b, 0).map(|_| ())
}

/// Creates a cache file of `size` bytes (a multiple of 4 KiB) that only its
/// owner can read, with its space reserved where the file system can (no
/// copy-on-write on btrfs, set while the file is empty, as btrfs requires).
pub fn create_cache_file(path: &Path, size: u64) -> io::Result<Allocation> {
    if size % SECTOR as u64 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the cache file size must be a multiple of 4 KiB"));
    }
    let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path)?;
    let result = (|| {
        #[cfg(target_os = "linux")]
        no_cow_on_btrfs(&file);
        let alloc = preallocate(&file, size)?;
        file.set_len(size)?;
        file.sync_all()?;
        // The new name, too, must survive a power loss.
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            File::open(dir)?.sync_all()?;
        }
        Ok(alloc)
    })();
    if result.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Reserves `size` bytes for the file without writing them.
fn preallocate(f: &File, size: u64) -> io::Result<Allocation> {
    #[cfg(target_os = "linux")]
    {
        const EOPNOTSUPP: i32 = 95;
        const ENOSYS: i32 = 38;
        // SAFETY: fallocate on an open descriptor.
        if unsafe { fallocate(f.as_raw_fd(), 0, 0, size as i64) } == 0 {
            return Ok(Allocation::Preallocated);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(EOPNOTSUPP) | Some(ENOSYS) => Ok(Allocation::Sparse),
            _ => Err(e),
        }
    }
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        struct FStore {
            flags: u32,
            posmode: i32,
            offset: i64,
            length: i64,
            bytesalloc: i64,
        }
        const F_PREALLOCATE: i32 = 42;
        const F_ALLOCATECONTIG: u32 = 0x2;
        const F_ALLOCATEALL: u32 = 0x4;
        const F_PEOFPOSMODE: i32 = 3;
        for flags in [F_ALLOCATECONTIG | F_ALLOCATEALL, F_ALLOCATEALL] {
            let mut st = FStore { flags, posmode: F_PEOFPOSMODE, offset: 0, length: size as i64, bytesalloc: 0 };
            // SAFETY: F_PREALLOCATE reads and writes one fstore_t.
            if unsafe { fcntl(f.as_raw_fd(), F_PREALLOCATE, &mut st as *mut FStore) } == 0 {
                return Ok(Allocation::Preallocated);
            }
        }
        let e = io::Error::last_os_error();
        const ENOTSUP: i32 = 45;
        if e.raw_os_error() == Some(ENOTSUP) {
            Ok(Allocation::Sparse)
        } else {
            Err(e)
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (f, size);
        Ok(Allocation::Sparse)
    }
}

/// On btrfs, turns copy-on-write off for the (empty) file: rewriting cache
/// slots in place would otherwise fragment it and checksum every block.
/// Best effort.
#[cfg(target_os = "linux")]
fn no_cow_on_btrfs(f: &File) {
    const BTRFS_SUPER_MAGIC: i64 = 0x9123_683e;
    const FS_IOC_GETFLAGS: std::ffi::c_ulong = 0x8008_6601;
    const FS_IOC_SETFLAGS: std::ffi::c_ulong = 0x4008_6602;
    const FS_NOCOW_FL: i32 = 0x0080_0000;
    // struct statfs starts with f_type, a long on every 64-bit Linux.
    let mut st = [0u64; 32];
    // SAFETY: the buffer is larger than struct statfs on every Linux.
    if unsafe { fstatfs(f.as_raw_fd(), st.as_mut_ptr() as *mut u8) } != 0 || st[0] as i64 != BTRFS_SUPER_MAGIC {
        return;
    }
    let mut flags = 0i32;
    // SAFETY: the flags ioctls read and write one int.
    unsafe {
        if ioctl(f.as_raw_fd(), FS_IOC_GETFLAGS, &mut flags as *mut i32) == 0 {
            flags |= FS_NOCOW_FL;
            let _ = ioctl(f.as_raw_fd(), FS_IOC_SETFLAGS, &flags as *const i32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;

    #[test]
    fn a_cache_file_is_created_private_and_opened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nasdisk-unix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("cache.bin");
        let _ = std::fs::remove_file(&p);
        let alloc = create_cache_file(&p, 8 << 20).unwrap();
        let meta = std::fs::metadata(&p).unwrap();
        assert_eq!(meta.len(), 8 << 20);
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(create_cache_file(&p, 8 << 20).is_err(), "an existing file is never replaced");
        assert!(create_cache_file(&dir.join("odd.bin"), 4097).is_err());
        assert!(!dir.join("odd.bin").exists());

        let (f, io) = open_cache_file(&p).unwrap();
        eprintln!("allocation {alloc:?}, I/O {io:?}");
        assert_eq!(f.size(), 8 << 20);
        assert_eq!(f.sector_size(), 4096);
        // Unaligned buffers are copied through aligned ones.
        let data: Vec<u8> = (0..12288).map(|i| (i % 249) as u8).collect();
        f.write_at(4096, &data[..8192]).unwrap();
        let mut back = vec![0u8; 8192 + 1];
        f.read_at(4096, &mut back[1..]).unwrap();
        assert!(back[1..] == data[..8192]);
        assert!(f.write_at(100, &data[..4096]).is_err());
        f.flush().unwrap();
        drop(f);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_regular_file_is_not_a_block_device() {
        assert!(!is_block_device(&std::env::current_exe().unwrap()));
        assert!(!is_block_device(Path::new("/no/such/file")));
    }
}
