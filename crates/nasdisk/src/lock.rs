//! Keeps two nasdisk processes from using the same cache or NAS volume at
//! once: each would overwrite the other's cache slots, or keep cached copies
//! of blocks the other changed. The locks go away when the process ends,
//! however it ends.

use crate::config::{Config, NasSource};
use std::fs::File;
use std::io;
use std::path::Path;

/// A held lock; dropping it releases the lock.
pub struct Lock {
    _inner: Inner,
}

#[cfg(unix)]
type Inner = File;

#[cfg(windows)]
enum Inner {
    #[allow(dead_code)]
    File(File),
    #[allow(dead_code)]
    Mutex(std::os::windows::io::OwnedHandle),
}

fn busy(what: &str) -> String {
    format!("{what} is in use by another nasdisk process")
}

/// Locks the cache file.
pub fn lock_cache(cfg: &Config) -> Result<Lock, String> {
    let what = format!("the cache {}", cfg.cache_path.display());
    lock_file(&cfg.cache_path).map_err(|e| lock_error(&what, e))
}

/// Locks the NAS volume.
pub fn lock_nas(cfg: &Config) -> Result<Lock, String> {
    match &cfg.nas {
        NasSource::Path { path, .. } => {
            let what = format!("the NAS volume {}", path.display());
            lock_file(path).map_err(|e| lock_error(&what, e))
        }
        NasSource::Serial(serial) => lock_name(serial),
    }
}

fn lock_error(what: &str, e: io::Error) -> String {
    if e.kind() == io::ErrorKind::WouldBlock {
        busy(what)
    } else {
        format!("cannot lock {what}: {e}")
    }
}

#[cfg(unix)]
fn lock_file(path: &Path) -> io::Result<Lock> {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    let f = File::open(path)?;
    // SAFETY: f is an open descriptor for the duration of the call.
    if unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
        // EWOULDBLOCK maps to ErrorKind::WouldBlock.
        return Err(io::Error::last_os_error());
    }
    Ok(Lock { _inner: f })
}

/// A lock file for the NAS volume with this serial number (the volume has
/// no file of its own here), in /run/lock where it exists (shared by every
/// user and kept out of systemd's private /tmp), else in /tmp; on macOS in
/// /var/tmp, since macOS deletes what /tmp has not read for three days, a
/// held lock file too.
#[cfg(unix)]
fn lock_name(serial: &str) -> Result<Lock, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let clean: String = serial.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
    let dir = if cfg!(target_os = "macos") {
        Path::new("/private/var/tmp")
    } else if Path::new("/run/lock").is_dir() {
        Path::new("/run/lock")
    } else {
        Path::new("/tmp")
    };
    let path = dir.join(format!("nasdisk-nas-{clean}.lock"));
    let what = format!("the NAS volume {serial}");
    // Created readable by all, so that any user's nasdisk can lock it; a
    // file someone else made is opened without O_CREAT, which a sticky
    // directory refuses (fs.protected_regular).
    if !path.exists() {
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot create the lock file {}: {e}", path.display())),
        }
    }
    lock_file(&path).map_err(|e| lock_error(&what, e))
}

#[cfg(windows)]
mod ffi {
    use std::ffi::c_void;

    pub type Handle = *mut c_void;
    pub const LOCKFILE_FAIL_IMMEDIATELY: u32 = 1;
    pub const LOCKFILE_EXCLUSIVE_LOCK: u32 = 2;
    pub const ERROR_LOCK_VIOLATION: i32 = 33;
    pub const ERROR_ALREADY_EXISTS: u32 = 183;

    #[repr(C)]
    pub struct Overlapped {
        pub internal: usize,
        pub internal_high: usize,
        pub offset: u32,
        pub offset_high: u32,
        pub event: Handle,
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn LockFileEx(
            file: Handle,
            flags: u32,
            reserved: u32,
            low: u32,
            high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        pub fn CreateMutexW(attributes: *const c_void, initial_owner: i32, name: *const u16) -> Handle;
        pub fn GetLastError() -> u32;
    }
}

/// Locks one byte far beyond the end of the file. Windows byte-range locks
/// are mandatory, but nothing reads or writes there, so only another
/// process taking the same lock is stopped.
///
/// The handle is opened unbuffered, like the one that does the I/O. While
/// any buffered handle on a file has been read through (by anyone, such as
/// an antivirus scan at open), NTFS runs every unbuffered read of that file
/// one at a time: on a cache file that capped reads at about 12,500 a second
/// whatever the queue depth.
#[cfg(windows)]
fn lock_file(path: &Path) -> io::Result<Lock> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_NO_BUFFERING)
        .open(path)?;
    let mut ov = ffi::Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0xffff_fffe,
        offset_high: 0x7fff_ffff,
        event: std::ptr::null_mut(),
    };
    // SAFETY: a valid synchronous handle and OVERLAPPED; with
    // FAIL_IMMEDIATELY the call does not outlive `ov`.
    let ok = unsafe {
        ffi::LockFileEx(
            f.as_raw_handle(),
            ffi::LOCKFILE_EXCLUSIVE_LOCK | ffi::LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        )
    };
    if ok == 0 {
        let e = io::Error::last_os_error();
        return Err(if e.raw_os_error() == Some(ffi::ERROR_LOCK_VIOLATION) {
            io::ErrorKind::WouldBlock.into()
        } else {
            e
        });
    }
    Ok(Lock { _inner: Inner::File(f) })
}

/// A machine-wide named mutex for the NAS disk with this serial number:
/// the disk has no file to lock.
#[cfg(windows)]
fn lock_name(serial: &str) -> Result<Lock, String> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    let clean: String = serial.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let name: Vec<u16> =
        std::ffi::OsStr::new(&format!("Global\\nasdisk-nas-{clean}")).encode_wide().chain([0]).collect();
    // SAFETY: a NUL-terminated name and default security.
    let h = unsafe { ffi::CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    // SAFETY: reads the calling thread's last error.
    let err = unsafe { ffi::GetLastError() };
    if h.is_null() {
        return Err(format!("cannot lock the NAS volume {serial}: {}", io::Error::from_raw_os_error(err as i32)));
    }
    // SAFETY: h is a new handle that nothing else owns.
    let owned = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(h) };
    if err == ffi::ERROR_ALREADY_EXISTS {
        return Err(busy(&format!("the NAS volume {serial}")));
    }
    Ok(Lock { _inner: Inner::Mutex(owned) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("nasdisk-lock-test-{tag}-{}", std::process::id()));
        std::fs::write(&p, b"x").unwrap();
        p
    }

    #[test]
    fn a_second_lock_on_the_same_file_fails() {
        let p = temp_file("twice");
        let first = lock_file(&p).unwrap();
        assert_eq!(lock_file(&p).err().map(|e| e.kind()), Some(io::ErrorKind::WouldBlock));
        drop(first);
        drop(lock_file(&p).unwrap());
        std::fs::remove_file(&p).unwrap();
    }

    /// A buffered handle on the cache file makes NTFS serialize the
    /// unbuffered reads of it, so the lock's handle must be unbuffered too.
    #[cfg(windows)]
    #[test]
    fn the_lock_handle_is_unbuffered() {
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        struct IoStatusBlock {
            status: usize,
            information: usize,
        }
        #[link(name = "ntdll")]
        extern "system" {
            fn NtQueryInformationFile(
                file: *mut std::ffi::c_void,
                io: *mut IoStatusBlock,
                info: *mut std::ffi::c_void,
                len: u32,
                class: u32,
            ) -> i32;
        }
        const FILE_MODE_INFORMATION: u32 = 16;
        const FILE_NO_INTERMEDIATE_BUFFERING: u32 = 8;

        let p = temp_file("unbuffered");
        let lock = lock_file(&p).unwrap();
        let Inner::File(f) = &lock._inner else { panic!("a file lock holds a file") };
        let mut io = IoStatusBlock { status: 0, information: 0 };
        let mut mode = 0u32;
        // SAFETY: a valid handle, and buffers of the sizes passed.
        let status = unsafe {
            NtQueryInformationFile(f.as_raw_handle(), &mut io, (&mut mode as *mut u32).cast(), 4, FILE_MODE_INFORMATION)
        };
        assert_eq!(status, 0, "NtQueryInformationFile failed: {status:#x}");
        assert_ne!(mode & FILE_NO_INTERMEDIATE_BUFFERING, 0, "the lock handle is buffered (mode {mode:#x})");
        drop(lock);
        std::fs::remove_file(&p).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_nas_volume_by_serial_is_locked_by_name() {
        let serial = format!("Test-{}", std::process::id());
        let first = lock_name(&serial).unwrap();
        assert!(lock_name(&serial).err().unwrap().contains("in use"));
        drop(first);
        drop(lock_name(&serial).unwrap());
        for dir in ["/run/lock", "/tmp"] {
            let _ = std::fs::remove_file(format!("{dir}/nasdisk-nas-{}.lock", serial.to_lowercase().replace('-', "")));
        }
    }
}
