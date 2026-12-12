//! The configuration file: one `key = value` per line; `#` starts a comment.
//!
//! ```text
//! # The NAS volume: the iSCSI disk with this SCSI serial number (Windows),
//! # or a file (for tests).
//! nas_serial = 0123456789abcdef
//! cache_path = C:\ProgramData\nasdisk\cache.bin
//! cache_size = 48G
//! name = steam
//! chap_secret_file = C:\ProgramData\nasdisk\loopback-chap.txt
//! ```
//!
//! The service can also log in to the NAS itself when Windows has no
//! session to it (`nas_target`, `nas_portal`, `nas_chap_user`,
//! `nas_chap_secret_file`). On Linux and macOS nasdisk always logs in to the
//! NAS itself, with these settings and `nas_initiator_name`.

use crate::parse_size;
use nasdisk_engine::IoMode;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// How nasdisk logs in to the NAS: on Windows the login the service makes
/// when Windows has no session to it; elsewhere the login of nasdisk's own
/// initiator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NasLogin {
    /// The NAS target's IQN.
    pub target: String,
    /// Its portal: address (or host name) and port.
    pub address: String,
    pub port: u16,
    /// One-way CHAP: our CHAP name, and the file holding the target's
    /// secret.
    pub chap: Option<(String, PathBuf)>,
}

/// The process priority while serving (Windows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Normal,
    AboveNormal,
    High,
}

impl Priority {
    pub fn name(self) -> &'static str {
        match self {
            Priority::Normal => "normal",
            Priority::AboveNormal => "above_normal",
            Priority::High => "high",
        }
    }
}

/// How the served disk reaches this computer's programs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frontend {
    /// An iSCSI target on the loopback address, which the operating
    /// system's initiator logs in to (Windows).
    Iscsi,
    /// /dev/nbdN through the kernel's NBD driver (Linux).
    Nbd,
    /// /dev/diskN: a disk image that macOS attaches from serve's own NFS
    /// server (macOS).
    Nfs,
}

impl Frontend {
    /// The frontend of this operating system.
    pub fn native() -> Frontend {
        if cfg!(target_os = "linux") {
            Frontend::Nbd
        } else if cfg!(target_os = "macos") {
            Frontend::Nfs
        } else {
            Frontend::Iscsi
        }
    }
}

/// Where the NAS volume is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NasSource {
    /// The iSCSI disk whose SCSI unit serial number is this: a disk Windows
    /// sees, or elsewhere the LUN nasdisk logs in to (`nas_login`).
    Serial(String),
    /// A file or device path, with its sector size.
    Path { path: PathBuf, sector: u32 },
}

/// The loopback connection's send buffer on Windows unless the
/// configuration says otherwise (`tcp_send_buffer`).
const DEFAULT_SEND_BUFFER: usize = 8 << 20;
/// How long the writer waits to send responses together on Windows unless
/// the configuration says otherwise (`tcp_coalesce_us`).
const DEFAULT_COALESCE_US: u32 = 100;

#[derive(Clone, Debug)]
pub struct Config {
    pub file: PathBuf,
    pub nas: NasSource,
    pub cache_path: PathBuf,
    /// How the served disk reaches this computer's programs.
    pub frontend: Frontend,
    /// Size for `cache-create`.
    pub cache_size: Option<u64>,
    /// Write log size for `cache-create`: 0 makes a write-through cache.
    pub log_size: u64,
    pub listen: SocketAddr,
    /// Short name of the disk: the target alias and the end of its IQN.
    pub name: String,
    pub iqn: String,
    pub chap_user: String,
    pub chap_secret_file: Option<PathBuf>,
    /// Processes allowed to own the initiator end of a connection; `None`
    /// allows any.
    pub allowed_pids: Option<Vec<u32>>,
    /// Windows services whose process may also own it (when
    /// `allowed_pids` is set).
    pub allowed_services: Vec<String>,
    /// Threads that execute reads, and as many again for the other disk
    /// commands.
    pub workers: usize,
    /// How the NAS disk and the cache file are read and written (Windows;
    /// one file descriptor serves any number of threads elsewhere).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub io: IoMode,
    pub fetch_unit: u32,
    /// Seconds between statistics lines; 0 turns them off.
    pub stats_interval: u64,
    pub warm_start: bool,
    /// Write-back: data written back to the NAS is also kept in the read
    /// cache.
    pub cache_writes: bool,
    /// How long a request that needs the NAS may wait for it before
    /// Windows is told to try again (seconds; kept under Windows' 25 s
    /// command timeout).
    pub nas_wait: u64,
    /// After this many seconds without the NAS, such requests fail at once.
    pub nas_fail_fast: u64,
    /// The NAS login: on Windows the one the service makes when Windows has
    /// none (optional); elsewhere the one nasdisk makes (needed with
    /// `nas_serial`).
    pub nas_login: Option<NasLogin>,
    /// The iSCSI name nasdisk logs in to the NAS with (Linux and macOS);
    /// `None`: one made from the host name.
    #[cfg_attr(windows, allow(dead_code))]
    pub nas_initiator_name: Option<String>,
    /// The status file `serve` and the service rewrite every second.
    pub status_path: PathBuf,
    /// The service's log file.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub log_path: PathBuf,
    /// A switch for speed tests of the loopback connection (Windows):
    /// acknowledge every TCP segment at once.
    pub tcp_quick_ack: bool,
    /// The socket send buffer of the loopback connection (`None`: the
    /// system sizes it). 8 MiB on Windows by default: with the size Windows
    /// picks, a send of a large read waits for the initiator's
    /// acknowledgements, which halved the speed of 1 MiB reads.
    pub tcp_send_buffer: Option<usize>,
    /// Send each response to the initiator on its own instead of the ready
    /// ones together.
    pub tcp_send_each: bool,
    /// Ping the initiator once a pause between commands reaches this many
    /// microseconds, to time where pauses come from; 0: never.
    pub tcp_idle_ping_us: u32,
    /// Wait up to this many microseconds for the responses of the commands
    /// running and send them together; 0: send what is ready at once. 100
    /// on Windows by default: Windows' iSCSI initiator stops reading the
    /// connection for one or two 15.6 ms timer ticks when responses arrive
    /// microseconds apart, which made parallel reads 2 to 6 times slower.
    pub tcp_coalesce_us: u32,
    /// Leave at least this many microseconds between sends; 0: no gap.
    pub tcp_send_gap_us: u32,
    /// The most one send call to the initiator carries (whole PDUs).
    pub tcp_send_chunk: usize,
    /// Send responses in the order their commands were run.
    pub tcp_in_order: bool,
    /// The timer resolution to ask Windows for while serving, in
    /// milliseconds; 0 leaves Windows' own.
    pub timer_resolution: u32,
    /// The process priority while serving (Windows).
    pub priority: Priority,
}

fn yes_no(key: &str, v: &str) -> Result<bool, String> {
    match v.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" | "1" => Ok(true),
        "no" | "false" | "off" | "0" => Ok(false),
        _ => Err(format!("{key} must be yes or no")),
    }
}

fn number<T: std::str::FromStr>(key: &str, v: &str) -> Result<T, String> {
    v.parse().map_err(|_| format!("{key} must be a number"))
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Self::parse(&text, path).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str, file: &Path) -> Result<Config, String> {
        let mut nas_serial = None;
        let mut nas_path = None;
        let mut nas_sector = 4096u32;
        let mut cache_path = None;
        let mut cache_size = None;
        let mut log_size = 0u64;
        let mut listen: SocketAddr = "127.0.0.1:3260".parse().unwrap();
        let mut name = "nasdisk".to_string();
        let mut iqn = None;
        let mut chap_user = "nasdisk".to_string();
        let mut chap_secret_file = None;
        let mut allowed_pids = if cfg!(windows) { Some(vec![4]) } else { None };
        let mut allowed_services = if cfg!(windows) { vec!["MSiSCSI".to_string()] } else { Vec::new() };
        let mut workers = 8usize;
        let mut handles = None;
        let mut overlapped = None;
        let mut fetch_unit = 64u32 << 10;
        let mut stats_interval = 60u64;
        let mut warm_start = true;
        let mut cache_writes = true;
        let mut listen_anywhere = false;
        let mut nas_wait = 15u64;
        let mut nas_fail_fast = 120u64;
        let mut nas_target = None;
        let mut nas_portal = None;
        let mut nas_chap_user = None;
        let mut nas_chap_secret_file = None;
        let mut nas_initiator_name = None;
        let mut frontend = Frontend::native();
        let mut status_path = None;
        let mut log_path = None;
        let mut tcp_quick_ack = false;
        let mut tcp_send_buffer = cfg!(windows).then_some(DEFAULT_SEND_BUFFER);
        let mut tcp_send_each = false;
        let mut tcp_idle_ping_us = 0u32;
        let mut tcp_coalesce_us = if cfg!(windows) { DEFAULT_COALESCE_US } else { 0 };
        let mut tcp_send_gap_us = 0u32;
        let mut tcp_send_chunk = 256usize << 10;
        let mut tcp_in_order = false;
        let mut timer_resolution = 0u32;
        let mut priority = Priority::Normal;

        for (n, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let (k, v) = line.split_once('=').ok_or_else(|| format!("line {}: expected key = value", n + 1))?;
            let (k, v) = (k.trim(), v.trim());
            let at = |e: String| format!("line {}: {e}", n + 1);
            match k {
                "nas_serial" => nas_serial = Some(v.to_string()),
                "nas_path" => nas_path = Some(PathBuf::from(v)),
                "nas_sector" => {
                    nas_sector = number(k, v).map_err(at)?;
                    if !nas_sector.is_power_of_two() || !(512..=4096).contains(&nas_sector) {
                        return Err(at("nas_sector must be 512, 1024, 2048 or 4096".into()));
                    }
                }
                "cache_path" => cache_path = Some(PathBuf::from(v)),
                "cache_size" => cache_size = Some(parse_size(v).map_err(at)?),
                "log_size" => log_size = parse_size(v).map_err(at)?,
                "listen" => listen = v.parse().map_err(|_| at(format!("{v:?} is not an address:port")))?,
                "listen_anywhere" => listen_anywhere = yes_no(k, v).map_err(at)?,
                "name" => {
                    if v.is_empty() || !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
                        return Err(at("name may contain letters, digits, '-' and '.'".into()));
                    }
                    name = v.to_ascii_lowercase();
                }
                "iqn" => iqn = Some(v.to_string()),
                "chap_user" => chap_user = v.to_string(),
                "chap_secret_file" => chap_secret_file = Some(PathBuf::from(v)),
                "allowed_pids" => {
                    allowed_pids = if v.eq_ignore_ascii_case("any") {
                        None
                    } else {
                        Some(v.split(',').map(|p| number(k, p.trim())).collect::<Result<_, _>>().map_err(at)?)
                    }
                }
                "allowed_services" => {
                    allowed_services = v
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
                        .map(str::to_string)
                        .collect()
                }
                "workers" => workers = number(k, v).map_err(at)?,
                "handles" => handles = Some(number(k, v).map_err(at)?),
                "io" => {
                    overlapped = Some(match v.to_ascii_lowercase().as_str() {
                        "overlapped" => true,
                        "handles" => false,
                        _ => return Err(at("io must be overlapped or handles".into())),
                    })
                }
                "fetch_unit" => {
                    let u = parse_size(v).map_err(at)?;
                    if u == 0 || u % 4096 != 0 || (256 << 10) % u != 0 {
                        return Err(at("fetch_unit must be 4K, 8K, 16K, 32K, 64K, 128K or 256K".into()));
                    }
                    fetch_unit = u as u32;
                }
                "stats_interval" => stats_interval = number(k, v).map_err(at)?,
                "warm_start" => warm_start = yes_no(k, v).map_err(at)?,
                "cache_writes" => cache_writes = yes_no(k, v).map_err(at)?,
                "nas_wait" => {
                    nas_wait = number(k, v).map_err(at)?;
                    if !(1..=20).contains(&nas_wait) {
                        return Err(at(
                            "nas_wait must be 1 to 20 seconds (Windows gives up on a command after 25)".into()
                        ));
                    }
                }
                "nas_fail_fast" => nas_fail_fast = number(k, v).map_err(at)?,
                "nas_target" => nas_target = Some(v.to_string()),
                "nas_portal" => nas_portal = Some(portal(v).map_err(at)?),
                "nas_chap_user" => nas_chap_user = Some(v.to_string()),
                "nas_chap_secret_file" => nas_chap_secret_file = Some(PathBuf::from(v)),
                "nas_initiator_name" => nas_initiator_name = Some(iscsi_name(v).map_err(at)?),
                "frontend" => {
                    frontend = match v.to_ascii_lowercase().as_str() {
                        "iscsi" => Frontend::Iscsi,
                        "nbd" if cfg!(target_os = "linux") => Frontend::Nbd,
                        "nbd" => return Err(at("frontend nbd works on Linux only".into())),
                        "nfs" if cfg!(target_os = "macos") => Frontend::Nfs,
                        "nfs" => return Err(at("frontend nfs works on macOS only".into())),
                        _ => return Err(at("frontend must be iscsi, nbd or nfs".into())),
                    }
                }
                "status_path" => status_path = Some(PathBuf::from(v)),
                "log_path" => log_path = Some(PathBuf::from(v)),
                "tcp_quick_ack" => tcp_quick_ack = yes_no(k, v).map_err(at)?,
                "tcp_send_each" => tcp_send_each = yes_no(k, v).map_err(at)?,
                "tcp_coalesce_us" => {
                    tcp_coalesce_us = number(k, v).map_err(at)?;
                    if tcp_coalesce_us > 10_000 {
                        return Err(at("tcp_coalesce_us must be 0 (off) to 10000 microseconds".into()));
                    }
                }
                "tcp_send_gap_us" => {
                    tcp_send_gap_us = number(k, v).map_err(at)?;
                    if tcp_send_gap_us > 10_000 {
                        return Err(at("tcp_send_gap_us must be 0 (off) to 10000 microseconds".into()));
                    }
                }
                "tcp_in_order" => tcp_in_order = yes_no(k, v).map_err(at)?,
                "tcp_send_chunk" => {
                    let b = parse_size(v).map_err(at)?;
                    if !(4 << 10..=64 << 20).contains(&b) {
                        return Err(at("tcp_send_chunk must be 4K to 64M".into()));
                    }
                    tcp_send_chunk = b as usize;
                }
                "tcp_idle_ping_us" => {
                    tcp_idle_ping_us = number(k, v).map_err(at)?;
                    if tcp_idle_ping_us != 0 && !(50..=1_000_000).contains(&tcp_idle_ping_us) {
                        return Err(at("tcp_idle_ping_us must be 0 (never) or 50 to 1000000 microseconds".into()));
                    }
                }
                "tcp_send_buffer" => {
                    tcp_send_buffer = if v.eq_ignore_ascii_case("auto") {
                        None
                    } else {
                        let b = parse_size(v).map_err(at)?;
                        if !(64 << 10..=64 << 20).contains(&b) {
                            return Err(at("tcp_send_buffer must be auto, or 64K to 64M".into()));
                        }
                        Some(b as usize)
                    }
                }
                "timer_resolution" => {
                    timer_resolution = number(k, v).map_err(at)?;
                    if timer_resolution > 15 {
                        return Err(at("timer_resolution must be 0 (Windows' own) to 15 milliseconds".into()));
                    }
                }
                "priority" => {
                    priority = match v.to_ascii_lowercase().as_str() {
                        "normal" => Priority::Normal,
                        "above_normal" => Priority::AboveNormal,
                        "high" => Priority::High,
                        _ => return Err(at("priority must be normal, above_normal or high".into())),
                    }
                }
                _ => return Err(at(format!("unknown setting {k:?}"))),
            }
        }

        // Relative paths are relative to the configuration file's folder,
        // not to where the program runs (the service runs in System32).
        let dir = file.parent().unwrap_or(Path::new(""));
        let resolve = |p: PathBuf| if p.is_relative() { dir.join(p) } else { p };
        let (cache_path, chap_secret_file) = (cache_path.map(resolve), chap_secret_file.map(resolve));
        let (status_path, log_path) = (status_path.map(resolve), log_path.map(resolve));
        let nas_chap_secret_file = nas_chap_secret_file.map(resolve);
        let nas = match (nas_serial, nas_path) {
            (Some(s), None) => NasSource::Serial(s),
            (None, Some(p)) => NasSource::Path { path: resolve(p), sector: nas_sector },
            (None, None) => return Err("set nas_serial (or nas_path)".into()),
            (Some(_), Some(_)) => return Err("set only one of nas_serial and nas_path".into()),
        };
        if !listen.ip().is_loopback() && !listen_anywhere {
            return Err(format!(
                "listen = {listen} is not a loopback address; the target must only be reachable from this \
                 computer (set listen_anywhere = yes to override)"
            ));
        }
        if !(1..=256).contains(&workers) {
            return Err("workers must be between 1 and 256".into());
        }
        // Overlapped I/O is the default: on the test PC it doubled cached reads
        // (1.3 to 2.8 GB/s sequential, 18K to 28K IOPS for 4 KiB at QD32).
        let overlapped = overlapped.unwrap_or(true);
        if overlapped && handles.is_some() {
            return Err("handles applies only with io = handles".into());
        }
        let handles = handles.unwrap_or(16);
        if !(1..=64).contains(&handles) {
            return Err("handles must be between 1 and 64".into());
        }
        let iqn = iqn.unwrap_or_else(|| format!("iqn.2026-12.local.nasdisk:{name}"));
        let chap = match (nas_chap_user, nas_chap_secret_file) {
            (Some(u), Some(f)) => Some((u, f)),
            (None, None) => None,
            _ => return Err("set both nas_chap_user and nas_chap_secret_file, or neither".into()),
        };
        let nas_login = match (nas_target, nas_portal) {
            (Some(target), Some((address, port))) => Some(NasLogin { target, address, port, chap }),
            (None, None) if chap.is_none() => None,
            (None, _) => return Err("nas_portal and nas_chap_* need nas_target".into()),
            (Some(_), None) => return Err("nas_target needs nas_portal".into()),
        };
        // Beside the configuration file by default.
        let beside = |ext: &str| file.with_file_name(format!("{name}.{ext}"));
        let status_path = status_path.unwrap_or_else(|| beside("status"));
        let log_path = log_path.unwrap_or_else(|| beside("log"));
        Ok(Config {
            file: file.to_path_buf(),
            nas,
            cache_path: cache_path.ok_or("set cache_path")?,
            frontend,
            cache_size,
            log_size,
            listen,
            name,
            iqn,
            chap_user,
            chap_secret_file,
            allowed_pids,
            allowed_services,
            workers,
            io: if overlapped { IoMode::Overlapped } else { IoMode::Handles(handles) },
            fetch_unit,
            stats_interval,
            warm_start,
            cache_writes,
            nas_wait,
            nas_fail_fast,
            nas_login,
            nas_initiator_name,
            status_path,
            log_path,
            tcp_quick_ack,
            tcp_send_buffer,
            tcp_send_each,
            tcp_idle_ping_us,
            tcp_coalesce_us,
            tcp_send_gap_us,
            tcp_send_chunk,
            tcp_in_order,
            timer_resolution,
            priority,
        })
    }
}

/// `address[:port]`, the port 3260 by default; an IPv6 address goes in
/// brackets when a port follows.
fn portal(v: &str) -> Result<(String, u16), String> {
    let bad = || format!("{v:?} is not address[:port]");
    let (host, port) = if let Some(rest) = v.strip_prefix('[') {
        let (h, after) = rest.split_once(']').ok_or_else(bad)?;
        match after.strip_prefix(':') {
            Some(p) => (h, Some(p)),
            None if after.is_empty() => (h, None),
            None => return Err(bad()),
        }
    } else {
        match v.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h, Some(p)),
            _ => (v, None),
        }
    };
    let port = match port {
        Some(p) => p.parse::<u16>().ok().filter(|&p| p > 0).ok_or_else(bad)?,
        None => 3260,
    };
    if host.is_empty() || host.contains(char::is_whitespace) {
        return Err(bad());
    }
    Ok((host.to_string(), port))
}

/// An iSCSI name (RFC 3720, 3.2.6): `iqn.`, `eui.` or `naa.` and then
/// letters, digits, `-`, `.` and `:`. Names are compared without regard to
/// case, so it is kept in lower case.
fn iscsi_name(v: &str) -> Result<String, String> {
    let n = v.to_ascii_lowercase();
    let ok_prefix = ["iqn.", "eui.", "naa."].iter().any(|p| n.starts_with(p) && n.len() > p.len());
    let ok_chars = n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':'));
    if !ok_prefix || !ok_chars || n.len() > 223 {
        return Err(format!(
            "{v:?} is not an iSCSI name (such as iqn.2026-12.local.nasdisk.client:mybox: letters, digits, '-', \
             '.' and ':')"
        ));
    }
    Ok(n)
}

/// Reads a CHAP secret: the file's text without surrounding whitespace,
/// 12 to 16 characters as the Microsoft initiator requires.
pub fn read_chap_secret(path: &Path) -> Result<Vec<u8>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let secret = text.trim().as_bytes().to_vec();
    if !(12..=16).contains(&secret.len()) {
        return Err(format!("the CHAP secret in {} must be 12 to 16 characters", path.display()));
    }
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(t: &str) -> Result<Config, String> {
        Config::parse(t, Path::new("test.conf"))
    }

    #[test]
    fn full_config() {
        let c = parse(
            "# comment\n nas_serial = 0123456789abcdef \ncache_path = C:\\x\\cache.bin\ncache_size = 48G # test\n\
             name = Steam\nchap_secret_file = s.txt\nallowed_pids = 4, 8\nfetch_unit = 128K\nwarm_start = no\n",
        )
        .unwrap();
        assert_eq!(c.nas, NasSource::Serial("0123456789abcdef".into()));
        assert_eq!(c.cache_size, Some(48 << 30));
        assert_eq!(c.iqn, "iqn.2026-12.local.nasdisk:steam");
        assert_eq!(c.allowed_pids, Some(vec![4, 8]));
        assert_eq!(c.allowed_services, if cfg!(windows) { vec!["MSiSCSI".to_string()] } else { vec![] });
        assert_eq!(c.io, IoMode::Overlapped);
        assert_eq!(c.fetch_unit, 128 << 10);
        assert!(!c.warm_start && c.cache_writes);
        assert_eq!(c.listen.to_string(), "127.0.0.1:3260");
        assert_eq!(c.frontend, Frontend::native());
        assert_eq!(parse("nas_serial = a\ncache_path = x\nfrontend = iSCSI").unwrap().frontend, Frontend::Iscsi);
        assert!(parse("nas_serial = a\ncache_path = x\nfrontend = ublk").unwrap_err().contains("iscsi, nbd or nfs"));
        let nbd = parse("nas_serial = a\ncache_path = x\nfrontend = nbd");
        if cfg!(target_os = "linux") {
            assert_eq!(nbd.unwrap().frontend, Frontend::Nbd);
        } else {
            assert!(nbd.unwrap_err().contains("Linux only"));
        }
        let nfs = parse("nas_serial = a\ncache_path = x\nfrontend = NFS");
        if cfg!(target_os = "macos") {
            assert_eq!(nfs.unwrap().frontend, Frontend::Nfs);
        } else {
            assert!(nfs.unwrap_err().contains("macOS only"));
        }
        assert!(!parse("nas_serial = a\ncache_path = x\ncache_writes = no").unwrap().cache_writes);
    }

    #[test]
    fn mistakes_are_reported() {
        assert!(parse("cache_path = x").unwrap_err().contains("nas_serial"));
        assert!(parse("nas_serial = a\ncache_path = x\nbogus = 1").unwrap_err().contains("unknown setting"));
        assert!(parse("nas_serial = a\ncache_path = x\nlisten = 0.0.0.0:3260").unwrap_err().contains("loopback"));
        assert!(parse("nas_serial = a\nnas_path = b\ncache_path = x").is_err());
        assert!(parse("nas_serial = a\ncache_path = x\nfetch_unit = 48K").is_err());
        assert!(parse("nas_serial = a\ncache_path = x\nname = a b").is_err());
        let c = parse("nas_path = /tmp/n\nnas_sector = 512\ncache_path = x\nallowed_pids = any").unwrap();
        assert_eq!(c.nas, NasSource::Path { path: "/tmp/n".into(), sector: 512 });
        assert_eq!(c.allowed_pids, None);
        let c = parse("nas_serial = a\ncache_path = x\nallowed_services = MSiSCSI, Other\nio = overlapped").unwrap();
        assert_eq!(c.allowed_services, vec!["MSiSCSI".to_string(), "Other".to_string()]);
        assert_eq!(c.io, IoMode::Overlapped);
        let c = parse("nas_serial = a\ncache_path = x\nallowed_services = none\nio = handles\nhandles = 4").unwrap();
        assert!(c.allowed_services.is_empty());
        assert_eq!(c.io, IoMode::Handles(4));
        assert_eq!(parse("nas_serial = a\ncache_path = x\nio = handles").unwrap().io, IoMode::Handles(16));
        assert!(parse("nas_serial = a\ncache_path = x\nhandles = 4").unwrap_err().contains("only with io = handles"));
        assert!(parse("nas_serial = a\ncache_path = x\nio = handles\nhandles = 65").is_err());
        assert!(parse("nas_serial = a\ncache_path = x\nio = async").unwrap_err().contains("io must be"));
        let c = parse("nas_serial = a\ncache_path = x\nnas_wait = 10\nnas_fail_fast = 300").unwrap();
        assert_eq!((c.nas_wait, c.nas_fail_fast), (10, 300));
        assert!(parse("nas_serial = a\ncache_path = x\nnas_wait = 30").unwrap_err().contains("25"));
        assert!(parse("nas_serial = a\ncache_path = x\nnas_wait = 0").is_err());
    }

    #[test]
    fn speed_test_switches() {
        let base = "nas_serial = a\ncache_path = x\n";
        let c = parse(base).unwrap();
        assert!(!c.tcp_quick_ack && !c.tcp_send_each && c.tcp_idle_ping_us == 0 && !c.tcp_in_order);
        // Windows' initiator needs the 8 MiB send buffer and the responses
        // sent together; elsewhere the system's defaults stand.
        let (buffer, coalesce) = if cfg!(windows) { (Some(8 << 20), 100) } else { (None, 0) };
        assert_eq!((c.tcp_coalesce_us, c.tcp_send_gap_us), (coalesce, 0));
        assert_eq!((c.tcp_send_buffer, c.timer_resolution, c.priority), (buffer, 0, Priority::Normal));
        let c = parse(&format!("{base}tcp_coalesce_us = 0\ntcp_send_buffer = auto")).unwrap();
        assert_eq!((c.tcp_coalesce_us, c.tcp_send_buffer, c.tcp_send_chunk), (0, None, 256 << 10));
        assert_eq!(parse(&format!("{base}tcp_send_chunk = 1M")).unwrap().tcp_send_chunk, 1 << 20);
        assert!(parse(&format!("{base}tcp_send_chunk = 1K")).unwrap_err().contains("4K"));
        let c = parse(&format!(
            "{base}tcp_quick_ack = yes\ntcp_send_buffer = 8M\ntimer_resolution = 1\npriority = above_normal\ntcp_send_each = yes\ntcp_idle_ping_us = 1000\ntcp_coalesce_us = 100\ntcp_send_gap_us = 25\ntcp_in_order = yes"
        ))
        .unwrap();
        assert!(c.tcp_quick_ack && c.tcp_send_each && c.tcp_idle_ping_us == 1000 && c.tcp_in_order);
        assert_eq!((c.tcp_coalesce_us, c.tcp_send_gap_us), (100, 25));
        assert!(parse(&format!("{base}tcp_send_gap_us = 10001")).is_err());
        assert_eq!((c.tcp_send_buffer, c.timer_resolution, c.priority), (Some(8 << 20), 1, Priority::AboveNormal));
        assert_eq!(parse(&format!("{base}tcp_send_buffer = auto")).unwrap().tcp_send_buffer, None);
        assert_eq!(parse(&format!("{base}priority = HIGH")).unwrap().priority, Priority::High);
        assert!(parse(&format!("{base}tcp_send_buffer = 0")).unwrap_err().contains("64K"));
        assert!(parse(&format!("{base}tcp_send_buffer = 1G")).is_err());
        assert!(parse(&format!("{base}timer_resolution = 16")).unwrap_err().contains("15"));
        assert!(parse(&format!("{base}priority = realtime")).is_err());
    }

    #[test]
    fn nas_login_and_paths() {
        let base = "nas_serial = a\ncache_path = x\nname = trial\n";
        let c = Config::parse(base, Path::new("/etc/nasdisk/trial.conf")).unwrap();
        assert_eq!(c.nas_login, None);
        assert_eq!(c.status_path, PathBuf::from("/etc/nasdisk/trial.status"));
        assert_eq!(c.log_path, PathBuf::from("/etc/nasdisk/trial.log"));
        // Relative paths are taken from the configuration file's folder.
        assert_eq!(c.cache_path, PathBuf::from("/etc/nasdisk/x"));
        let c = Config::parse(
            "nas_path = img/nas.img\ncache_path = /var/c.bin\nchap_secret_file = s.txt\nlog_path = l.log",
            Path::new("/etc/nasdisk/t.conf"),
        )
        .unwrap();
        assert_eq!(c.nas, NasSource::Path { path: "/etc/nasdisk/img/nas.img".into(), sector: 4096 });
        assert_eq!(c.cache_path, PathBuf::from("/var/c.bin"));
        assert_eq!(c.chap_secret_file, Some(PathBuf::from("/etc/nasdisk/s.txt")));
        assert_eq!(c.log_path, PathBuf::from("/etc/nasdisk/l.log"));
        let c = parse(&format!(
            "{base}nas_target = iqn.2005-10.org.freenas.ctl:x\nnas_portal = 192.0.2.10\nnas_chap_user = mypc\n\
             nas_chap_secret_file = s.txt\nstatus_path = st\nlog_path = lg"
        ))
        .unwrap();
        let l = c.nas_login.unwrap();
        assert_eq!(
            (l.target.as_str(), l.address.as_str(), l.port),
            ("iqn.2005-10.org.freenas.ctl:x", "192.0.2.10", 3260)
        );
        assert_eq!(l.chap, Some(("mypc".to_string(), PathBuf::from("s.txt"))));
        assert_eq!((c.status_path, c.log_path), (PathBuf::from("st"), PathBuf::from("lg")));
        let l = parse(&format!("{base}nas_target = t\nnas_portal = nas.lan:3261")).unwrap().nas_login.unwrap();
        assert_eq!((l.address.as_str(), l.port, l.chap), ("nas.lan", 3261, None));
        let l = parse(&format!("{base}nas_target = t\nnas_portal = [fd00::6]:3262")).unwrap().nas_login.unwrap();
        assert_eq!((l.address.as_str(), l.port), ("fd00::6", 3262));
        let l = parse(&format!("{base}nas_target = t\nnas_portal = fd00::6")).unwrap().nas_login.unwrap();
        assert_eq!((l.address.as_str(), l.port), ("fd00::6", 3260));
        assert!(parse(&format!("{base}nas_target = t")).unwrap_err().contains("nas_portal"));
        assert!(parse(&format!("{base}nas_portal = 192.0.2.10")).unwrap_err().contains("nas_target"));
        assert!(parse(&format!("{base}nas_target = t\nnas_portal = 192.0.2.10\nnas_chap_user = b")).is_err());
        assert!(parse(&format!("{base}nas_target = t\nnas_portal = 192.0.2.10:0")).is_err());
        assert!(parse(&format!("{base}nas_target = t\nnas_portal = 192.0.2.10:x")).is_err());
        assert_eq!(parse(base).unwrap().nas_initiator_name, None);
        let c = parse(&format!("{base}nas_initiator_name = IQN.2026-12.local.nasdisk.client:MyBox")).unwrap();
        assert_eq!(c.nas_initiator_name.as_deref(), Some("iqn.2026-12.local.nasdisk.client:mybox"));
        assert!(parse(&format!("{base}nas_initiator_name = mybox")).unwrap_err().contains("iSCSI name"));
        assert!(parse(&format!("{base}nas_initiator_name = iqn.x y")).is_err());
        assert!(parse(&format!("{base}nas_initiator_name = iqn.")).is_err());
    }
}
