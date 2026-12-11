//! The configuration file: one `key = value` per line; `#` starts a comment.
//!
//! ```text
//! # The NAS volume: the iSCSI disk with this SCSI serial number (Windows),
//! # or a file (for tests).
//! nas_serial = 9d8a0f4ba15f000
//! cache_path = C:\ProgramData\nasdisk\cache.bin
//! cache_size = 48G
//! name = steam
//! chap_secret_file = C:\ProgramData\nasdisk\loopback-chap.txt
//! ```

use crate::parse_size;
use nasdisk_engine::IoMode;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// Where the NAS volume is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NasSource {
    /// The disk whose SCSI unit serial number is this (Windows).
    Serial(String),
    /// A file or device path, with its sector size.
    Path { path: PathBuf, sector: u32 },
}

#[derive(Clone, Debug)]
pub struct Config {
    pub file: PathBuf,
    pub nas: NasSource,
    pub cache_path: PathBuf,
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
                _ => return Err(at(format!("unknown setting {k:?}"))),
            }
        }

        let nas = match (nas_serial, nas_path) {
            (Some(s), None) => NasSource::Serial(s),
            (None, Some(p)) => NasSource::Path { path: p, sector: nas_sector },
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
        // Overlapped I/O is the default: on beast it doubled cached reads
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
        Ok(Config {
            file: file.to_path_buf(),
            nas,
            cache_path: cache_path.ok_or("set cache_path")?,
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
        })
    }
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
            "# comment\n nas_serial = 9d8a0f4ba15f000 \ncache_path = C:\\x\\cache.bin\ncache_size = 48G # test\n\
             name = Steam\nchap_secret_file = s.txt\nallowed_pids = 4, 8\nfetch_unit = 128K\nwarm_start = no\n",
        )
        .unwrap();
        assert_eq!(c.nas, NasSource::Serial("9d8a0f4ba15f000".into()));
        assert_eq!(c.cache_size, Some(48 << 30));
        assert_eq!(c.iqn, "iqn.2026-12.local.nasdisk:steam");
        assert_eq!(c.allowed_pids, Some(vec![4, 8]));
        assert_eq!(c.allowed_services, if cfg!(windows) { vec!["MSiSCSI".to_string()] } else { vec![] });
        assert_eq!(c.io, IoMode::Overlapped);
        assert_eq!(c.fetch_unit, 128 << 10);
        assert!(!c.warm_start && c.cache_writes);
        assert_eq!(c.listen.to_string(), "127.0.0.1:3260");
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
}
