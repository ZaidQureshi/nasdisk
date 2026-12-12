//! `nasdisk drives`: the drives installed on this computer as services, each
//! with its service's state, its settings, its status file and where its
//! file systems are mounted, for people and (with `--json`) for the nasdisk
//! app. Needs no administrator rights: where the configuration is for
//! administrators only (Windows), the status file, which everyone may read,
//! still says what the drive is doing and where its cache is.

use crate::admin::fmt_size;
use crate::config::{Config, NasSource};
use crate::json::{self, obj, Json};
use crate::status::{age, read_status};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// A drive installed as a service, as the service manager reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    /// The drive's name (the configuration's `name`).
    pub name: String,
    /// The service: a Windows service, a systemd unit or a launchd label.
    pub service: String,
    /// running, stopped, starting, stopping, failed or unknown.
    pub state: &'static str,
    pub pid: Option<u32>,
    /// Whether the drive starts with the computer.
    pub at_boot: Option<bool>,
    /// The configuration file, from the service's command line.
    pub config: Option<PathBuf>,
}

/// The drives the service manager knows.
fn installed() -> Result<Vec<Installed>, String> {
    #[cfg(windows)]
    return crate::service::installed();
    #[cfg(target_os = "linux")]
    return crate::systemd::installed();
    #[cfg(target_os = "macos")]
    return crate::launchd::installed();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    Ok(Vec::new())
}

/// The configuration file a command line names with `-c` or `--config`.
pub(crate) fn config_arg(args: &[String]) -> Option<PathBuf> {
    args.windows(2).find(|w| w[0] == "-c" || w[0] == "--config").map(|w| PathBuf::from(&w[1]))
}

/// A Windows service's command line as arguments: double quotes group, and
/// are dropped (the paths `service install` writes never end in a
/// backslash).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn split_command_line(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let (mut cur, mut quoted, mut any) = (String::new(), false, false);
    for c in cmd.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// A systemd `ExecStart=` line as arguments: double quotes group, a
/// backslash takes the next character as it is, and `%%` is a `%`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn split_systemd(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let (mut cur, mut quoted, mut any) = (String::new(), false, false);
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
                any = true;
            }
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur).replace("%%", "%"));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur.replace("%%", "%"));
    }
    out
}

/// A mounted file system of a drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// Where: `G:\`, `/mnt/data`.
    pub at: String,
    pub label: Option<String>,
    pub file_system: Option<String>,
    pub size: Option<u64>,
    pub free: Option<u64>,
}

/// One installed drive, with everything that can be found out about it.
struct Drive {
    installed: Installed,
    config: Result<Config, String>,
    status_path: Option<PathBuf>,
    status: Result<BTreeMap<String, String>, String>,
    volumes: Vec<Volume>,
    /// Whether this account can mount and unmount it (`nasdisk mount` and
    /// `unmount`) without administrator rights.
    mount_without_admin: bool,
}

/// Whether `nasdisk mount` and `unmount` work for this account without
/// administrator rights: it can read the settings, start the service and
/// send it nasdisk's stop request.
#[cfg(windows)]
fn mount_without_admin(inst: &Installed, config: &Result<Config, String>) -> bool {
    config.is_ok() && crate::service::may_start_and_stop(&inst.service)
}

#[cfg(not(windows))]
fn mount_without_admin(_: &Installed, _: &Result<Config, String>) -> bool {
    false
}

/// The status file's path: from the configuration, or where it is by
/// default (beside the configuration) when that cannot be read.
fn status_path(inst: &Installed, cfg: &Result<Config, String>) -> Option<PathBuf> {
    match cfg {
        Ok(c) => Some(c.status_path.clone()),
        Err(_) => inst.config.as_ref().map(|f| f.with_file_name(format!("{}.status", inst.name))),
    }
}

fn look(inst: Installed) -> Drive {
    let config = match &inst.config {
        Some(f) => Config::load(f),
        None => Err("the service's command line names no configuration file".to_string()),
    };
    let status_path = status_path(&inst, &config);
    let status = match &status_path {
        Some(p) => read_status(p),
        None => Err("no status file".to_string()),
    };
    // Only a drive being served has file systems to ask about; a stale
    // status file would point at a disk that is gone.
    let volumes = match &status {
        Ok(st)
            if inst.state == "running"
                && st.get("state").is_some_and(|s| s == "serving")
                && age(st).is_some_and(|a| a <= 5) =>
        {
            st.get("drive").map(|d| volumes(d)).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let mount_without_admin = mount_without_admin(&inst, &config);
    Drive { installed: inst, config, status_path, status, volumes, mount_without_admin }
}

/// The disk number in a Windows status file's drive line
/// (`logged in, disk 5`).
#[cfg_attr(not(windows), allow(dead_code))]
fn disk_number(drive: &str) -> Option<u32> {
    drive.strip_prefix("logged in, disk ")?.trim().parse().ok()
}

/// Where the mount points are in a Linux or macOS status file's drive line
/// (`/dev/nbd0 mounted at /mnt/a, /mnt/b`).
#[cfg_attr(windows, allow(dead_code))]
fn mount_points(drive: &str) -> Vec<String> {
    match drive.split_once(" mounted at ") {
        Some((_, at)) => at.split(", ").map(str::to_string).collect(),
        None => Vec::new(),
    }
}

#[cfg(windows)]
fn volumes(drive: &str) -> Vec<Volume> {
    use nasdisk_engine::win;
    let Some(disk) = disk_number(drive) else { return Vec::new() };
    let mut out = Vec::new();
    for device in win::volumes_on_disk(disk).unwrap_or_default() {
        for at in win::volume_mount_points(&device).unwrap_or_default() {
            let space = win::volume_space(&at).ok();
            out.push(Volume {
                label: space.as_ref().map(|s| s.label.clone()),
                file_system: space.as_ref().map(|s| s.file_system.clone()),
                size: space.as_ref().map(|s| s.size),
                free: space.as_ref().map(|s| s.free),
                at,
            });
        }
    }
    out
}

#[cfg(not(windows))]
fn volumes(drive: &str) -> Vec<Volume> {
    mount_points(drive)
        .into_iter()
        .map(|at| {
            let space = crate::localdisks::fs_space(&at);
            Volume {
                label: None,
                file_system: space.as_ref().map(|s| s.2.clone()),
                size: space.as_ref().map(|s| s.0),
                free: space.as_ref().map(|s| s.1),
                at,
            }
        })
        .collect()
}

/// The settings the app shows (no secrets: those are in files of their
/// own).
fn settings(c: &Config) -> Json {
    let mut o = obj().add("name", c.name.as_str());
    o = match &c.nas {
        NasSource::Serial(s) => o.add("nas_serial", s.as_str()),
        NasSource::Path { path, .. } => o.add("nas_path", path.as_path()),
    };
    if let Some(l) = &c.nas_login {
        o = o.add("nas_target", l.target.as_str()).add("nas_portal", format!("{}:{}", l.address, l.port));
    }
    o.add("cache_path", c.cache_path.as_path())
        .add("cache_size_bytes", c.cache_size)
        .add("log_size_bytes", c.log_size)
        .add("status_path", c.status_path.as_path())
        .add("log_path", c.log_path.as_path())
}

impl Drive {
    fn json(&self) -> Json {
        let i = &self.installed;
        let (st, st_err) = match &self.status {
            Ok(st) => (Some(st), None),
            Err(e) => (None, Some(e.as_str())),
        };
        obj()
            .add("name", i.name.as_str())
            .add("service", i.service.as_str())
            .add("service_state", i.state)
            .add("pid", i.pid)
            .add("start_at_boot", i.at_boot)
            .add("mount_without_admin", self.mount_without_admin)
            .add("config", i.config.as_deref())
            .add("config_error", self.config.as_ref().err().map(String::as_str))
            .add("settings", self.config.as_ref().ok().map(settings))
            .add("status_path", self.status_path.as_deref())
            .add("status", st.map(json::status_object))
            .add("status_error", st_err)
            .add("status_age_seconds", st.and_then(age))
            .add(
                "volumes",
                self.volumes
                    .iter()
                    .map(|v| {
                        obj()
                            .add("at", v.at.as_str())
                            .add("label", v.label.as_deref())
                            .add("file_system", v.file_system.as_deref())
                            .add("size_bytes", v.size)
                            .add("free_bytes", v.free)
                    })
                    .collect::<Vec<_>>(),
            )
    }

    fn print(&self) {
        let i = &self.installed;
        let mut head = format!("{}: service {} is {}", i.name, i.service, i.state);
        if let Some(p) = i.pid {
            head += &format!(" (process {p})");
        }
        match i.at_boot {
            Some(true) => head += ", starts with the computer",
            Some(false) => head += ", does not start with the computer",
            None => {}
        }
        println!("{head}");
        if let Some(c) = &i.config {
            println!("  config  {}", c.display());
        }
        match &self.status {
            Ok(st) => {
                let state = st.get("state").map_or("?", String::as_str);
                let stale = match (state, age(st)) {
                    ("stopped", _) => String::new(),
                    (_, Some(a)) if a > 5 => format!(" (written {a} s ago and not since)"),
                    _ => String::new(),
                };
                println!("  state   {state}{stale}");
                for key in ["nas", "drive", "cache", "reads", "log"] {
                    if let Some(v) = st.get(key) {
                        println!("  {key:<7} {v}");
                    }
                }
            }
            Err(e) => println!("  status  {e}"),
        }
        for v in &self.volumes {
            let mut line = format!("  mounted {}", v.at);
            if let Some(l) = v.label.as_deref().filter(|l| !l.is_empty()) {
                line += &format!(" \"{l}\"");
            }
            if let Some(f) = &v.file_system {
                line += &format!(", {f}");
            }
            if let (Some(size), Some(free)) = (v.size, v.free) {
                line += &format!(", {} used of {}", fmt_size(size.saturating_sub(free)), fmt_size(size));
            }
            println!("{line}");
        }
    }
}

/// `nasdisk drives [--json]`.
pub fn drives(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    let list: Vec<Drive> = installed()?.into_iter().map(look).collect();
    if as_json {
        print!("{}", obj().add("drives", list.iter().map(Drive::json).collect::<Vec<_>>()).pretty());
        return Ok(());
    }
    if list.is_empty() {
        println!("No drives are installed (nasdisk service install sets one up to start with the computer).");
    }
    for (n, d) in list.iter().enumerate() {
        if n > 0 {
            println!();
        }
        d.print();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn windows_command_lines() {
        let args = split_command_line(
            r#""C:\Program Files\nasdisk\nasdisk.exe" service-run -c "C:\ProgramData\nasdisk\games.conf""#,
        );
        assert_eq!(
            args,
            strings(&[
                r"C:\Program Files\nasdisk\nasdisk.exe",
                "service-run",
                "-c",
                r"C:\ProgramData\nasdisk\games.conf"
            ])
        );
        assert_eq!(config_arg(&args), Some(PathBuf::from(r"C:\ProgramData\nasdisk\games.conf")));
        assert_eq!(split_command_line("  a  \"\"  b "), strings(&["a", "", "b"]));
        assert_eq!(config_arg(&strings(&["x", "--config", "y"])), Some(PathBuf::from("y")));
        assert_eq!(config_arg(&strings(&["x", "-c"])), None);
    }

    #[test]
    fn systemd_command_lines() {
        let args = split_systemd(r#""/usr/local/bin/nasdisk" service-run -c "/etc/nas disk/a\"b\\c%%d.conf""#);
        assert_eq!(args, strings(&["/usr/local/bin/nasdisk", "service-run", "-c", r#"/etc/nas disk/a"b\c%d.conf"#]));
    }

    #[test]
    fn drive_lines() {
        assert_eq!(disk_number("logged in, disk 5"), Some(5));
        assert_eq!(disk_number("logged in, waiting for its disk"), None);
        assert_eq!(disk_number("-"), None);
        assert_eq!(mount_points("/dev/nbd0 mounted at /mnt/a, /mnt/b c"), strings(&["/mnt/a", "/mnt/b c"]));
        assert!(mount_points("/dev/nbd0 (not mounted)").is_empty());
        assert!(mount_points("/dev/disk5 ejected").is_empty());
    }

    #[test]
    fn unreadable_configuration_uses_the_default_status_path() {
        let inst = Installed {
            name: "games".into(),
            service: "nasdisk-games".into(),
            state: "running",
            pid: Some(7),
            at_boot: Some(true),
            config: Some(PathBuf::from("/nowhere/nasdisk/games.conf")),
        };
        let d = look(inst.clone());
        assert!(d.config.is_err());
        assert_eq!(d.status_path, Some(PathBuf::from("/nowhere/nasdisk/games.status")));
        assert!(d.status.is_err());
        assert!(d.volumes.is_empty());
        let j = d.json().pretty();
        for want in [
            "\"name\": \"games\"",
            "\"service_state\": \"running\"",
            "\"pid\": 7",
            "\"start_at_boot\": true",
            "\"settings\": null",
            "\"status\": null",
            "\"volumes\": []",
        ] {
            assert!(j.contains(want), "{want} in {j}");
        }
    }

    #[test]
    fn readable_drive_with_its_status() {
        let dir = std::env::temp_dir().join(format!("nasdisk-drives-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("t.conf");
        std::fs::write(&conf, "nas_path = n\ncache_path = c.bin\ncache_size = 2G\nname = t\n").unwrap();
        let cfg = Config::load(&conf).unwrap();
        crate::status::StatusFile::new(&cfg);
        let inst = Installed {
            name: "t".into(),
            service: "nasdisk-t".into(),
            state: "stopped",
            pid: None,
            at_boot: Some(false),
            config: Some(conf.clone()),
        };
        let d = look(inst);
        assert_eq!(d.status.as_ref().unwrap()["state"], "starting");
        let j = d.json().pretty();
        for want in ["\"cache_size_bytes\": 2147483648", "\"state\": \"starting\"", "\"config_error\": null"] {
            assert!(j.contains(want), "{want} in {j}");
        }
        assert!(j.contains("c.bin"), "{j}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lists_without_failing() {
        // Whatever is installed here (normally nothing); needs no rights.
        installed().unwrap();
    }
}
