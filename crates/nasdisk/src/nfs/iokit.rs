//! Which disk a volume is on, from the I/O Registry: a slice's providers
//! lead up to its whole disk, and an APFS volume's lead through its
//! container to the physical store and that store's whole disk. A few
//! registry calls, where `diskutil apfs list` takes seconds on a busy
//! machine.

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;

type MachPort = u32;
type IoObject = MachPort;
type CFTypeRef = *const c_void;

/// kIOMainPortDefault.
const MAIN_PORT: MachPort = 0;
/// kCFStringEncodingUTF8.
const UTF8: u32 = 0x0800_0100;
/// A volume sits a few levels below its whole disk; the bound only guards
/// against a registry that loops.
const MAX_DEPTH: usize = 64;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOBSDNameMatching(main_port: MachPort, options: u32, bsd_name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(main_port: MachPort, matching: *mut c_void) -> IoObject;
    fn IORegistryEntryGetParentEntry(entry: IoObject, plane: *const c_char, parent: *mut IoObject) -> i32;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: CFTypeRef,
        allocator: CFTypeRef,
        options: u32,
    ) -> CFTypeRef;
    fn IOObjectConformsTo(object: IoObject, class_name: *const c_char) -> i32;
    fn IOObjectRelease(object: IoObject) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(allocator: CFTypeRef, s: *const c_char, encoding: u32) -> CFTypeRef;
    fn CFStringGetCString(s: CFTypeRef, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFRelease(cf: CFTypeRef);
}

/// Whether the disk, slice or volume `bsd` (disk8s1) is on the whole disk
/// `whole` (disk7), or is it; `None` when the registry has no `bsd`.
pub(crate) fn on_disk(bsd: &str, whole: &str) -> Option<bool> {
    let name = CString::new(bsd).ok()?;
    // SAFETY: the matching dictionary is consumed by the lookup; every
    // registry object taken is released once; the key is released at the end.
    unsafe {
        let matching = IOBSDNameMatching(MAIN_PORT, 0, name.as_ptr());
        if matching.is_null() {
            return None;
        }
        let mut entry = IOServiceGetMatchingService(MAIN_PORT, matching);
        if entry == 0 {
            return None;
        }
        let key = CFStringCreateWithCString(ptr::null(), c"BSD Name".as_ptr(), UTF8);
        let mut found = false;
        for _ in 0..MAX_DEPTH {
            if IOObjectConformsTo(entry, c"IOMedia".as_ptr()) != 0 && bsd_name(entry, key).as_deref() == Some(whole) {
                found = true;
                break;
            }
            let mut parent: IoObject = 0;
            let r = IORegistryEntryGetParentEntry(entry, c"IOService".as_ptr(), &mut parent);
            IOObjectRelease(entry);
            entry = if r == 0 { parent } else { 0 };
            if entry == 0 {
                break;
            }
        }
        if entry != 0 {
            IOObjectRelease(entry);
        }
        if !key.is_null() {
            CFRelease(key);
        }
        Some(found)
    }
}

/// The entry's "BSD Name" property.
///
/// # Safety
/// `entry` is a live registry object; `key` a CFString or null.
unsafe fn bsd_name(entry: IoObject, key: CFTypeRef) -> Option<String> {
    if key.is_null() {
        return None;
    }
    let v = IORegistryEntryCreateCFProperty(entry, key, ptr::null(), 0);
    if v.is_null() {
        return None;
    }
    let mut buf = [0 as c_char; 64];
    let ok =
        CFGetTypeID(v) == CFStringGetTypeID() && CFStringGetCString(v, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0;
    CFRelease(v);
    ok.then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole disk of a disk, slice or volume name: disk8 of disk8s1.
    fn whole_disk(bsd: &str) -> &str {
        match bsd.strip_prefix("disk") {
            Some(r) => &bsd[..4 + r.bytes().take_while(u8::is_ascii_digit).count()],
            None => bsd,
        }
    }

    #[test]
    fn whole_disks() {
        assert_eq!(whole_disk("disk8s1"), "disk8");
        assert_eq!(whole_disk("disk3s1s1"), "disk3");
        assert_eq!(whole_disk("disk12"), "disk12");
    }

    #[test]
    fn the_system_volumes_are_on_their_disks() {
        let out = std::process::Command::new("/sbin/mount").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let mut seen = 0;
        for bsd in text.lines().filter_map(|l| l.strip_prefix("/dev/")).filter_map(|l| l.split_whitespace().next()) {
            let whole = whole_disk(bsd);
            match on_disk(bsd, whole) {
                Some(true) => seen += 1,
                Some(false) => panic!("{bsd} is not on {whole}"),
                None => {}
            }
            assert_eq!(on_disk(bsd, "disk999"), on_disk(bsd, whole).map(|_| false), "{bsd}");
        }
        assert!(seen > 0, "no volume of {text:?} found in the I/O Registry");
        assert_eq!(on_disk("disk999s9", "disk999"), None);
    }
}
