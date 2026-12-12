//! What the app knows about drives and disks: read from `nasdisk drives
//! --json`, `nasdisk local-disks --json` and the drives' status files.

use serde::Deserialize;
use std::collections::BTreeMap;

/// `nasdisk drives --json`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DriveList {
    pub drives: Vec<DriveInfo>,
}

/// One drive installed as a service.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct DriveInfo {
    pub name: String,
    /// The Windows service, systemd unit or launchd label.
    pub service: String,
    /// running, stopped, starting, stopping, failed or unknown.
    pub service_state: String,
    pub pid: Option<u32>,
    pub start_at_boot: Option<bool>,
    /// Whether this account mounts and unmounts it without administrator
    /// rights (older nasdisk programs do not say: they need them).
    pub mount_without_admin: bool,
    /// The configuration file.
    pub config: Option<String>,
    /// Why the configuration could not be read (on Windows only
    /// administrators can read it).
    pub config_error: Option<String>,
    pub settings: Option<Settings>,
    pub status_path: Option<String>,
    #[serde(deserialize_with = "status_map")]
    pub status: Option<Status>,
    pub status_error: Option<String>,
    pub status_age_seconds: Option<u64>,
    pub volumes: Vec<Volume>,
}

impl DriveInfo {
    /// The NAS volume's serial number, from the configuration or, where
    /// only administrators can read that, the status file.
    pub fn nas_serial(&self) -> Option<&str> {
        self.settings
            .as_ref()
            .and_then(|s| s.nas_serial.as_deref())
            .or_else(|| self.status.as_ref().and_then(|s| s.nas_serial.as_deref()))
    }

    /// The NAS target's iSCSI name, from the configuration or the status
    /// file.
    pub fn nas_target(&self) -> Option<&str> {
        self.settings
            .as_ref()
            .and_then(|s| s.nas_target.as_deref())
            .or_else(|| self.status.as_ref().and_then(|s| s.nas_target.as_deref()))
    }
}

/// The configuration's settings, when it could be read.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub nas_serial: Option<String>,
    pub nas_path: Option<String>,
    pub nas_target: Option<String>,
    pub nas_portal: Option<String>,
    pub cache_path: Option<String>,
    pub cache_size_bytes: Option<u64>,
    pub log_size_bytes: Option<u64>,
}

/// A mounted file system of a drive.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Volume {
    /// `G:\`, `/mnt/data`.
    pub at: String,
    pub label: Option<String>,
    pub file_system: Option<String>,
    pub size_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
}

/// `nasdisk local-disks --json`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct LocalDiskList {
    pub disks: Vec<LocalDisk>,
}

/// A file system on this computer's own disks where a cache could go.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct LocalDisk {
    /// `C:\`, `/`, `/Volumes/Fast`.
    pub root: String,
    pub label: String,
    pub file_system: String,
    pub size_bytes: u64,
    pub free_bytes: u64,
    pub device: String,
    pub model: String,
    /// NVMe, SATA, USB, ...
    pub bus: String,
    /// ssd, hdd or unknown.
    pub kind: String,
    /// Why a cache should not go here, if it should not.
    pub unsuitable: Option<String>,
}

/// What a drive's status file says (rewritten every second while the
/// drive is served).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// starting, waiting for the NAS volume, serving, detaching, stopping
    /// or stopped.
    pub state: String,
    /// `up`, `down for 12 s (...)` or `fenced (...)`.
    pub nas: Option<String>,
    /// What the computer sees: `logged in, disk 5`, `/dev/nbd0 mounted at
    /// /mnt/data`.
    pub drive: Option<String>,
    pub cache_path: Option<String>,
    /// The NAS volume's serial number and target.
    pub nas_serial: Option<String>,
    pub nas_target: Option<String>,
    pub cache_size: Option<u64>,
    pub cache_filled: Option<u64>,
    /// The write log: its size, what it holds, and what the NAS still
    /// lacks.
    pub log_size: Option<u64>,
    pub log_used: Option<u64>,
    pub log_unsent: Option<u64>,
    /// Bytes per second written back to the NAS over the last 10 s.
    pub writeback_rate: Option<u64>,
    /// Bytes read over the last minute, and those that came from the SSD.
    pub reads: Option<u64>,
    pub reads_from_ssd: Option<u64>,
    pub detach_left: Option<u64>,
    pub last_problem: Option<String>,
    pub stop_refused: Option<String>,
    pub stop_refused_unix_ms: Option<u64>,
    pub error: Option<String>,
    pub updated_unix: Option<u64>,
}

impl Status {
    /// From the status file's keys and values.
    pub fn from_map(m: &BTreeMap<String, String>) -> Status {
        let text = |k: &str| m.get(k).cloned();
        let num = |k: &str| m.get(k).and_then(|v| v.parse().ok());
        Status {
            state: text("state").unwrap_or_default(),
            nas: text("nas"),
            drive: text("drive"),
            cache_path: text("cache_path"),
            nas_serial: text("nas_serial"),
            nas_target: text("nas_target"),
            cache_size: num("cache_size_bytes"),
            cache_filled: num("cache_filled_bytes"),
            log_size: num("log_size_bytes"),
            log_used: num("log_used_bytes"),
            log_unsent: num("log_unsent_bytes"),
            writeback_rate: num("writeback_per_second_bytes"),
            reads: num("reads_last_minute_bytes"),
            reads_from_ssd: num("reads_from_ssd_last_minute_bytes"),
            detach_left: num("detach_left_bytes"),
            last_problem: text("last_problem"),
            stop_refused: text("stop_refused"),
            stop_refused_unix_ms: num("stop_refused_unix_ms"),
            error: text("error"),
            updated_unix: num("updated_unix"),
        }
    }

    /// From a status file's text: `key = value` lines.
    pub fn parse(text: &str) -> Status {
        let m = text
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter_map(|l| l.split_once(" = "))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect();
        Status::from_map(&m)
    }

    /// Seconds since the file was written, at `now` (Unix seconds).
    pub fn age(&self, now: u64) -> Option<u64> {
        self.updated_unix.map(|t| now.saturating_sub(t))
    }
}

/// The status object in `drives --json`: numbers and text, taken as text.
fn status_map<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Status>, D::Error> {
    let raw: Option<BTreeMap<String, serde_json::Value>> = Option::deserialize(d)?;
    Ok(raw.map(|m| {
        let text = m
            .into_iter()
            .map(|(k, v)| {
                let v = match v {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                };
                (k, v)
            })
            .collect();
        Status::from_map(&text)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_nasdisk_drives_prints() {
        let json = r#"{
  "drives": [
    {
      "name": "games",
      "service": "nasdisk-games",
      "service_state": "running",
      "pid": 4242,
      "start_at_boot": true,
      "config": "C:\\ProgramData\\nasdisk\\games.conf",
      "config_error": "cannot read C:\\ProgramData\\nasdisk\\games.conf: Access is denied. (os error 5)",
      "settings": null,
      "status_path": "C:\\ProgramData\\nasdisk\\games.status",
      "status": {
        "cache_filled_bytes": 1099511627776,
        "cache_path": "C:\\ProgramData\\nasdisk\\games-cache.bin",
        "cache_size_bytes": 1099511627776,
        "drive": "logged in, disk 5",
        "log_unsent_bytes": 1288490188,
        "nas": "up",
        "pid": 4242,
        "reads_from_ssd_last_minute_bytes": 960,
        "reads_last_minute_bytes": 1000,
        "state": "serving",
        "updated_unix": 1797000000,
        "writeback_per_second_bytes": 325058560
      },
      "status_error": null,
      "status_age_seconds": 0,
      "volumes": [
        {
          "at": "G:\\",
          "label": "Games",
          "file_system": "NTFS",
          "size_bytes": 8796093022208,
          "free_bytes": 7586866544640
        }
      ]
    }
  ]
}"#;
        let list: DriveList = serde_json::from_str(json).unwrap();
        let d = &list.drives[0];
        assert_eq!(d.service_state, "running");
        assert_eq!(d.start_at_boot, Some(true));
        let st = d.status.as_ref().unwrap();
        assert_eq!(st.state, "serving");
        assert_eq!(st.nas.as_deref(), Some("up"));
        assert_eq!(st.cache_size, Some(1 << 40));
        assert_eq!(st.reads_from_ssd, Some(960));
        assert_eq!(st.writeback_rate, Some(325_058_560));
        assert_eq!(d.volumes[0].label.as_deref(), Some("Games"));
        assert_eq!(d.volumes[0].at, "G:\\");
    }

    #[test]
    fn missing_fields_take_defaults() {
        let list: DriveList =
            serde_json::from_str(r#"{"drives":[{"name":"x","status":null,"future_field":[1,2]}]}"#).unwrap();
        assert_eq!(list.drives[0].name, "x");
        assert!(list.drives[0].status.is_none());
        assert!(list.drives[0].volumes.is_empty());
    }

    #[test]
    fn reads_a_status_file() {
        let st = Status::parse(
            "# nasdisk status\nname = games\nstate = waiting for the NAS volume\nupdated_unix = 100\n\
             log_unsent_bytes = 5\nstop_refused = 2026-12-12 10:00:00 UTC: explorer.exe has the drive open\n",
        );
        assert_eq!(st.state, "waiting for the NAS volume");
        assert_eq!(st.log_unsent, Some(5));
        assert_eq!(st.age(103), Some(3));
        assert!(st.stop_refused.unwrap().ends_with("has the drive open"));
    }

    #[test]
    fn reads_what_nasdisk_local_disks_prints() {
        let json = r#"{"disks":[{"root":"C:\\","label":"Windows","file_system":"NTFS","size_bytes":2000,
            "free_bytes":1000,"device":"PhysicalDrive0","model":"Samsung SSD 990 PRO 2TB","bus":"NVMe",
            "kind":"ssd","unsuitable":null}]}"#;
        let l: LocalDiskList = serde_json::from_str(json).unwrap();
        assert_eq!(l.disks[0].kind, "ssd");
        assert_eq!(l.disks[0].unsuitable, None);
    }
}

/// `nasdisk nas-find --json`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct NasFind {
    pub portal: String,
    /// The iSCSI name this computer logs in to the NAS as.
    pub initiator: String,
    pub volumes: Vec<FoundVolume>,
}

/// A target the NAS offers, and its LUN 0.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct FoundVolume {
    pub target: String,
    pub size_bytes: u64,
    pub serial: Option<String>,
    pub thin: bool,
    pub contents: Option<FoundContents>,
    /// Why nasdisk could not look at it.
    pub error: Option<String>,
}

/// What a volume holds.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct FoundContents {
    /// blank, nasdisk or other.
    pub kind: String,
    /// A nasdisk volume's label.
    pub label: String,
    /// What other data looks like: "an NTFS file system".
    pub what: String,
}
