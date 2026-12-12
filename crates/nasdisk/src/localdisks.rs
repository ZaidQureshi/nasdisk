//! `nasdisk local-disks`: the file systems on this computer's own disks
//! where a cache could go, with their free space and whether each is on an
//! SSD, for people and (with `--json`) for the nasdisk app. Needs no
//! administrator rights, and sends no disk anything (Windows answers from
//! what it read when the disk arrived), so a NAS that is away holds
//! nothing up. Network disks, nasdisk's own drives and read-only file
//! systems are left out.

use crate::admin::fmt_size;
use crate::json::{obj, Json};

/// A file system where a cache file could go.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalDisk {
    /// Where it is mounted: `C:\`, `/`, `/Volumes/Fast`.
    pub root: String,
    pub label: String,
    pub file_system: String,
    pub size: u64,
    pub free: u64,
    /// The device: `PhysicalDrive0`, `/dev/nvme0n1p2`, `/dev/disk3s5`.
    pub device: String,
    /// The disk's model, if known.
    pub model: String,
    /// How the disk is connected (NVMe, SATA, USB, ...), if known.
    pub bus: String,
    /// `Some(true)` on an SSD, `Some(false)` on a hard disk.
    pub ssd: Option<bool>,
}

impl LocalDisk {
    /// Why a cache should not go here, if it should not.
    pub fn unsuitable(&self) -> Option<String> {
        if self.ssd == Some(false) {
            return Some("a hard disk: too slow for a cache".into());
        }
        let fs = self.file_system.to_ascii_lowercase();
        if matches!(fs.as_str(), "fat" | "fat32" | "vfat" | "msdos") {
            return Some(format!("{} holds files of at most 4 GiB", self.file_system));
        }
        None
    }

    fn kind(&self) -> &'static str {
        match self.ssd {
            Some(true) => "ssd",
            Some(false) => "hdd",
            None => "unknown",
        }
    }

    fn json(&self) -> Json {
        obj()
            .add("root", self.root.as_str())
            .add("label", self.label.as_str())
            .add("file_system", self.file_system.as_str())
            .add("size_bytes", self.size)
            .add("free_bytes", self.free)
            .add("device", self.device.as_str())
            .add("model", self.model.as_str())
            .add("bus", self.bus.as_str())
            .add("kind", self.kind())
            .add("unsuitable", self.unsuitable())
    }

    fn describe(&self) -> String {
        let mut s = self.root.clone();
        if !self.label.is_empty() {
            s += &format!(" \"{}\"", self.label);
        }
        s += &format!(", {}, {} free of {}", self.file_system, fmt_size(self.free), fmt_size(self.size));
        let kind = match self.ssd {
            Some(true) => "SSD",
            Some(false) => "hard disk",
            None => "disk",
        };
        let on: Vec<&str> =
            [self.bus.as_str(), kind, self.model.as_str()].into_iter().filter(|x| !x.is_empty()).collect();
        s += &format!(", on {}", on.join(" "));
        if !self.device.is_empty() {
            s += &format!(" ({})", self.device);
        }
        if let Some(why) = self.unsuitable() {
            s += &format!(": {why}");
        }
        s
    }
}

/// `nasdisk local-disks [--json]`.
pub fn local_disks(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    let list = list();
    if as_json {
        print!("{}", obj().add("disks", list.iter().map(LocalDisk::json).collect::<Vec<_>>()).pretty());
        return Ok(());
    }
    if list.is_empty() {
        println!("No file systems on this computer's own disks were found.");
    }
    for d in &list {
        println!("{}", d.describe());
    }
    Ok(())
}

/// The name of a Windows STORAGE_BUS_TYPE.
#[cfg_attr(not(windows), allow(dead_code))]
fn bus_name(bus: u32) -> &'static str {
    match bus {
        1 => "SCSI",
        3 => "ATA",
        7 => "USB",
        8 => "RAID",
        9 => "iSCSI",
        10 => "SAS",
        11 => "SATA",
        12 => "SD",
        13 => "MMC",
        14 | 15 => "virtual",
        16 => "Storage Spaces",
        17 => "NVMe",
        _ => "",
    }
}

/// The fixed drives' file systems, but those on iSCSI disks: the NAS
/// volume and nasdisk's own drives.
#[cfg(windows)]
pub fn list() -> Vec<LocalDisk> {
    use nasdisk_engine::win;
    let mut out = Vec::new();
    for root in win::fixed_drive_roots() {
        let Ok(st) = win::drive_storage(&root) else { continue };
        if st.bus_type == win::BUS_TYPE_ISCSI || st.vendor.eq_ignore_ascii_case(win::LOOPBACK_VENDOR) {
            continue;
        }
        let Ok(space) = win::volume_space(&root) else { continue };
        out.push(LocalDisk {
            root,
            label: space.label,
            file_system: space.file_system,
            size: space.size,
            free: space.free,
            device: st.disks.iter().map(|n| format!("PhysicalDrive{n}")).collect::<Vec<_>>().join(", "),
            model: format!("{} {}", st.vendor, st.product).trim().to_string(),
            bus: bus_name(st.bus_type).to_string(),
            ssd: st.seek_penalty.map(|p| !p),
        });
    }
    out
}

/// One line of /proc/self/mountinfo.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
struct MountInfo {
    /// The device's `major:minor`.
    dev: String,
    /// The folder of the file system that is mounted (`/` unless a bind
    /// mount of a folder).
    root: String,
    at: String,
    read_only: bool,
    fs_type: String,
    source: String,
}

/// Reads /proc/self/mountinfo: `36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 -
/// ext3 /dev/root rw,errors=continue`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_mountinfo(text: &str) -> Vec<MountInfo> {
    text.lines()
        .filter_map(|l| {
            let (left, right) = l.split_once(" - ")?;
            let f: Vec<&str> = left.split(' ').collect();
            let r: Vec<&str> = right.split(' ').collect();
            Some(MountInfo {
                dev: f.get(2)?.to_string(),
                root: unescape(f.get(3)?),
                at: unescape(f.get(4)?),
                read_only: f.get(5)?.split(',').any(|o| o == "ro"),
                fs_type: r.first()?.to_string(),
                source: unescape(r.get(1)?),
            })
        })
        .collect()
}

/// mountinfo escapes space, tab, newline and backslash as `\ooo`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The file systems Linux keeps on a disk of its own that a cache can go
/// on.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const LINUX_DISK_FS: [&str; 9] = ["ext4", "ext3", "ext2", "xfs", "btrfs", "f2fs", "bcachefs", "jfs", "nilfs2"];

/// The local disks' writable file systems from mountinfo: each device once
/// (at its shortest mount point), without loop devices (7) and nasdisk's
/// own drives (NBD, 43).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_candidates(all: Vec<MountInfo>) -> Vec<MountInfo> {
    let mut out: Vec<MountInfo> = Vec::new();
    for m in all {
        let major = m.dev.split(':').next().unwrap_or("");
        if m.read_only
            || m.root != "/"
            || !m.source.starts_with("/dev/")
            || !LINUX_DISK_FS.contains(&m.fs_type.as_str())
            || major == "7"
            || major == "43"
            || m.at.starts_with("/boot")
            || m.at.starts_with("/snap/")
        {
            continue;
        }
        match out.iter_mut().find(|o| o.dev == m.dev) {
            Some(o) if m.at.len() < o.at.len() => *o = m,
            Some(_) => {}
            None => out.push(m),
        }
    }
    out
}

#[cfg(target_os = "linux")]
pub fn list() -> Vec<LocalDisk> {
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else { return Vec::new() };
    linux_candidates(parse_mountinfo(&text))
        .into_iter()
        .filter_map(|m| {
            let (size, free) = statvfs(&m.at)?;
            let sys = std::fs::canonicalize(format!("/sys/dev/block/{}", m.dev)).ok();
            // A partition's queue and model are its disk's, one folder up.
            let read = |name: &str| -> Option<String> {
                let dir = sys.as_ref()?;
                [Some(dir.as_path()), dir.parent()]
                    .into_iter()
                    .flatten()
                    .find_map(|d| std::fs::read_to_string(d.join(name)).ok())
                    .map(|t| t.trim().to_string())
            };
            let path = sys.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            let bus = if path.contains("/nvme") {
                "NVMe"
            } else if path.contains("/usb") {
                "USB"
            } else if path.contains("/ata") {
                "SATA"
            } else if path.contains("/virtio") {
                "virtual"
            } else {
                ""
            };
            Some(LocalDisk {
                label: String::new(),
                file_system: m.fs_type.clone(),
                size,
                free,
                device: m.source.clone(),
                model: read("device/model").or_else(|| read("dm/name")).unwrap_or_default(),
                bus: bus.to_string(),
                ssd: read("queue/rotational").map(|r| r == "0"),
                root: m.at,
            })
        })
        .collect()
}

/// The size of the file system mounted at `path` and the space free for
/// anyone, in bytes.
#[cfg(target_os = "linux")]
fn statvfs(path: &str) -> Option<(u64, u64)> {
    use std::ffi::{c_char, CString};
    extern "C" {
        fn statvfs(path: *const c_char, buf: *mut u64) -> i32;
    }
    if cfg!(not(target_pointer_width = "64")) {
        return None;
    }
    let c = CString::new(path).ok()?;
    // struct statvfs on 64-bit Linux (glibc and musl): f_bsize, f_frsize,
    // f_blocks, f_bfree, f_bavail, ..., all 64 bits; 112 bytes in all.
    let mut b = [0u64; 32];
    // SAFETY: a NUL-terminated path, and a buffer larger than the struct.
    if unsafe { statvfs(c.as_ptr(), b.as_mut_ptr()) } != 0 {
        return None;
    }
    Some((b[2].saturating_mul(b[1]), b[4].saturating_mul(b[1])))
}

/// The data volume (`/`, where a cache under /Library goes) and the
/// volumes under /Volumes, of the disks of this Mac.
#[cfg(target_os = "macos")]
pub fn list() -> Vec<LocalDisk> {
    crate::nfs::mounts()
        .into_iter()
        .filter(|m| m.local && !m.read_only && matches!(m.fs_type.as_str(), "apfs" | "hfs" | "exfat" | "msdos"))
        .filter_map(|m| {
            let root = if m.on == "/System/Volumes/Data" {
                "/".to_string()
            } else if m.on.starts_with("/Volumes/") {
                m.on.clone()
            } else {
                return None;
            };
            Some(LocalDisk {
                label: root.strip_prefix("/Volumes/").unwrap_or("").to_string(),
                root,
                file_system: m.fs_type,
                size: m.size,
                free: m.free,
                device: m.from,
                ..LocalDisk::default()
            })
        })
        .collect()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn list() -> Vec<LocalDisk> {
    Vec::new()
}

/// The size, free space and type of the file system mounted at `path`
/// (Linux and macOS).
#[cfg(target_os = "linux")]
pub fn fs_space(path: &str) -> Option<(u64, u64, String)> {
    let (size, free) = statvfs(path)?;
    let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let fs = parse_mountinfo(&text).into_iter().rev().find(|m| m.at == path).map(|m| m.fs_type).unwrap_or_default();
    Some((size, free, fs))
}

#[cfg(target_os = "macos")]
pub fn fs_space(path: &str) -> Option<(u64, u64, String)> {
    crate::nfs::mounts().into_iter().rev().find(|m| m.on == path).map(|m| (m.size, m.free, m.fs_type))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn fs_space(_path: &str) -> Option<(u64, u64, String)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_lines() {
        let text = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
23 22 259:1 / /boot/efi rw,relatime shared:2 - vfat /dev/nvme0n1p1 rw
24 22 8:17 / /mnt/old\\040disk rw,noatime shared:3 - xfs /dev/sdb1 rw
25 22 8:17 /sub /srv/bind rw shared:3 - xfs /dev/sdb1 rw
26 22 8:33 / /media/ro ro,relatime - ext4 /dev/sdc1 ro
27 22 43:0 / /mnt/nas rw - ext4 /dev/nbd0 rw
28 22 7:0 / /snap/core/1 ro - squashfs /dev/loop0 ro
29 22 0:25 / /tmp rw - tmpfs tmpfs rw
30 22 259:2 / /var/lib/docker rw - ext4 /dev/nvme0n1p2 rw
";
        let all = parse_mountinfo(text);
        assert_eq!(all.len(), 9);
        assert_eq!(all[2].at, "/mnt/old disk");
        assert!(all[4].read_only);
        let c = linux_candidates(all);
        let at: Vec<&str> = c.iter().map(|m| m.at.as_str()).collect();
        assert_eq!(at, ["/", "/mnt/old disk"]);
    }

    #[test]
    fn suitability() {
        let mut d = LocalDisk { file_system: "NTFS".into(), ssd: Some(true), ..LocalDisk::default() };
        assert_eq!(d.unsuitable(), None);
        d.ssd = None;
        assert_eq!(d.unsuitable(), None);
        d.ssd = Some(false);
        assert!(d.unsuitable().unwrap().contains("too slow"));
        d.ssd = Some(true);
        d.file_system = "FAT32".into();
        assert!(d.unsuitable().unwrap().contains("4 GiB"));
    }

    #[test]
    fn describes_a_disk() {
        let d = LocalDisk {
            root: r"C:\".into(),
            label: "Windows".into(),
            file_system: "NTFS".into(),
            size: 2 << 40,
            free: 612 << 30,
            device: "PhysicalDrive0".into(),
            model: "Samsung SSD 990 PRO 2TB".into(),
            bus: "NVMe".into(),
            ssd: Some(true),
        };
        assert_eq!(
            d.describe(),
            r#"C:\ "Windows", NTFS, 612.0 GiB free of 2.0 TiB, on NVMe SSD Samsung SSD 990 PRO 2TB (PhysicalDrive0)"#
        );
        assert!(d.json().pretty().contains("\"kind\": \"ssd\""));
    }

    #[test]
    fn lists_without_failing() {
        // On every CI runner there is at least the system's own disk, but a
        // container's may be an overlay: only Windows is sure to list one.
        let list = list();
        if cfg!(windows) {
            assert!(list.iter().any(|d| d.size > 0), "{list:?}");
        }
    }
}
