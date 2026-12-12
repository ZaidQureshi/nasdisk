//! What a drive's card says, worked out from what nasdisk reports: plain
//! functions, so tests can check the wording without drawing anything.

use crate::model::{DriveInfo, Status};

/// Sizes as people read them: `8 TiB`, `1.1 TiB`, `612 GiB`, `310 MiB`.
pub fn size(b: u64) -> String {
    const UNITS: [&str; 6] = ["bytes", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if b < 1024 {
        return format!("{b} bytes");
    }
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    let text = if v < 10.0 { format!("{v:.1}") } else { format!("{v:.0}") };
    format!("{} {}", text.strip_suffix(".0").unwrap_or(&text), UNITS[u])
}

/// A whole percentage of `part` in `whole`, never shown as 100 before it
/// is.
pub fn percent(part: u64, whole: u64) -> u64 {
    if whole == 0 {
        return 0;
    }
    let p = (part as f64 * 100.0 / whole as f64).round() as u64;
    if p == 100 && part < whole {
        99
    } else {
        p.min(100)
    }
}

/// How a drive is doing, for the colour of its pill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// Mounted and well.
    Good,
    /// Not mounted, as asked.
    Off,
    /// Starting, stopping, detaching.
    Busy,
    /// Mounted, but waiting for the NAS.
    Waiting,
    /// Something is wrong.
    Problem,
}

/// A bar: how full, and what it says.
#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    /// None when it is not known (no bar is drawn, only the text).
    pub fraction: Option<f32>,
    pub text: String,
}

/// Everything a drive's card shows.
#[derive(Clone, Debug, PartialEq)]
pub struct DriveView {
    pub title: String,
    pub pill: String,
    pub health: Health,
    pub nas: Option<String>,
    pub space: Option<Bar>,
    pub cache: Option<Bar>,
    pub reads: Option<String>,
    pub writes: Option<String>,
    pub notes: Vec<String>,
    pub can_mount: bool,
    pub can_unmount: bool,
}

/// `G:` from `G:\`; a folder as it is.
pub fn short_place(at: &str) -> String {
    let b = at.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        at[..2].to_ascii_uppercase()
    } else {
        at.to_string()
    }
}

/// Where a cache file is: its drive letter (`C:`) or its folder.
pub fn cache_place(path: &str) -> String {
    let b = path.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return path[..2].to_ascii_uppercase();
    }
    match path.rsplit_once('/') {
        Some(("", _)) => "/".to_string(),
        Some((dir, _)) => dir.to_string(),
        None => path.to_string(),
    }
}

/// The text after a status file's time stamp (`2026-12-12 10:00:00 UTC: why`).
fn after_time(s: &str) -> &str {
    s.split_once(" UTC: ").map_or(s, |(_, why)| why)
}

/// What the NAS line says, from the status file's `nas`.
fn nas_line(nas: &str) -> String {
    if nas == "up" {
        "NAS connected".to_string()
    } else if let Some(rest) = nas.strip_prefix("down for ") {
        format!("NAS unreachable for {rest}")
    } else if let Some(rest) = nas.strip_prefix("fenced ") {
        format!("NAS volume fenced {rest}: another computer may be using it")
    } else {
        format!("NAS: {nas}")
    }
}

/// The card for a drive, at `now` (Unix seconds).
pub fn drive_view(d: &DriveInfo, now: u64) -> DriveView {
    let st: Option<&Status> = d.status.as_ref();
    let fresh = st.is_some_and(|s| s.state == "stopped" || s.age(now).is_some_and(|a| a <= 5));
    let live = st.filter(|_| fresh);
    let running = d.service_state == "running";

    let (pill, health) = match d.service_state.as_str() {
        "running" => match live.map(|s| s.state.as_str()) {
            Some("serving") => ("Mounted", Health::Good),
            Some("starting") => ("Starting", Health::Busy),
            Some("waiting for the NAS volume") => ("Waiting for the NAS", Health::Waiting),
            Some("detaching") => ("Detaching", Health::Busy),
            Some("stopping" | "stopped") => ("Unmounting", Health::Busy),
            Some(_) => ("Running", Health::Busy),
            None if st.is_none() => ("Running", Health::Good),
            None => ("Not responding", Health::Problem),
        },
        "starting" => ("Starting", Health::Busy),
        "stopping" => ("Unmounting", Health::Busy),
        "stopped" if st.is_some_and(|s| s.error.is_some()) => ("Stopped by an error", Health::Problem),
        "stopped" => ("Unmounted", Health::Off),
        "failed" => ("Failed", Health::Problem),
        _ => ("Unknown", Health::Problem),
    };

    let volume = d.volumes.iter().find(|v| v.size_bytes.is_some()).or(d.volumes.first());
    let mut title = volume.and_then(|v| v.label.clone()).filter(|l| !l.is_empty()).unwrap_or_else(|| d.name.clone());
    if let Some(v) = volume {
        title += &format!(" ({})", short_place(&v.at));
    }

    let space = volume.and_then(|v| {
        let (size, free) = (v.size_bytes?, v.free_bytes?);
        let used = size.saturating_sub(free);
        Some(Bar {
            fraction: Some(if size > 0 { used as f32 / size as f32 } else { 0.0 }),
            text: format!("{} used of {}", self::size(used), self::size(size)),
        })
    });

    // The cache's size as it was set up (the file, write log included);
    // the status file counts only what it can hold besides the write log.
    let holds = st.and_then(|s| s.cache_size);
    let cache_size = d.settings.as_ref().and_then(|s| s.cache_size_bytes).or(holds);
    let cache_path = st.and_then(|s| s.cache_path.clone()).or(d.settings.as_ref().and_then(|s| s.cache_path.clone()));
    let cache = match (cache_size, cache_path) {
        (Some(size), Some(path)) if size > 0 => {
            let place = format!("Cache on {}, {}", cache_place(&path), self::size(size));
            // A drive still running an older nasdisk (until it restarts
            // after an upgrade) does not say how full its cache is.
            Some(match (st.and_then(|s| s.cache_filled), holds) {
                (Some(filled), Some(holds)) if holds > 0 => Bar {
                    fraction: Some(filled as f32 / holds as f32),
                    text: format!("{place}: {}% filled", percent(filled, holds)),
                },
                _ => Bar { fraction: None, text: place },
            })
        }
        _ => None,
    };

    let reads = live.filter(|s| s.state == "serving").and_then(|s| match (s.reads, s.reads_from_ssd) {
        (Some(r), Some(h)) if r > 0 => {
            Some(format!("{}% of reads came from the SSD in the last minute", percent(h, r)))
        }
        (Some(_), Some(_)) => Some("No reads in the last minute".to_string()),
        _ => None,
    });

    let writes = st.and_then(|s| {
        if s.log_size == Some(0) {
            return Some("Writes go straight to the NAS".to_string());
        }
        let unsent = s.log_unsent?;
        Some(if unsent == 0 {
            "Everything is on the NAS".to_string()
        } else if running && fresh {
            match s.writeback_rate {
                Some(r) if r > 0 => format!("Not yet on the NAS: {}, being sent at {}/s", size(unsent), size(r)),
                _ => format!("Not yet on the NAS: {}, waiting to be sent", size(unsent)),
            }
        } else {
            format!("Not yet on the NAS: {}, sent once the drive is mounted again", size(unsent))
        })
    });

    let mut notes = Vec::new();
    if let Some(e) = st.and_then(|s| s.error.as_ref()) {
        notes.push(format!("Error: {e}"));
    }
    if let Some(why) = st.and_then(|s| {
        let at = s.stop_refused_unix_ms? / 1000;
        (now.saturating_sub(at) <= 300).then_some(s.stop_refused.as_ref()?)
    }) {
        notes.push(format!("Unmount was refused: {}", after_time(why)));
    }
    if st.is_none() {
        if let Some(e) = &d.status_error {
            if e.contains("os error 5") || e.contains("ermission denied") {
                notes.push(
                    "Update nasdisk to see this drive's details: its status file is for administrators only.".into(),
                );
            } else if running {
                notes.push(format!("No status: {e}"));
            }
        }
    }
    if health == Health::Problem && pill == "Not responding" {
        notes.push("The drive has not reported for a while: nasdisk may be stuck.".into());
    }
    if d.start_at_boot == Some(false) {
        notes.push("Mount at startup is off".into());
    }

    DriveView {
        title,
        pill: pill.to_string(),
        health,
        nas: live.filter(|_| running).and_then(|s| s.nas.as_deref()).map(nas_line),
        space,
        cache,
        reads,
        writes,
        notes,
        can_mount: matches!(d.service_state.as_str(), "stopped" | "failed"),
        can_unmount: running && !matches!(live.map(|s| s.state.as_str()), Some("stopping" | "detaching")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Settings, Volume};

    #[test]
    fn sizes() {
        assert_eq!(size(512), "512 bytes");
        assert_eq!(size(8 << 40), "8 TiB");
        assert_eq!(size((11 << 40) / 10), "1.1 TiB");
        assert_eq!(size(612 << 30), "612 GiB");
        assert_eq!(size(310 << 20), "310 MiB");
        assert_eq!(size(1_288_490_188), "1.2 GiB");
        assert_eq!(percent(960, 1000), 96);
        assert_eq!(percent(9999, 10000), 99);
        assert_eq!(percent(5, 0), 0);
    }

    fn serving(now: u64) -> DriveInfo {
        DriveInfo {
            name: "games".into(),
            service_state: "running".into(),
            start_at_boot: Some(true),
            status: Some(Status {
                state: "serving".into(),
                nas: Some("up".into()),
                cache_path: Some(r"C:\ProgramData\nasdisk\games-cache.bin".into()),
                cache_size: Some(1 << 40),
                cache_filled: Some(900 << 30),
                log_size: Some(16 << 30),
                log_unsent: Some(1_288_490_188),
                writeback_rate: Some(310 << 20),
                reads: Some(1000),
                reads_from_ssd: Some(960),
                updated_unix: Some(now),
                ..Status::default()
            }),
            volumes: vec![Volume {
                at: r"G:\".into(),
                label: Some("Games".into()),
                file_system: Some("NTFS".into()),
                size_bytes: Some(8 << 40),
                free_bytes: Some((8 << 40) - (11 << 40) / 10),
            }],
            ..DriveInfo::default()
        }
    }

    #[test]
    fn a_mounted_drive() {
        let v = drive_view(&serving(100), 101);
        assert_eq!(v.title, "Games (G:)");
        assert_eq!((v.pill.as_str(), v.health), ("Mounted", Health::Good));
        assert_eq!(v.nas.as_deref(), Some("NAS connected"));
        assert_eq!(v.space.unwrap().text, "1.1 TiB used of 8 TiB");
        assert_eq!(
            v.cache.unwrap(),
            Bar { fraction: Some(900.0 / 1024.0), text: "Cache on C:, 1 TiB: 88% filled".into() }
        );
        assert_eq!(v.reads.as_deref(), Some("96% of reads came from the SSD in the last minute"));
        assert_eq!(v.writes.as_deref(), Some("Not yet on the NAS: 1.2 GiB, being sent at 310 MiB/s"));
        assert!(v.notes.is_empty(), "{:?}", v.notes);
        assert!(v.can_unmount && !v.can_mount);
    }

    #[test]
    fn a_stale_status_file_is_not_trusted() {
        let v = drive_view(&serving(100), 120);
        assert_eq!((v.pill.as_str(), v.health), ("Not responding", Health::Problem));
        assert_eq!(v.nas, None);
        assert_eq!(v.reads, None);
        assert!(v.notes[0].contains("has not reported"));
    }

    #[test]
    fn the_cache_is_as_big_as_it_was_set_up() {
        // 11 GiB with a write log of 1 GiB: the status file says it holds
        // 10 GiB besides the log, half of it filled.
        let mut d = serving(100);
        let st = d.status.as_mut().unwrap();
        (st.cache_size, st.cache_filled) = (Some(10 << 30), Some(5 << 30));
        d.settings =
            Some(Settings { cache_size_bytes: Some(11 << 30), log_size_bytes: Some(1 << 30), ..Settings::default() });
        let v = drive_view(&d, 101);
        assert_eq!(v.cache, Some(Bar { fraction: Some(0.5), text: "Cache on C:, 11 GiB: 50% filled".into() }));
    }

    #[test]
    fn a_drive_on_an_older_nasdisk_shows_no_cache_fill() {
        // Before an upgrade's restart, the running nasdisk writes no
        // cache_filled_bytes: the size comes from the settings, and the
        // card says nothing about how full the cache is.
        let mut d = serving(100);
        let st = d.status.as_mut().unwrap();
        st.cache_filled = None;
        st.cache_size = None;
        d.settings = Some(Settings { cache_size_bytes: Some(1 << 40), ..Settings::default() });
        let v = drive_view(&d, 101);
        assert_eq!(v.cache, Some(Bar { fraction: None, text: "Cache on C:, 1 TiB".into() }));
    }

    #[test]
    fn an_unmounted_drive() {
        let mut d = serving(100);
        d.service_state = "stopped".into();
        d.start_at_boot = Some(false);
        d.volumes.clear();
        let st = d.status.as_mut().unwrap();
        st.state = "stopped".into();
        st.log_unsent = Some(0);
        let v = drive_view(&d, 5000);
        assert_eq!(v.title, "games");
        assert_eq!((v.pill.as_str(), v.health), ("Unmounted", Health::Off));
        assert_eq!(v.writes.as_deref(), Some("Everything is on the NAS"));
        assert_eq!(v.notes, ["Mount at startup is off"]);
        assert!(v.can_mount && !v.can_unmount);
    }

    #[test]
    fn waiting_refused_and_unreadable() {
        let mut d = serving(100);
        let st = d.status.as_mut().unwrap();
        st.state = "waiting for the NAS volume".into();
        st.nas = Some("down for 12 s (timed out)".into());
        st.stop_refused = Some("2026-12-12 10:00:00 UTC: explorer.exe (process 4) has the drive open".into());
        st.stop_refused_unix_ms = Some(90_000);
        st.writeback_rate = Some(0);
        let v = drive_view(&d, 101);
        assert_eq!((v.pill.as_str(), v.health), ("Waiting for the NAS", Health::Waiting));
        assert_eq!(v.nas.as_deref(), Some("NAS unreachable for 12 s (timed out)"));
        assert_eq!(v.writes.as_deref(), Some("Not yet on the NAS: 1.2 GiB, waiting to be sent"));
        assert_eq!(v.notes, ["Unmount was refused: explorer.exe (process 4) has the drive open"]);

        d.status = None;
        d.status_error = Some(r"cannot read C:\x.status: Access is denied. (os error 5)".into());
        let v = drive_view(&d, 101);
        assert_eq!(v.pill, "Running");
        assert!(v.notes[0].starts_with("Update nasdisk"));
    }

    #[test]
    fn places() {
        assert_eq!(short_place(r"g:\"), "G:");
        assert_eq!(short_place("/mnt/data"), "/mnt/data");
        assert_eq!(cache_place("/var/lib/nasdisk/c.bin"), "/var/lib/nasdisk");
        assert_eq!(cache_place("/c.bin"), "/");
    }
}
