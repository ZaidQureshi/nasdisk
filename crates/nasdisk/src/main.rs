//! nasdisk: an SSD-cached network disk for Windows, backed by a TrueNAS zvol.
//!
//! Phase 0 has one command, `spike-target`: a RAM-backed iSCSI target used to
//! measure the loopback path through the Windows inbox iSCSI initiator.

mod ramdisk;

use iscsi_target::params::Prefs;
use iscsi_target::{info, logging, Target, TargetConfig};
use ramdisk::RamDisk;
use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "\
Usage: nasdisk <command> [options]

Commands:
  spike-target   Serve a RAM disk over iSCSI (Phase 0 loopback benchmark)

spike-target options:
  --listen ADDR         Address to listen on (default 127.0.0.1:3260)
  --size SIZE           RAM disk size, e.g. 8G (default 8G; memory is used
                        only as blocks are written)
  --iqn IQN             Target name (default iqn.2026-12.local.nasdisk:spike)
  --max-recv-data SIZE  Largest data segment we accept (default 256K)
  --first-burst SIZE    Largest unsolicited write burst (default 256K)
  --max-burst SIZE      Largest solicited burst (default 16M - 1K)
  --queue-depth N       Commands the initiator may have queued (default 128)
  -v, --verbose         More logging (repeat for protocol traces)
  -q, --quiet           Warnings and errors only

  -V, --version         Print the version
  -h, --help            Print this help
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("spike-target") => spike_target(&args[1..]),
        Some("-V") | Some("--version") => {
            println!("nasdisk {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("-h") | Some("--help") | None => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nasdisk: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Parses sizes such as `4096`, `256K`, `16M`, `8G` or `2TiB` (powers of 2).
fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let mult: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return Err(format!("unknown size unit in {s:?}")),
    };
    let n: u64 = num.trim().parse().map_err(|_| format!("bad size {s:?}"))?;
    n.checked_mul(mult).ok_or_else(|| format!("size {s:?} is too large"))
}

fn value<'a>(it: &mut std::slice::Iter<'a, String>, name: &str) -> Result<&'a str, String> {
    it.next().map(String::as_str).ok_or_else(|| format!("{name} needs a value"))
}

fn segment_size(s: &str, name: &str) -> Result<u32, String> {
    let n = parse_size(s)?;
    if !(512..=16_777_215).contains(&n) {
        return Err(format!("{name} must be between 512 and 16777215 bytes"));
    }
    Ok(n as u32)
}

fn spike_target(args: &[String]) -> Result<(), String> {
    let mut listen = "127.0.0.1:3260".to_string();
    let mut size: u64 = 8 << 30;
    let mut iqn = "iqn.2026-12.local.nasdisk:spike".to_string();
    let mut prefs = Prefs::default();
    let mut window: u32 = 128;
    let mut level = logging::INFO;

    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--listen" => listen = value(&mut it, a)?.to_string(),
            "--size" => size = parse_size(value(&mut it, a)?)?,
            "--iqn" => iqn = value(&mut it, a)?.to_string(),
            "--max-recv-data" => prefs.max_recv_data_segment_length = segment_size(value(&mut it, a)?, a)?,
            "--first-burst" => prefs.first_burst_length = segment_size(value(&mut it, a)?, a)?,
            "--max-burst" => prefs.max_burst_length = segment_size(value(&mut it, a)?, a)?,
            "--queue-depth" => {
                window = value(&mut it, a)?.parse().map_err(|_| "--queue-depth needs a number".to_string())?;
                if !(1..=4096).contains(&window) {
                    return Err("--queue-depth must be between 1 and 4096".into());
                }
            }
            "-v" | "--verbose" => level = (level + 1).min(logging::TRACE),
            "-vv" => level = logging::TRACE,
            "-q" | "--quiet" => level = logging::WARN,
            _ => return Err(format!("unknown option {a:?}\n\n{USAGE}")),
        }
    }
    if size < 1 << 20 {
        return Err("--size must be at least 1M".into());
    }
    logging::set_level(level);

    let dev = Arc::new(RamDisk::new(size, 512, 3));
    let mut cfg = TargetConfig::new(iqn, "NASDISKSPIKE0001");
    cfg.alias = Some("nasdisk spike".into());
    cfg.product = "nasdisk spike".into();
    cfg.prefs = prefs;
    cfg.cmd_window = window;
    let target = Target::new(cfg, dev);

    let listener = TcpListener::bind(&listen).map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    info!(
        "nasdisk {} spike target {} serving a {} MiB RAM disk on {}",
        env!("CARGO_PKG_VERSION"),
        target.config.iqn,
        size >> 20,
        listen
    );
    iscsi_target::serve(listener, target).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::parse_size;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert_eq!(parse_size("256K").unwrap(), 256 << 10);
        assert_eq!(parse_size("8G").unwrap(), 8 << 30);
        assert_eq!(parse_size("2TiB").unwrap(), 2 << 40);
        assert!(parse_size("5X").is_err());
    }
}
