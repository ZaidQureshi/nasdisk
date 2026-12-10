//! Windows specifics: finding the NAS disk among the physical disks, keeping
//! it offline, and opening it and the cache file for parallel unbuffered
//! I/O.
//!
//! The NAS volume is an iSCSI disk that Windows sees as an ordinary physical
//! disk. nasdisk reads and writes it raw, so it must stay offline: then
//! Windows mounts nothing on it and Disk Management never offers to
//! initialize it, which would overwrite the volume header.

use crate::storage::{FileStorage, TrimMode};
use std::ffi::{c_void, OsStr};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const CREATE_NEW: u32 = 1;
const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
const FILE_ATTRIBUTE_COMPRESSED: u32 = 0x800;
const FILE_ATTRIBUTE_NOT_CONTENT_INDEXED: u32 = 0x2000;
const FILE_ATTRIBUTE_ENCRYPTED: u32 = 0x4000;
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
const TOKEN_ADJUST_PRIVILEGES: u32 = 0x20;
const TOKEN_QUERY: u32 = 0x8;
const SE_PRIVILEGE_ENABLED: u32 = 0x2;
const ERROR_NOT_ALL_ASSIGNED: i32 = 1300;
const SDDL_REVISION_1: u32 = 1;

const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002d_1400;
const IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES: u32 = 0x002d_9404;
const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00a0;
const IOCTL_DISK_GET_DISK_ATTRIBUTES: u32 = 0x0007_00f0;
const IOCTL_DISK_SET_DISK_ATTRIBUTES: u32 = 0x0007_c0f4;
const STORAGE_DEVICE_PROPERTY: u32 = 0;
const PROPERTY_STANDARD_QUERY: u32 = 0;
const DISK_ATTRIBUTE_OFFLINE: u64 = 0x1;
const DISK_ATTRIBUTE_READ_ONLY: u64 = 0x2;
const DEVICE_DSM_ACTION_TRIM: u32 = 1;

/// STORAGE_BUS_TYPE of an iSCSI disk.
pub const BUS_TYPE_ISCSI: u32 = 9;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Luid {
    low: u32,
    high: i32,
}

#[repr(C)]
struct TokenPrivileges {
    count: u32,
    luid: Luid,
    attributes: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn DeviceIoControl(
        device: *mut c_void,
        code: u32,
        in_buf: *const c_void,
        in_len: u32,
        out_buf: *mut c_void,
        out_len: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *const SecurityAttributes,
        disposition: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;
    fn SetFileValidData(file: *mut c_void, length: i64) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn LookupPrivilegeValueW(system: *const u16, name: *const u16, luid: *mut Luid) -> i32;
    fn AdjustTokenPrivileges(
        token: *mut c_void,
        disable_all: i32,
        new: *const TokenPrivileges,
        prev_len: u32,
        prev: *mut c_void,
        returned: *mut u32,
    ) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

/// DeviceIoControl with buffered input and output; returns the bytes
/// written to `out`.
fn ioctl(f: &File, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
    let mut n = 0u32;
    // SAFETY: the buffers are valid for the lengths passed, and the call is
    // synchronous.
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            code,
            if input.is_empty() { null() } else { input.as_ptr().cast() },
            input.len() as u32,
            if out.is_empty() { null_mut() } else { out.as_mut_ptr().cast() },
            out.len() as u32,
            &mut n,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// What Windows reports about a physical disk.
#[derive(Clone, Debug)]
pub struct DiskInfo {
    pub number: u32,
    pub size: u64,
    /// Logical sector size.
    pub sector: u32,
    pub vendor: String,
    pub product: String,
    /// The unit serial number (SCSI VPD page 0x80).
    pub serial: String,
    pub bus_type: u32,
    pub offline: bool,
    pub read_only: bool,
}

impl DiskInfo {
    pub fn path(&self) -> String {
        disk_path(self.number)
    }
}

fn disk_path(number: u32) -> String {
    format!(r"\\.\PhysicalDrive{number}")
}

/// Asks Windows about one physical disk. Needs no special rights.
pub fn query_disk(number: u32) -> io::Result<DiskInfo> {
    let f = OpenOptions::new().access_mode(0).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(disk_path(number))?;
    let mut g = [0u8; 256];
    ioctl(&f, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut g)?;
    // DISK_GEOMETRY_EX: BytesPerSector at 20, DiskSize at 24.
    let sector = le32(&g, 20);
    let size = le64(&g, 24);

    let mut q = [0u8; 12];
    q[0..4].copy_from_slice(&STORAGE_DEVICE_PROPERTY.to_le_bytes());
    q[4..8].copy_from_slice(&PROPERTY_STANDARD_QUERY.to_le_bytes());
    let mut d = vec![0u8; 1024];
    let n = ioctl(&f, IOCTL_STORAGE_QUERY_PROPERTY, &q, &mut d)?;
    d.truncate(n);
    // STORAGE_DEVICE_DESCRIPTOR: string offsets at 12 (vendor), 16
    // (product) and 24 (serial), bus type at 28.
    let text = |at: usize| -> String {
        if d.len() < at + 4 {
            return String::new();
        }
        let off = le32(&d, at) as usize;
        if off == 0 || off >= d.len() {
            return String::new();
        }
        let raw = &d[off..];
        let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
        String::from_utf8_lossy(&raw[..end]).trim().to_string()
    };
    let bus_type = if d.len() >= 32 { le32(&d, 28) } else { 0 };

    let mut a = [0u8; 16];
    let attrs = ioctl(&f, IOCTL_DISK_GET_DISK_ATTRIBUTES, &[], &mut a).map(|_| le64(&a, 8)).unwrap_or(0);
    Ok(DiskInfo {
        number,
        size,
        sector,
        vendor: text(12),
        product: text(16),
        serial: text(24),
        bus_type,
        offline: attrs & DISK_ATTRIBUTE_OFFLINE != 0,
        read_only: attrs & DISK_ATTRIBUTE_READ_ONLY != 0,
    })
}

/// Every physical disk Windows can tell us about.
pub fn list_disks() -> Vec<DiskInfo> {
    (0..128).filter_map(|n| query_disk(n).ok()).collect()
}

/// The one disk with this unit serial number.
pub fn find_disk_by_serial(serial: &str) -> io::Result<DiskInfo> {
    let mut found: Vec<DiskInfo> =
        list_disks().into_iter().filter(|d| d.serial.eq_ignore_ascii_case(serial.trim())).collect();
    match found.len() {
        0 => Err(io::Error::new(io::ErrorKind::NotFound, format!("no disk has serial number {serial:?}"))),
        1 => Ok(found.pop().unwrap()),
        n => Err(io::Error::other(format!(
            "{n} disks have serial number {serial:?}; is the NAS target logged in twice without MPIO?"
        ))),
    }
}

/// Takes a disk offline or brings it online, persistently. Needs
/// administrator rights.
pub fn set_disk_offline(number: u32, offline: bool) -> io::Result<()> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(disk_path(number))?;
    // SET_DISK_ATTRIBUTES: Version (its size) 0, Persist 4, Attributes 8,
    // AttributesMask 16, reserved to 40.
    let mut b = [0u8; 40];
    b[0..4].copy_from_slice(&40u32.to_le_bytes());
    b[4] = 1;
    b[8..16].copy_from_slice(&(if offline { DISK_ATTRIBUTE_OFFLINE } else { 0 }).to_le_bytes());
    b[16..24].copy_from_slice(&DISK_ATTRIBUTE_OFFLINE.to_le_bytes());
    ioctl(&f, IOCTL_DISK_SET_DISK_ATTRIBUTES, &b, &mut [])?;
    Ok(())
}

/// Opens a physical disk for raw unbuffered I/O through `handles` handles,
/// so that many requests can run at once. Needs administrator rights.
pub fn open_disk(number: u32, handles: usize) -> io::Result<FileStorage> {
    let info = query_disk(number)?;
    if !info.sector.is_power_of_two() || !(512..=4096).contains(&info.sector) {
        return Err(io::Error::other(format!("disk {number} has unsupported {}-byte sectors", info.sector)));
    }
    let files = (0..handles.max(1))
        .map(|_| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_NO_BUFFERING)
                .open(info.path())
        })
        .collect::<io::Result<Vec<File>>>()?;
    Ok(FileStorage::from_files(files, info.size, info.sector, true, TrimMode::Disk))
}

/// Trims a byte range of a raw disk (SCSI UNMAP on an iSCSI disk), in
/// pieces of at most 1 GiB.
pub(crate) fn trim_disk(f: &File, off: u64, len: u64) -> io::Result<()> {
    const MAX: u64 = 1 << 30;
    let end = off + len;
    let mut at = off;
    while at < end {
        let n = (end - at).min(MAX);
        // DEVICE_MANAGE_DATA_SET_ATTRIBUTES (28 bytes) then one
        // DEVICE_DATA_SET_RANGE at the next 8-byte boundary.
        let mut b = [0u8; 48];
        b[0..4].copy_from_slice(&28u32.to_le_bytes());
        b[4..8].copy_from_slice(&DEVICE_DSM_ACTION_TRIM.to_le_bytes());
        b[20..24].copy_from_slice(&32u32.to_le_bytes());
        b[24..28].copy_from_slice(&16u32.to_le_bytes());
        b[32..40].copy_from_slice(&at.to_le_bytes());
        b[40..48].copy_from_slice(&n.to_le_bytes());
        ioctl(f, IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES, &b, &mut [])?;
        at += n;
    }
    Ok(())
}

/// Enables a privilege the process token holds but has disabled.
fn enable_privilege(name: &str) -> io::Result<()> {
    let mut token = null_mut();
    // SAFETY: plain Win32 calls with valid pointers; the token handle is
    // closed on every path.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut luid = Luid { low: 0, high: 0 };
        let w = wide(OsStr::new(name));
        if LookupPrivilegeValueW(null(), w.as_ptr(), &mut luid) == 0 {
            let e = io::Error::last_os_error();
            CloseHandle(token);
            return Err(e);
        }
        let tp = TokenPrivileges { count: 1, luid, attributes: SE_PRIVILEGE_ENABLED };
        let ok = AdjustTokenPrivileges(token, 0, &tp, 0, null_mut(), null_mut());
        let e = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 || e.raw_os_error() == Some(ERROR_NOT_ALL_ASSIGNED) {
            return Err(io::Error::other(format!("the process does not hold {name}")));
        }
    }
    Ok(())
}

/// Creates a new file that only SYSTEM and Administrators can open.
fn create_restricted(path: &Path, flags: u32) -> io::Result<File> {
    let sddl = wide(OsStr::new("D:P(A;;FA;;;SY)(A;;FA;;;BA)"));
    let mut sd = null_mut();
    // SAFETY: valid NUL-terminated string and out pointer.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut())
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let sa = SecurityAttributes { length: size_of::<SecurityAttributes>() as u32, descriptor: sd, inherit: 0 };
    let name = wide(path.as_os_str());
    // SAFETY: valid arguments; the descriptor is freed right after.
    let h = unsafe { CreateFileW(name.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, &sa, CREATE_NEW, flags, null_mut()) };
    let err = io::Error::last_os_error();
    // SAFETY: sd came from ConvertStringSecurityDescriptorToSecurityDescriptorW.
    unsafe { LocalFree(sd) };
    if h.is_null() || h as isize == -1 {
        return Err(err);
    }
    // SAFETY: h is a fresh handle that nothing else owns.
    Ok(unsafe { File::from_raw_handle(h) })
}

/// Creates a new file for secrets: only SYSTEM and Administrators can open
/// it.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    create_restricted(path, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED)
}

/// How [`create_cache_file`] allocated the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allocation {
    /// Marked valid without writing (SetFileValidData): instant.
    ValidDataSet,
    /// Written with zeros, because the volume privilege was unavailable.
    ZeroFilled,
}

/// Creates a cache file of `size` bytes: fully allocated so that writes
/// never wait for NTFS to extend or zero it, readable only by SYSTEM and
/// Administrators, and excluded from content indexing. `progress` is called
/// with the bytes written while zero-filling.
pub fn create_cache_file(path: &Path, size: u64, progress: &mut dyn FnMut(u64)) -> io::Result<Allocation> {
    if size % 4096 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the cache file size must be a multiple of 4 KiB"));
    }
    let file = create_restricted(path, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED | FILE_FLAG_NO_BUFFERING)?;
    let h = file.as_raw_handle();
    let result = (|| {
        file.set_len(size)?;
        // SAFETY: h is open for writing.
        if enable_privilege("SeManageVolumePrivilege").is_ok() && unsafe { SetFileValidData(h, size as i64) } != 0 {
            file.sync_all()?;
            return Ok(Allocation::ValidDataSet);
        }
        let zeros = crate::align::AlignedBuf::zeroed(8 << 20);
        let mut at = 0u64;
        while at < size {
            let n = (size - at).min(zeros.len() as u64) as usize;
            std::os::windows::fs::FileExt::seek_write(&file, &zeros[..n], at)?;
            at += n as u64;
            progress(at);
        }
        file.sync_all()?;
        Ok(Allocation::ZeroFilled)
    })();
    if result.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Opens the cache file for unbuffered I/O through `handles` handles. It
/// cannot be deleted or renamed while open.
pub fn open_cache_file(path: &Path, handles: usize) -> io::Result<FileStorage> {
    let open = || {
        OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_NO_BUFFERING)
            .open(path)
    };
    let first = open()?;
    let meta = first.metadata()?;
    let bad =
        meta.file_attributes() & (FILE_ATTRIBUTE_COMPRESSED | FILE_ATTRIBUTE_ENCRYPTED | FILE_ATTRIBUTE_SPARSE_FILE);
    if bad != 0 {
        return Err(io::Error::other(format!(
            "{} is compressed, encrypted or sparse (attributes {bad:#x}); create it again in a plain folder",
            path.display()
        )));
    }
    let mut files = vec![first];
    for _ in 1..handles.max(1) {
        files.push(open()?);
    }
    Ok(FileStorage::from_files(files, meta.len() / 4096 * 4096, 4096, true, TrimMode::Ignore))
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<TokenPrivileges>() == 16);
    assert!(size_of::<SecurityAttributes>() == 24);
};
