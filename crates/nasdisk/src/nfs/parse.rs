//! What macOS's disk tools answer, read: which disk an image is attached
//! as, and what refused an eject.
//! Plain text work, so it is tested everywhere.

use super::plist::Value;
use std::path::PathBuf;

/// "disk5" of "/dev/disk5".
pub(crate) fn disk_id(dev: &str) -> &str {
    dev.trim_start_matches("/dev/")
}

/// The whole disk (/dev/diskN) of the image at one of `paths`, in `hdiutil
/// info -plist`'s answer.
pub(crate) fn disk_of_image(v: &Value, paths: &[PathBuf]) -> Option<String> {
    for i in v.get("images").map(Value::array).unwrap_or_default() {
        let path = i.get("image-path").and_then(Value::str).map(PathBuf::from);
        if !path.is_some_and(|p| paths.contains(&p)) {
            continue;
        }
        let mut devs = Vec::new();
        i.find_all("dev-entry", &mut devs);
        if let Some(d) = devs.iter().filter_map(|d| d.str()).find(|d| {
            d.strip_prefix("/dev/disk").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        }) {
            return Some(d.to_string());
        }
    }
    None
}

/// What stands in the way of an eject, from diskutil's refusal.
pub(crate) fn busy_reason(disk: &str, text: &str) -> String {
    // "Unmount was dissented by PID 5153 (/bin/bash)"
    if let Some(i) = text.find("dissented by PID ") {
        let rest = &text[i + "dissented by PID ".len()..];
        let line = rest.lines().next().unwrap_or("").trim();
        return format!("{disk} is in use by process {line}; quit it, or close its files on the drive, first");
    }
    format!("cannot unmount {disk}: {}", text.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nfs::plist::parse;

    #[test]
    fn disk_ids() {
        assert_eq!(disk_id("/dev/disk5"), "disk5");
        assert_eq!(disk_id("disk5s1"), "disk5s1");
    }

    #[test]
    fn the_image_s_whole_disk_is_found() {
        let v = parse(
            "<plist><dict><key>images</key><array>\
             <dict><key>image-path</key><string>/other.img</string><key>system-entities</key><array>\
             <dict><key>dev-entry</key><string>/dev/disk4</string></dict></array></dict>\
             <dict><key>image-path</key><string>/private/var/run/nasdisk/g/disk.img</string>\
             <key>system-entities</key><array>\
             <dict><key>dev-entry</key><string>/dev/disk5s1</string></dict>\
             <dict><key>dev-entry</key><string>/dev/disk5</string></dict></array></dict>\
             </array></dict></plist>",
        )
        .unwrap();
        let want = [PathBuf::from("/var/run/nasdisk/g/disk.img"), PathBuf::from("/private/var/run/nasdisk/g/disk.img")];
        assert_eq!(disk_of_image(&v, &want).as_deref(), Some("/dev/disk5"));
        assert_eq!(disk_of_image(&v, &[PathBuf::from("/nope.img")]), None);
    }

    #[test]
    fn a_refusal_names_the_program() {
        let text = "Unmount of disk5 failed: at least one volume could not be unmounted\n\
                    Unmount was dissented by PID 5153 (/bin/bash)\n\
                    Dissenter parent PPID 1470 (/bin/bash)\n";
        assert_eq!(
            busy_reason("/dev/disk5", text),
            "/dev/disk5 is in use by process 5153 (/bin/bash); quit it, or close its files on the drive, first"
        );
        assert!(busy_reason("/dev/disk5", "Unmount failed\n").starts_with("cannot unmount /dev/disk5: Unmount failed"));
    }
}
