//! Windows specifics: finding the NAS disk among the physical disks, keeping
//! it offline, and opening it and the cache file for parallel unbuffered
//! I/O; and, for the service, logging the iSCSI initiator in and out and
//! dismounting the volumes of a disk.
//!
//! The NAS volume is an iSCSI disk that Windows sees as an ordinary physical
//! disk. nasdisk reads and writes it raw, so it must stay offline: then
//! Windows mounts nothing on it and Disk Management never offers to
//! initialize it, which would overwrite the volume header.

use crate::storage::{FileStorage, IoMode, TrimMode};
use std::cell::RefCell;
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
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const FILE_SKIP_SET_EVENT_ON_HANDLE: u8 = 0x2;
const ERROR_IO_PENDING: i32 = 997;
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
const IOCTL_DISK_UPDATE_DRIVE_SIZE: u32 = 0x0007_c0c8;
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
const STORAGE_DEVICE_PROPERTY: u32 = 0;
const PROPERTY_STANDARD_QUERY: u32 = 0;
const DISK_ATTRIBUTE_OFFLINE: u64 = 0x1;
const DISK_ATTRIBUTE_READ_ONLY: u64 = 0x2;
const DEVICE_DSM_ACTION_TRIM: u32 = 1;
/// The trimmed ranges hold no file data. Without it the disk class driver
/// refuses trims (STATUS_TRIM_READ_ZERO_NOT_SUPPORTED, Win32 error 326,
/// "Device does not support file-level TRIM") on disks that do not promise
/// to read zeros afterwards, as the TrueNAS LUN does not.
const DEVICE_DSM_FLAG_TRIM_NOT_FS_ALLOCATED: u32 = 0x8000_0000;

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

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: *mut c_void,
}

#[link(name = "kernel32")]
extern "system" {
    fn ReadFile(file: *mut c_void, buf: *mut c_void, len: u32, read: *mut u32, overlapped: *mut Overlapped) -> i32;
    fn WriteFile(
        file: *mut c_void,
        buf: *const c_void,
        len: u32,
        written: *mut u32,
        overlapped: *mut Overlapped,
    ) -> i32;
    fn GetOverlappedResult(file: *mut c_void, overlapped: *const Overlapped, done: *mut u32, wait: i32) -> i32;
    fn CreateEventW(security: *const c_void, manual_reset: i32, initial: i32, name: *const u16) -> *mut c_void;
    fn FlushFileBuffers(file: *mut c_void) -> i32;
    fn SetFileCompletionNotificationModes(file: *mut c_void, flags: u8) -> i32;
    fn DeviceIoControl(
        device: *mut c_void,
        code: u32,
        in_buf: *const c_void,
        in_len: u32,
        out_buf: *mut c_void,
        out_len: u32,
        returned: *mut u32,
        overlapped: *mut Overlapped,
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
    fn FindFirstVolumeW(name: *mut u16, len: u32) -> *mut c_void;
    fn FindNextVolumeW(find: *mut c_void, name: *mut u16, len: u32) -> i32;
    fn FindVolumeClose(find: *mut c_void) -> i32;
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

/// ISCSI_UNIQUE_SESSION_ID (also the connection id).
#[repr(C)]
#[derive(Clone, Copy)]
struct IscsiUniqueId {
    adapter_unique: u64,
    adapter_specific: u64,
}

/// ISCSI_LOGIN_OPTIONS.
#[repr(C)]
struct LoginOptions {
    version: u32,
    information_specified: u32,
    login_flags: u32,
    auth_type: i32,
    header_digest: i32,
    data_digest: i32,
    maximum_connections: u32,
    default_time2wait: u32,
    default_time2retain: u32,
    username_length: u32,
    password_length: u32,
    username: *const u8,
    password: *const u8,
}

/// ISCSI_TARGET_PORTALW: SymbolicName[256], Address[256], Socket.
#[repr(C)]
struct TargetPortal {
    symbolic_name: [u16; 256],
    address: [u16; 256],
    socket: u16,
}

/// ISCSI_TARGET_PORTAL_GROUPW with one portal.
#[repr(C)]
struct PortalGroup {
    count: u32,
    portal: TargetPortal,
}

#[link(name = "iscsidsc")]
extern "system" {
    fn GetIScsiSessionListW(buffer_size: *mut u32, session_count: *mut u32, sessions: *mut c_void) -> u32;
    fn GetDevicesForIScsiSessionW(session: *const IscsiUniqueId, count: *mut u32, devices: *mut c_void) -> u32;
    fn AddIScsiStaticTargetW(
        target: *const u16,
        alias: *const u16,
        flags: u32,
        persist: u8,
        mappings: *const c_void,
        login: *const LoginOptions,
        portals: *const PortalGroup,
    ) -> u32;
    fn LoginIScsiTargetW(
        target: *const u16,
        informational: u8,
        initiator: *const u16,
        initiator_port: u32,
        portal: *const TargetPortal,
        security_flags: u64,
        mappings: *const c_void,
        login: *const LoginOptions,
        key_size: u32,
        key: *const u8,
        persistent: u8,
        session: *mut IscsiUniqueId,
        connection: *mut IscsiUniqueId,
    ) -> u32;
    fn LogoutIScsiTarget(session: *const IscsiUniqueId) -> u32;
    fn ReportIScsiPersistentLoginsW(count: *mut u32, logins: *mut c_void, buffer_size: *mut u32) -> u32;
    fn GetIScsiInitiatorNodeNameW(name: *mut u16) -> u32;
}

const ISCSI_ANY_INITIATOR_PORT: u32 = u32::MAX;
const ISCSI_LOGIN_OPTIONS_USERNAME: u32 = 0x20;
const ISCSI_LOGIN_OPTIONS_PASSWORD: u32 = 0x40;
const ISCSI_LOGIN_OPTIONS_AUTH_TYPE: u32 = 0x80;
const ISCSI_CHAP_AUTH_TYPE: i32 = 1;

/// iSCSI initiator status codes (iscsierr.h) that callers act on.
pub const ISDSC_TARGET_ALREADY_EXISTS: u32 = 0xEFFF_0018;
pub const ISDSC_INVALID_SESSION_ID: u32 = 0xEFFF_001C;
pub const ISDSC_SESSION_BUSY: u32 = 0xEFFF_001F;
pub const ISDSC_TARGET_ALREADY_LOGGED_IN: u32 = 0xEFFF_003F;
pub const ISDSC_DEVICE_BUSY_ON_SESSION: u32 = 0xEFFF_0040;

const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_MORE_DATA: u32 = 234;
const FILE_DEVICE_DISK: u32 = 7;

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

/// DeviceIoControl with buffered input and output on a synchronous handle;
/// returns the bytes written to `out`.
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

/// A handle that device controls can be sent through.
pub(crate) enum Ioctl<'a> {
    Sync(&'a File),
    Overlapped(&'a OverlappedFile),
}

impl Ioctl<'_> {
    fn call(&self, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
        match self {
            Ioctl::Sync(f) => ioctl(f, code, input, out),
            Ioctl::Overlapped(f) => f.ioctl(code, input, out),
        }
    }
}

/// An event for this thread's overlapped requests, closed when the thread
/// ends.
struct Event(*mut c_void);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateEventW and is closed only here.
        unsafe { CloseHandle(self.0) };
    }
}

thread_local! {
    static EVENT: RefCell<Option<Event>> = const { RefCell::new(None) };
}

fn thread_event() -> io::Result<*mut c_void> {
    EVENT.with(|e| {
        let mut e = e.borrow_mut();
        if let Some(ev) = &*e {
            return Ok(ev.0);
        }
        // Manual reset, as GetOverlappedResult expects; every request
        // resets it when it starts.
        // SAFETY: no name and no security attributes.
        let h = unsafe { CreateEventW(null(), 1, 0, null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        *e = Some(Event(h));
        Ok(h)
    })
}

/// A file or disk opened for overlapped I/O. Every request names its offset
/// and waits for its own completion on a per-thread event, so requests from
/// different threads run at the same time. The std I/O methods of the
/// underlying `File` must never be used on it: they expect a synchronous
/// handle.
pub(crate) struct OverlappedFile {
    file: File,
}

impl OverlappedFile {
    fn new(file: File) -> Self {
        // Completions need not signal the file handle itself: requests wait
        // on their own events. Best effort.
        // SAFETY: a valid handle.
        unsafe { SetFileCompletionNotificationModes(file.as_raw_handle(), FILE_SKIP_SET_EVENT_ON_HANDLE) };
        OverlappedFile { file }
    }

    /// Starts a request with `start`, which gets the OVERLAPPED to use, and
    /// waits for it. Returns the bytes transferred.
    fn request(&self, off: u64, start: impl FnOnce(*mut Overlapped) -> i32) -> io::Result<u32> {
        let event = thread_event()?;
        let mut ov =
            Overlapped { internal: 0, internal_high: 0, offset: off as u32, offset_high: (off >> 32) as u32, event };
        if start(&mut ov as *mut Overlapped) == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_IO_PENDING) {
                // The request did not start.
                return Err(e);
            }
        }
        let mut n = 0u32;
        // Waits until the request is complete, so `ov` and the buffer it
        // uses outlive it.
        // SAFETY: ov is the OVERLAPPED of a request started on this handle.
        if unsafe { GetOverlappedResult(self.file.as_raw_handle(), &ov, &mut n, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n)
    }

    pub(crate) fn read_at(&self, mut off: u64, mut buf: &mut [u8]) -> io::Result<()> {
        let h = self.file.as_raw_handle();
        while !buf.is_empty() {
            let len = buf.len().min(1 << 30) as u32;
            let p = buf.as_mut_ptr();
            // SAFETY: p is valid for len bytes until the request completes,
            // which `request` waits for.
            let n = self.request(off, |ov| unsafe { ReadFile(h, p.cast(), len, null_mut(), ov) })?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf = &mut buf[n as usize..];
            off += n as u64;
        }
        Ok(())
    }

    pub(crate) fn write_at(&self, mut off: u64, mut buf: &[u8]) -> io::Result<()> {
        let h = self.file.as_raw_handle();
        while !buf.is_empty() {
            let len = buf.len().min(1 << 30) as u32;
            let p = buf.as_ptr();
            // SAFETY: as for read_at.
            let n = self.request(off, |ov| unsafe { WriteFile(h, p.cast(), len, null_mut(), ov) })?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            buf = &buf[n as usize..];
            off += n as u64;
        }
        Ok(())
    }

    pub(crate) fn flush(&self) -> io::Result<()> {
        // SAFETY: a valid handle; FlushFileBuffers is synchronous on any
        // handle.
        if unsafe { FlushFileBuffers(self.file.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
        let h = self.file.as_raw_handle();
        let (ip, il) = (if input.is_empty() { null() } else { input.as_ptr().cast() }, input.len() as u32);
        let (op, ol) = (if out.is_empty() { null_mut() } else { out.as_mut_ptr().cast() }, out.len() as u32);
        // SAFETY: the buffers stay valid until the request completes.
        let n = self.request(0, |ov| unsafe { DeviceIoControl(h, code, ip, il, op, ol, null_mut(), ov) })?;
        Ok(n as usize)
    }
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

/// Vendor of the disks our own iSCSI target serves (its INQUIRY data).
pub const LOOPBACK_VENDOR: &str = "NASDISK";

/// What Windows read about a disk when it arrived: vendor, product, unit
/// serial number and bus type.
struct Descriptor {
    vendor: String,
    product: String,
    serial: String,
    bus_type: u32,
}

fn open_query(number: u32) -> io::Result<File> {
    OpenOptions::new().access_mode(0).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(disk_path(number))
}

/// The disk's descriptor, answered from what Windows kept when the disk
/// arrived, without sending the disk anything. So it does not wait on a
/// disk whose target is down, such as our own loopback disk while serve
/// restarts: the initiator holds that disk's requests until serve is back,
/// for up to a minute, and a serve that asked it would wait for itself.
fn descriptor(f: &File) -> io::Result<Descriptor> {
    let mut q = [0u8; 12];
    q[0..4].copy_from_slice(&STORAGE_DEVICE_PROPERTY.to_le_bytes());
    q[4..8].copy_from_slice(&PROPERTY_STANDARD_QUERY.to_le_bytes());
    let mut d = vec![0u8; 1024];
    let n = ioctl(f, IOCTL_STORAGE_QUERY_PROPERTY, &q, &mut d)?;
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
    Ok(Descriptor { vendor: text(12), product: text(16), serial: text(24), bus_type })
}

/// The rest of what we want to know: size and sector size (the geometry,
/// which can send the disk a READ CAPACITY), and the offline and read-only
/// attributes.
fn details(f: &File, number: u32, d: Descriptor) -> io::Result<DiskInfo> {
    let mut g = [0u8; 256];
    ioctl(f, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut g)?;
    // DISK_GEOMETRY_EX: BytesPerSector at 20, DiskSize at 24.
    let sector = le32(&g, 20);
    let size = le64(&g, 24);
    let mut a = [0u8; 16];
    let attrs = ioctl(f, IOCTL_DISK_GET_DISK_ATTRIBUTES, &[], &mut a).map(|_| le64(&a, 8)).unwrap_or(0);
    Ok(DiskInfo {
        number,
        size,
        sector,
        vendor: d.vendor,
        product: d.product,
        serial: d.serial,
        bus_type: d.bus_type,
        offline: attrs & DISK_ATTRIBUTE_OFFLINE != 0,
        read_only: attrs & DISK_ATTRIBUTE_READ_ONLY != 0,
    })
}

/// Asks Windows about one physical disk. Needs no special rights.
pub fn query_disk(number: u32) -> io::Result<DiskInfo> {
    let f = open_query(number)?;
    let d = descriptor(&f)?;
    details(&f, number, d)
}

/// Every physical disk Windows can tell us about.
pub fn list_disks() -> Vec<DiskInfo> {
    (0..128).filter_map(|n| query_disk(n).ok()).collect()
}

/// The one disk with this unit serial number. Only that disk is asked
/// anything that can reach the device, and our own loopback disks are
/// never candidates (see [`descriptor`]).
pub fn find_disk_by_serial(serial: &str) -> io::Result<DiskInfo> {
    let want = serial.trim();
    let mut found = Vec::new();
    for n in 0..128 {
        let Ok(f) = open_query(n) else { continue };
        let Ok(d) = descriptor(&f) else { continue };
        if d.vendor.eq_ignore_ascii_case(LOOPBACK_VENDOR) || !d.serial.eq_ignore_ascii_case(want) {
            continue;
        }
        found.push(details(&f, n, d)?);
    }
    match found.len() {
        0 => Err(io::Error::new(io::ErrorKind::NotFound, format!("no disk has serial number {serial:?}"))),
        1 => Ok(found.pop().unwrap()),
        n => Err(io::Error::other(format!(
            "{n} disks have serial number {serial:?}; is the NAS target logged in twice without MPIO?"
        ))),
    }
}

/// Sizes and offsets of the iscsidsc.h structures on 64-bit Windows.
/// ISCSI_SESSION_INFOW: SessionId (16 bytes), InitiatorName,
/// TargetNodeName and TargetName (pointers), ISID[6] at 40, TSID[2] at 46,
/// ConnectionCount at 48, Connections (pointer) at 56.
const SESSION_INFO_SIZE: usize = 64;
/// ISCSI_CONNECTION_INFOW: ConnectionId (16 bytes), InitiatorAddress and
/// TargetAddress (pointers), InitiatorSocket at 32, TargetSocket at 34,
/// CID[2] at 36.
const CONNECTION_INFO_SIZE: usize = 40;
/// ISCSI_DEVICE_ON_SESSIONW: InitiatorName[256] and TargetName[224]
/// (UTF-16), SCSI_ADDRESS at 960, the interface GUID at 968,
/// DeviceInterfaceName[260] at 984, LegacyName[260] at 1504,
/// STORAGE_DEVICE_NUMBER (type, number, partition) at 2024 and
/// DeviceInstance at 2036.
const DEVICE_ON_SESSION_SIZE: usize = 2040;
const DEVICE_LEGACY_NAME: usize = 1504;
const DEVICE_NUMBER: usize = 2024;

/// PERSISTENT_ISCSI_LOGIN_INFOW, of which only the target's name (the
/// first field) is read.
#[repr(C)]
#[allow(dead_code)]
struct PersistentLoginInfo {
    target_name: [u16; 224],
    informational: u8,
    initiator_instance: [u16; 256],
    initiator_port: u32,
    portal: TargetPortal,
    security_flags: u64,
    mappings: *const c_void,
    login: LoginOptions,
}
const PERSISTENT_LOGIN_SIZE: usize = std::mem::size_of::<PersistentLoginInfo>();
const _: () = assert!(PERSISTENT_LOGIN_SIZE == 2080);

/// A buffer the iSCSI API fills, aligned for the structures it writes.
struct ApiBuf(Vec<u64>);

impl ApiBuf {
    fn new(bytes: usize) -> ApiBuf {
        ApiBuf(vec![0u64; bytes.div_ceil(8)])
    }
    fn len(&self) -> usize {
        self.0.len() * 8
    }
    fn ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }
    fn bytes(&self) -> &[u8] {
        // SAFETY: a u64 slice viewed as the bytes it holds.
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), self.len()) }
    }
    /// The offset in the buffer of a pointer the API stored in it.
    fn offset_of(&self, ptr: u64) -> Option<usize> {
        let base = self.0.as_ptr() as u64;
        (ptr >= base && ptr < base + self.len() as u64).then(|| (ptr - base) as usize)
    }
    /// The NUL-terminated UTF-16 string at a pointer stored in the buffer.
    fn string_at(&self, ptr: u64) -> String {
        let Some(off) = self.offset_of(ptr) else { return String::new() };
        utf16_until_nul(&self.bytes()[off..])
    }
}

fn utf16_until_nul(b: &[u8]) -> String {
    let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}

/// What identifies the iSCSI login that reaches physical disk `number`:
/// the session's id and TSIH, and each connection's id, CID and local
/// port. After the target restarts, the initiator logs in again, and the
/// new login differs in at least one of them. `None` if the disk is not on
/// an iSCSI session of the Microsoft initiator.
pub fn iscsi_connection(number: u32) -> io::Result<Option<String>> {
    let (buf, count) = session_list()?;
    let b = buf.bytes();
    let path = disk_path(number);
    for i in 0..count as usize {
        let at = i * SESSION_INFO_SIZE;
        if at + SESSION_INFO_SIZE > b.len() {
            break;
        }
        let id = IscsiUniqueId { adapter_unique: le64(b, at), adapter_specific: le64(b, at + 8) };
        if !session_has_disk(&id, number, &path)? {
            continue;
        }
        let tsih = u16::from_be_bytes([b[at + 46], b[at + 47]]);
        let mut s = format!("session {:x}-{:x} TSIH {tsih}", id.adapter_unique, id.adapter_specific);
        let conns = le32(b, at + 48) as usize;
        let Some(first) = buf.offset_of(le64(b, at + 56)) else { return Ok(Some(s)) };
        for c in 0..conns {
            let ca = first + c * CONNECTION_INFO_SIZE;
            if ca + CONNECTION_INFO_SIZE > b.len() {
                break;
            }
            let local = buf.string_at(le64(b, ca + 16));
            let port = u16::from_le_bytes([b[ca + 32], b[ca + 33]]);
            let cid = u16::from_be_bytes([b[ca + 36], b[ca + 37]]);
            s += &format!(", connection {:x}-{:x} CID {cid} from {local}:{port}", le64(b, ca), le64(b, ca + 8));
        }
        return Ok(Some(s));
    }
    Ok(None)
}

/// The initiator's sessions, as GetIScsiSessionListW returns them: the
/// buffer and the number of ISCSI_SESSION_INFOW entries at its start.
fn session_list() -> io::Result<(ApiBuf, u32)> {
    let mut size = 16u32 << 10;
    loop {
        if size > 16 << 20 {
            return Err(io::Error::other("GetIScsiSessionListW wants more than 16 MiB"));
        }
        let mut buf = ApiBuf::new(size as usize);
        let (mut want, mut count) = (size, 0u32);
        // SAFETY: the buffer holds `size` bytes, aligned for the structures.
        let r = unsafe { GetIScsiSessionListW(&mut want, &mut count, buf.ptr()) };
        match r {
            0 => return Ok((buf, count)),
            ERROR_INSUFFICIENT_BUFFER | ERROR_MORE_DATA => size = want.max(size.saturating_mul(2)),
            e => return Err(iscsi_error("GetIScsiSessionListW", e)),
        }
    }
}

/// A session's devices: each one's legacy name (`\\.\PhysicalDriveN`),
/// device type and number.
fn session_devices(id: &IscsiUniqueId) -> io::Result<Vec<(String, u32, u32)>> {
    let mut count = 4u32;
    loop {
        let mut buf = ApiBuf::new(count as usize * DEVICE_ON_SESSION_SIZE);
        let mut n = count;
        // SAFETY: the buffer holds `n` device entries.
        let r = unsafe { GetDevicesForIScsiSessionW(id, &mut n, buf.ptr()) };
        match r {
            0 => {
                let b = buf.bytes();
                return Ok((0..n as usize)
                    .map(|i| i * DEVICE_ON_SESSION_SIZE)
                    .filter(|at| at + DEVICE_ON_SESSION_SIZE <= b.len())
                    .map(|at| {
                        let legacy = utf16_until_nul(&b[at + DEVICE_LEGACY_NAME..at + DEVICE_NUMBER]);
                        (legacy, le32(b, at + DEVICE_NUMBER), le32(b, at + DEVICE_NUMBER + 4))
                    })
                    .collect());
            }
            ERROR_INSUFFICIENT_BUFFER | ERROR_MORE_DATA if n > count && n < 4096 => count = n,
            e => return Err(iscsi_error("GetDevicesForIScsiSessionW", e)),
        }
    }
}

/// Whether physical disk `number` (path `path`) is one of a session's
/// devices.
fn session_has_disk(id: &IscsiUniqueId, number: u32, path: &str) -> io::Result<bool> {
    Ok(session_devices(id)?
        .iter()
        .any(|(legacy, kind, num)| legacy.eq_ignore_ascii_case(path) || (*kind == FILE_DEVICE_DISK && *num == number)))
}

/// Takes a disk offline or brings it online, persistently. Needs
/// administrator rights.
pub fn set_disk_offline(number: u32, offline: bool) -> io::Result<()> {
    set_disk_attributes(number, if offline { DISK_ATTRIBUTE_OFFLINE } else { 0 }, DISK_ATTRIBUTE_OFFLINE, true)
}

/// Brings a disk online and clears its read-only mark, persistently: how
/// the served drive must be, whatever Windows remembered about it. Needs
/// administrator rights.
pub fn set_disk_online_writable(number: u32) -> io::Result<()> {
    set_disk_attributes(number, 0, DISK_ATTRIBUTE_OFFLINE | DISK_ATTRIBUTE_READ_ONLY, true)
}

/// Takes a disk offline until it next arrives, which dismounts its
/// volumes even with files open. Needs administrator rights.
pub fn set_disk_offline_for_now(number: u32) -> io::Result<()> {
    set_disk_attributes(number, DISK_ATTRIBUTE_OFFLINE, DISK_ATTRIBUTE_OFFLINE, false)
}

/// Takes a disk offline and clears Windows' read-only mark on it,
/// persistently: how nasdisk wants the NAS disk, which only it uses. A
/// disk Windows finds anew can come up read-only (SAN policy). Needs
/// administrator rights.
pub fn set_disk_offline_writable(number: u32) -> io::Result<()> {
    set_disk_attributes(number, DISK_ATTRIBUTE_OFFLINE, DISK_ATTRIBUTE_OFFLINE | DISK_ATTRIBUTE_READ_ONLY, true)
}

fn set_disk_attributes(number: u32, attributes: u64, mask: u64, persist: bool) -> io::Result<()> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(disk_path(number))?;
    // SET_DISK_ATTRIBUTES: Version (its size) 0, Persist 4, Attributes 8,
    // AttributesMask 16, reserved to 40.
    let mut b = [0u8; 40];
    b[0..4].copy_from_slice(&40u32.to_le_bytes());
    b[4] = u8::from(persist);
    b[8..16].copy_from_slice(&attributes.to_le_bytes());
    b[16..24].copy_from_slice(&mask.to_le_bytes());
    ioctl(&f, IOCTL_DISK_SET_DISK_ATTRIBUTES, &b, &mut [])?;
    Ok(())
}

/// Has Windows read a disk's size again: it keeps the size it read when
/// the disk appeared, so an iSCSI disk whose volume grew on the NAS looks
/// as big as before until then. Needs administrator rights.
pub fn update_disk_size(number: u32) -> io::Result<()> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(disk_path(number))?;
    // The disk's DISK_GEOMETRY comes back: 24 bytes.
    let mut g = [0u8; 24];
    ioctl(&f, IOCTL_DISK_UPDATE_DRIVE_SIZE, &[], &mut g)?;
    Ok(())
}

/// Opens a physical disk for raw unbuffered I/O that many requests can use
/// at once. Needs administrator rights.
pub fn open_disk(number: u32, mode: IoMode) -> io::Result<FileStorage> {
    let info = query_disk(number)?;
    if !info.sector.is_power_of_two() || !(512..=4096).contains(&info.sector) {
        return Err(io::Error::other(format!("disk {number} has unsupported {}-byte sectors", info.sector)));
    }
    let open = |flags: u32| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(flags)
            .open(info.path())
    };
    Ok(match mode {
        IoMode::Handles(n) => {
            let files = (0..n.max(1)).map(|_| open(FILE_FLAG_NO_BUFFERING)).collect::<io::Result<Vec<File>>>()?;
            FileStorage::from_files(files, info.size, info.sector, true, TrimMode::Disk)
        }
        IoMode::Overlapped => {
            let f = OverlappedFile::new(open(FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED)?);
            FileStorage::from_overlapped(f, info.size, info.sector, true, TrimMode::Disk)
        }
    })
}

/// Trims a byte range of a raw disk (SCSI UNMAP on an iSCSI disk), in
/// pieces of at most 1 GiB.
pub(crate) fn trim_disk(h: &Ioctl<'_>, off: u64, len: u64) -> io::Result<()> {
    const MAX: u64 = 1 << 30;
    let end = off + len;
    let mut at = off;
    while at < end {
        let n = (end - at).min(MAX);
        h.call(IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES, &trim_request(at, n), &mut [])?;
        at += n;
    }
    Ok(())
}

/// DEVICE_MANAGE_DATA_SET_ATTRIBUTES (28 bytes) for a trim of one range,
/// then the DEVICE_DATA_SET_RANGE at the next 8-byte boundary.
fn trim_request(off: u64, len: u64) -> [u8; 48] {
    let mut b = [0u8; 48];
    b[0..4].copy_from_slice(&28u32.to_le_bytes());
    b[4..8].copy_from_slice(&DEVICE_DSM_ACTION_TRIM.to_le_bytes());
    b[8..12].copy_from_slice(&DEVICE_DSM_FLAG_TRIM_NOT_FS_ALLOCATED.to_le_bytes());
    b[20..24].copy_from_slice(&32u32.to_le_bytes());
    b[24..28].copy_from_slice(&16u32.to_le_bytes());
    b[32..40].copy_from_slice(&off.to_le_bytes());
    b[40..48].copy_from_slice(&len.to_le_bytes());
    b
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
    create_with_sddl(path, "D:P(A;;FA;;;SY)(A;;FA;;;BA)", flags)
}

/// Creates a new file that SYSTEM, Administrators and the file's owner can
/// change and every signed-in user can read: for the status file, which
/// holds no secrets, in a folder that only administrators can open (a user
/// opens the file by its path).
pub fn create_readable_file(path: &Path) -> io::Result<File> {
    create_with_sddl(path, "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)(A;;FR;;;AU)", 0)
}

/// Creates a new file, for reading and writing, with the permissions an
/// SDDL string gives (and none inherited from its folder).
fn create_with_sddl(path: &Path, sddl: &str, flags: u32) -> io::Result<File> {
    let sddl = wide(OsStr::new(sddl));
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
    // SetFileValidData needs the volume privilege enabled when the handle is
    // opened: NTFS checks it then, not when the call is made. Enabled after
    // the open, every cache was zero-filled, even elevated.
    let privileged = enable_privilege("SeManageVolumePrivilege").is_ok();
    let file = create_restricted(path, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED | FILE_FLAG_NO_BUFFERING)?;
    let h = file.as_raw_handle();
    let result = (|| {
        file.set_len(size)?;
        // SAFETY: h is open for writing. The unwritten parts may hold old
        // disk contents, which only SYSTEM and Administrators can read
        // (create_restricted), and which the cache never trusts: a new cache
        // has no map checkpoint, its log starts on a zeroed header, and log
        // records carry the cache's UUID and CRCs.
        if privileged && unsafe { SetFileValidData(h, size as i64) } != 0 {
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

/// Opens the cache file for unbuffered I/O that many requests can use at
/// once. It cannot be deleted or renamed while open.
pub fn open_cache_file(path: &Path, mode: IoMode) -> io::Result<FileStorage> {
    let open = |flags: u32| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(flags)
            .open(path)
    };
    let check = |f: &File| -> io::Result<u64> {
        let meta = f.metadata()?;
        let bad = meta.file_attributes()
            & (FILE_ATTRIBUTE_COMPRESSED | FILE_ATTRIBUTE_ENCRYPTED | FILE_ATTRIBUTE_SPARSE_FILE);
        if bad != 0 {
            return Err(io::Error::other(format!(
                "{} is compressed, encrypted or sparse (attributes {bad:#x}); create it again in a plain folder",
                path.display()
            )));
        }
        Ok(meta.len() / 4096 * 4096)
    };
    Ok(match mode {
        IoMode::Handles(n) => {
            let first = open(FILE_FLAG_NO_BUFFERING)?;
            let size = check(&first)?;
            let mut files = vec![first];
            for _ in 1..n.max(1) {
                files.push(open(FILE_FLAG_NO_BUFFERING)?);
            }
            FileStorage::from_files(files, size, 4096, true, TrimMode::Ignore)
        }
        IoMode::Overlapped => {
            let f = open(FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED)?;
            let size = check(&f)?;
            FileStorage::from_overlapped(OverlappedFile::new(f), size, 4096, true, TrimMode::Ignore)
        }
    })
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<TokenPrivileges>() == 16);
    assert!(size_of::<SecurityAttributes>() == 24);
    assert!(size_of::<Overlapped>() == 32);
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::align::AlignedBuf;
    use crate::storage::Storage;
    use std::sync::Arc;

    fn temp_file(tag: &str, size: usize) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nasdisk-win-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.bin");
        std::fs::write(&p, vec![0u8; size]).unwrap();
        p
    }

    #[test]
    fn trim_request_layout() {
        let b = trim_request(1 << 20, 4096);
        assert_eq!(le32(&b, 0), 28);
        assert_eq!(le32(&b, 4), DEVICE_DSM_ACTION_TRIM);
        assert_eq!(le32(&b, 8), DEVICE_DSM_FLAG_TRIM_NOT_FS_ALLOCATED);
        assert_eq!(le32(&b, 12), 0);
        assert_eq!(le32(&b, 20), 32);
        assert_eq!(le32(&b, 24), 16);
        assert_eq!(le64(&b, 32), 1 << 20);
        assert_eq!(le64(&b, 40), 4096);
    }

    #[test]
    fn both_io_modes_read_back_what_they_wrote() {
        for (tag, mode) in [("overlapped", IoMode::Overlapped), ("handles", IoMode::Handles(4))] {
            let p = temp_file(tag, 8 << 20);
            let s = Arc::new(open_cache_file(&p, mode).unwrap());
            assert_eq!(s.size(), 8 << 20);
            // An unaligned source buffer, then an aligned read back.
            let mut src = vec![0u8; (64 << 10) + 16];
            for (i, b) in src.iter_mut().enumerate() {
                *b = (i * 7 + 3) as u8;
            }
            s.write_at(4096, &src[16..]).unwrap();
            let mut a = AlignedBuf::zeroed(64 << 10);
            s.read_at(4096, &mut a).unwrap();
            assert_eq!(&a[..], &src[16..], "{mode}");
            // An unaligned destination.
            let mut u = vec![0u8; 8192 + 8];
            s.read_at(4096, &mut u[8..]).unwrap();
            assert_eq!(&u[8..], &src[16..16 + 8192], "{mode}");
            // Many threads at once, each on its own blocks.
            let threads: Vec<_> = (0..8u8)
                .map(|t| {
                    let s = s.clone();
                    std::thread::spawn(move || {
                        for k in 0..32u64 {
                            let off = (1 << 20) + (k * 8 + t as u64) * 4096;
                            let mut b = AlignedBuf::zeroed(4096);
                            b.fill(t ^ k as u8);
                            s.write_at(off, &b).unwrap();
                            let mut r = AlignedBuf::zeroed(4096);
                            s.read_at(off, &mut r).unwrap();
                            assert!(r.iter().all(|&x| x == t ^ k as u8));
                        }
                    })
                })
                .collect();
            for t in threads {
                t.join().unwrap();
            }
            s.flush().unwrap();
            assert!(s.read_at((8 << 20) - 4096, &mut AlignedBuf::zeroed(8192)).is_err());
            drop(s);
            std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
        }
    }
}

// ------------------------------------------------- the initiator's logins --

/// An error from the iSCSI initiator's API: the call and its status code.
#[derive(Debug)]
pub struct IscsiError {
    pub call: &'static str,
    pub code: u32,
}

impl std::fmt::Display for IscsiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.code {
            ISDSC_TARGET_ALREADY_EXISTS => "the target already exists",
            ISDSC_INVALID_SESSION_ID => "no such session",
            ISDSC_SESSION_BUSY => "the session is busy",
            ISDSC_TARGET_ALREADY_LOGGED_IN => "the target is already logged in",
            ISDSC_DEVICE_BUSY_ON_SESSION => "a device on the session is in use",
            0xEFFF_0002 | 0xEFFF_0022 => "the login failed",
            0xEFFF_0003 => "the connection failed",
            0xEFFF_0009 => "authentication failed (CHAP name or secret)",
            0xEFFF_000A => "the target refused this initiator",
            0xEFFF_0029 => "the target was not found",
            0xEFFF_003E => "the iSCSI initiator service is not running",
            0xEFFF_004A..=0xEFFF_004C => "the CHAP secret is not valid",
            0xEFFF_0060 => "no connection is available",
            c if c < 0x1_0000 => return write!(f, "{} failed: {}", self.call, io::Error::from_raw_os_error(c as i32)),
            _ => "iSCSI error",
        };
        write!(f, "{} failed: {what} (0x{:08X})", self.call, self.code)
    }
}

impl std::error::Error for IscsiError {}

fn iscsi_error(call: &'static str, code: u32) -> io::Error {
    io::Error::other(IscsiError { call, code })
}

/// The iSCSI status code behind an error from these functions.
pub fn iscsi_code(e: &io::Error) -> Option<u32> {
    e.get_ref().and_then(|i| i.downcast_ref::<IscsiError>()).map(|i| i.code)
}

/// Identifies one of the initiator's sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId(IscsiUniqueId);

impl PartialEq for IscsiUniqueId {
    fn eq(&self, o: &Self) -> bool {
        self.adapter_unique == o.adapter_unique && self.adapter_specific == o.adapter_specific
    }
}

impl Eq for IscsiUniqueId {}

impl std::fmt::Debug for IscsiUniqueId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:x}-{:x}", self.adapter_unique, self.adapter_specific)
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

/// One of the initiator's sessions.
#[derive(Clone, Debug)]
pub struct IscsiSession {
    pub id: SessionId,
    /// The target's name (its IQN).
    pub target: String,
    /// Connections it has now: 0 while it is reconnecting.
    pub connections: u32,
}

/// The initiator's sessions, including those that are reconnecting.
pub fn iscsi_sessions() -> io::Result<Vec<IscsiSession>> {
    let (buf, count) = session_list()?;
    let b = buf.bytes();
    let mut out = Vec::new();
    for i in 0..count as usize {
        let at = i * SESSION_INFO_SIZE;
        if at + SESSION_INFO_SIZE > b.len() {
            break;
        }
        let id = IscsiUniqueId { adapter_unique: le64(b, at), adapter_specific: le64(b, at + 8) };
        // TargetNodeName, else TargetName.
        let mut target = buf.string_at(le64(b, at + 24));
        if target.is_empty() {
            target = buf.string_at(le64(b, at + 32));
        }
        out.push(IscsiSession { id: SessionId(id), target, connections: le32(b, at + 48) });
    }
    Ok(out)
}

/// The targets Windows logs in to by itself at boot (its persistent
/// logins), by name.
pub fn persistent_login_targets() -> io::Result<Vec<String>> {
    let mut size = (4 * PERSISTENT_LOGIN_SIZE) as u32;
    loop {
        if size > 16 << 20 {
            return Err(io::Error::other("ReportIScsiPersistentLoginsW wants more than 16 MiB"));
        }
        let mut buf = ApiBuf::new(size as usize);
        let (mut want, mut count) = (size, 0u32);
        // SAFETY: the buffer holds `size` bytes, aligned for the structures.
        let r = unsafe { ReportIScsiPersistentLoginsW(&mut count, buf.ptr(), &mut want) };
        match r {
            0 => {
                let b = buf.bytes();
                return Ok((0..count as usize)
                    .map(|i| i * PERSISTENT_LOGIN_SIZE)
                    .filter(|at| at + PERSISTENT_LOGIN_SIZE <= b.len())
                    .map(|at| utf16_until_nul(&b[at..at + 448]))
                    .collect());
            }
            ERROR_INSUFFICIENT_BUFFER | ERROR_MORE_DATA => size = want.max(size.saturating_mul(2)),
            e => return Err(iscsi_error("ReportIScsiPersistentLoginsW", e)),
        }
    }
}

/// The physical disk numbers of a session's disks.
pub fn session_disks(id: &SessionId) -> io::Result<Vec<u32>> {
    Ok(session_devices(&id.0)?.into_iter().filter(|d| d.1 == FILE_DEVICE_DISK).map(|d| d.2).collect())
}

fn portal(address: &str, port: u16) -> io::Result<TargetPortal> {
    let mut p = TargetPortal { symbolic_name: [0; 256], address: [0; 256], socket: port };
    let a: Vec<u16> = address.encode_utf16().collect();
    if a.is_empty() || a.len() >= p.address.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad portal address {address:?}")));
    }
    p.address[..a.len()].copy_from_slice(&a);
    Ok(p)
}

/// The Windows initiator's iSCSI name (the iSCSI Initiator's Configuration
/// tab shows it), which a NAS target may be set to admit.
pub fn initiator_node_name() -> io::Result<String> {
    // MAX_ISCSI_NAME_LEN (223) characters and a NUL.
    let mut name = [0u16; 224];
    // SAFETY: the buffer holds MAX_ISCSI_NAME_LEN + 1 characters, as the
    // call needs.
    match unsafe { GetIScsiInitiatorNodeNameW(name.as_mut_ptr()) } {
        0 => Ok(String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())])),
        e => Err(iscsi_error("GetIScsiInitiatorNodeNameW", e)),
    }
}

/// Tells the initiator about a target at one portal (not persistently),
/// so that it can be logged in to without discovery.
pub fn add_static_target(target: &str, address: &str, port: u16) -> io::Result<()> {
    let group = PortalGroup { count: 1, portal: portal(address, port)? };
    let name = wide(OsStr::new(target));
    // SAFETY: valid NUL-terminated name and a portal group of one.
    let r = unsafe { AddIScsiStaticTargetW(name.as_ptr(), null(), 0, 0, null(), null(), &group) };
    match r {
        0 | ISDSC_TARGET_ALREADY_EXISTS => Ok(()),
        e => Err(iscsi_error("AddIScsiStaticTargetW", e)),
    }
}

/// Logs the initiator in to a target at one portal, not persistently,
/// with one-way CHAP if given (our CHAP name, the target's secret).
pub fn login_target(target: &str, address: &str, port: u16, chap: Option<(&str, &[u8])>) -> io::Result<SessionId> {
    let portal = portal(address, port)?;
    let name = wide(OsStr::new(target));
    let mut opts = LoginOptions {
        version: 0,
        information_specified: 0,
        login_flags: 0,
        auth_type: 0,
        header_digest: 0,
        data_digest: 0,
        maximum_connections: 0,
        default_time2wait: 0,
        default_time2retain: 0,
        username_length: 0,
        password_length: 0,
        username: null(),
        password: null(),
    };
    if let Some((user, secret)) = chap {
        opts.information_specified =
            ISCSI_LOGIN_OPTIONS_USERNAME | ISCSI_LOGIN_OPTIONS_PASSWORD | ISCSI_LOGIN_OPTIONS_AUTH_TYPE;
        opts.auth_type = ISCSI_CHAP_AUTH_TYPE;
        opts.username_length = user.len() as u32;
        opts.username = user.as_ptr();
        opts.password_length = secret.len() as u32;
        opts.password = secret.as_ptr();
    }
    let mut session = IscsiUniqueId { adapter_unique: 0, adapter_specific: 0 };
    let mut connection = session;
    // SAFETY: every pointer is valid for the call; the CHAP name and
    // secret outlive it.
    let r = unsafe {
        LoginIScsiTargetW(
            name.as_ptr(),
            0,
            null(),
            ISCSI_ANY_INITIATOR_PORT,
            &portal,
            0,
            null(),
            &opts,
            0,
            null(),
            0,
            &mut session,
            &mut connection,
        )
    };
    match r {
        0 => Ok(SessionId(session)),
        e => Err(iscsi_error("LoginIScsiTargetW", e)),
    }
}

/// Logs a session out. Windows first asks every program that holds one of
/// its disks or volumes; if one refuses, this fails with
/// [`ISDSC_DEVICE_BUSY_ON_SESSION`] and nothing changes.
pub fn logout_session(id: &SessionId) -> io::Result<()> {
    // SAFETY: a valid session id.
    match unsafe { LogoutIScsiTarget(&id.0) } {
        0 => Ok(()),
        e => Err(iscsi_error("LogoutIScsiTarget", e)),
    }
}

// --------------------------------------------------------------- volumes --

/// The volumes (`\\?\Volume{...}`, without the trailing backslash) with
/// an extent on physical disk `number`.
pub fn volumes_on_disk(number: u32) -> io::Result<Vec<String>> {
    let mut name = [0u16; 64];
    // SAFETY: the buffer's length is passed.
    let find = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if find as isize == -1 {
        return Err(io::Error::last_os_error());
    }
    let mut out = Vec::new();
    loop {
        let full = String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())]);
        let device = full.trim_end_matches('\\').to_string();
        if volume_disks(&device).is_ok_and(|disks| disks.contains(&number)) {
            out.push(device);
        }
        // SAFETY: as above, with the handle FindFirstVolumeW returned.
        if unsafe { FindNextVolumeW(find, name.as_mut_ptr(), name.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: closes the search handle.
    unsafe { FindVolumeClose(find) };
    Ok(out)
}

/// The physical disks a volume has extents on.
fn volume_disks(device: &str) -> io::Result<Vec<u32>> {
    let f = OpenOptions::new().access_mode(0).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(device)?;
    // VOLUME_DISK_EXTENTS: NumberOfDiskExtents, then from 8 the extents of
    // 24 bytes (DiskNumber, StartingOffset at 8, ExtentLength at 16).
    let mut out = vec![0u8; 8 + 24 * 32];
    let n = ioctl(&f, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut out)?;
    let count = if n >= 4 { le32(&out, 0) as usize } else { 0 };
    Ok((0..count).map(|i| 8 + i * 24).filter(|at| at + 24 <= n).map(|at| le32(&out, at)).collect())
}

/// Flushes a volume's file system and dismounts it, whether or not files
/// are open on it (their handles stop working). Returns whether the volume
/// could also be locked first, which it can only when nothing has a file
/// open there. Needs administrator rights.
pub fn flush_and_dismount(device: &str) -> io::Result<bool> {
    let f = OpenOptions::new().read(true).write(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(device)?;
    f.sync_all()?;
    let locked = ioctl(&f, FSCTL_LOCK_VOLUME, &[], &mut []).is_ok();
    ioctl(&f, FSCTL_DISMOUNT_VOLUME, &[], &mut [])?;
    Ok(locked)
}

// ------------------------------------------------- drives and their space --

const DRIVE_FIXED: u32 = 3;
const STORAGE_DEVICE_SEEK_PENALTY_PROPERTY: u32 = 7;

#[link(name = "kernel32")]
extern "system" {
    fn GetLogicalDriveStringsW(len: u32, buf: *mut u16) -> u32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GetVolumeInformationW(
        root: *const u16,
        label: *mut u16,
        label_len: u32,
        serial: *mut u32,
        max_component: *mut u32,
        flags: *mut u32,
        fs_name: *mut u16,
        fs_name_len: u32,
    ) -> i32;
    fn GetDiskFreeSpaceExW(dir: *const u16, free_to_caller: *mut u64, total: *mut u64, total_free: *mut u64) -> i32;
    fn GetVolumePathNamesForVolumeNameW(volume: *const u16, names: *mut u16, len: u32, returned: *mut u32) -> i32;
    fn GetVolumeNameForVolumeMountPointW(mount_point: *const u16, volume: *mut u16, len: u32) -> i32;
}

/// The strings of a list of NUL-terminated ones that ends in an empty one.
fn multi_sz(b: &[u16]) -> Vec<String> {
    b.split(|&c| c == 0).take_while(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

fn until_nul(b: &[u16]) -> String {
    String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())])
}

/// The roots (`C:\`) of the drive letters on fixed disks: internal disks,
/// and also disks on USB or iSCSI. Needs no special rights.
pub fn fixed_drive_roots() -> Vec<String> {
    let mut buf = vec![0u16; 512];
    // SAFETY: the buffer's length is passed.
    let n = unsafe { GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr()) } as usize;
    if n == 0 || n > buf.len() {
        return Vec::new();
    }
    multi_sz(&buf[..n])
        .into_iter()
        // SAFETY: a NUL-terminated root path.
        .filter(|root| unsafe { GetDriveTypeW(wide(OsStr::new(root)).as_ptr()) } == DRIVE_FIXED)
        .collect()
}

/// Where a volume (`\\?\Volume{...}`, without the trailing backslash) is
/// mounted: its drive letter (`G:\`) and the folders it is mounted on.
pub fn volume_mount_points(device: &str) -> io::Result<Vec<String>> {
    let name = wide(OsStr::new(&format!("{device}\\")));
    let mut buf = vec![0u16; 1024];
    let mut need = 0u32;
    for _ in 0..3 {
        // SAFETY: the buffer's length is passed.
        if unsafe { GetVolumePathNamesForVolumeNameW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, &mut need) }
            != 0
        {
            return Ok(multi_sz(&buf));
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
            return Err(e);
        }
        buf = vec![0u16; need as usize + 64];
    }
    Err(io::Error::other("the volume's mount points kept changing"))
}

/// A mounted file system: its label, type, size and free space.
#[derive(Clone, Debug)]
pub struct VolumeSpace {
    pub label: String,
    pub file_system: String,
    pub size: u64,
    pub free: u64,
}

/// Asks the file system mounted at `root` (`C:\`, or a folder it is
/// mounted on, ending in a backslash) for its label, type and space.
pub fn volume_space(root: &str) -> io::Result<VolumeSpace> {
    let w = wide(OsStr::new(root));
    let (mut label, mut fs) = ([0u16; 261], [0u16; 261]);
    // SAFETY: the buffers' lengths are passed; the other outputs may be null.
    let ok = unsafe {
        GetVolumeInformationW(
            w.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            null_mut(),
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let (mut caller, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: valid out pointers.
    if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut caller, &mut total, &mut free) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(VolumeSpace { label: until_nul(&label), file_system: until_nul(&fs), size: total, free })
}

/// What a drive letter's volume is stored on.
#[derive(Clone, Debug)]
pub struct DriveStorage {
    /// The physical disks the volume has extents on.
    pub disks: Vec<u32>,
    /// The disk's STORAGE_BUS_TYPE (NVMe 17, SATA 11, SAS 10, USB 7,
    /// iSCSI 9, virtual 14 or 15, ...).
    pub bus_type: u32,
    pub vendor: String,
    pub product: String,
    /// Whether reads pay for seeking: a hard disk. `None` if the disk does
    /// not say.
    pub seek_penalty: Option<bool>,
}

/// What the volume at `root` (`C:\`) is stored on, answered from what
/// Windows read when its disk arrived: the disk is sent nothing, so this
/// does not wait on a disk whose target is away. Needs no special rights.
pub fn drive_storage(root: &str) -> io::Result<DriveStorage> {
    let letter = root.trim_end_matches('\\');
    let f = OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(format!("\\\\.\\{letter}"))?;
    let d = descriptor(&f)?;
    let mut q = [0u8; 12];
    q[0..4].copy_from_slice(&STORAGE_DEVICE_SEEK_PENALTY_PROPERTY.to_le_bytes());
    q[4..8].copy_from_slice(&PROPERTY_STANDARD_QUERY.to_le_bytes());
    // DEVICE_SEEK_PENALTY_DESCRIPTOR: Version, Size, IncursSeekPenalty.
    let mut out = [0u8; 12];
    let seek_penalty = match ioctl(&f, IOCTL_STORAGE_QUERY_PROPERTY, &q, &mut out) {
        Ok(n) if n >= 9 => Some(out[8] != 0),
        _ => None,
    };
    let mut volume = [0u16; 64];
    let w = wide(OsStr::new(&format!("{letter}\\")));
    // SAFETY: the buffer's length is passed.
    let disks =
        if unsafe { GetVolumeNameForVolumeMountPointW(w.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) } != 0 {
            volume_disks(until_nul(&volume).trim_end_matches('\\')).unwrap_or_default()
        } else {
            Vec::new()
        };
    Ok(DriveStorage { disks, bus_type: d.bus_type, vendor: d.vendor, product: d.product, seek_penalty })
}

// The iscsidsc.h structures' sizes on 64-bit Windows.
const _: () = {
    assert!(size_of::<LoginOptions>() == 64);
    assert!(size_of::<TargetPortal>() == 1026);
    assert!(std::mem::offset_of!(PortalGroup, portal) == 4);
    assert!(size_of::<IscsiUniqueId>() == 16);
};

#[cfg(test)]
mod iscsi_tests {
    use super::*;

    #[test]
    fn iscsi_errors_name_the_call_and_code() {
        let e = iscsi_error("LogoutIScsiTarget", ISDSC_DEVICE_BUSY_ON_SESSION);
        assert_eq!(iscsi_code(&e), Some(ISDSC_DEVICE_BUSY_ON_SESSION));
        assert!(e.to_string().contains("a device on the session is in use (0xEFFF0040)"), "{e}");
        assert_eq!(iscsi_code(&io::Error::other("x")), None);
    }
}
