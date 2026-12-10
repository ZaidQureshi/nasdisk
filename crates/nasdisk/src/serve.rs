//! `nasdisk serve`: attaches the NAS volume and the cache, and serves the
//! virtual disk over iSCSI on the loopback address until stopped.

use crate::admin::{fmt_size, open_cache, open_nas, parse_args};
use crate::config::read_chap_secret;
use crate::device::EngineDevice;
use crate::lock;
use crate::shutdown;
use iscsi_target::chap::ChapCredentials;
use iscsi_target::{error, info, logging, warn, Target, TargetConfig};
use nasdisk_engine::{Engine, Options, Stats};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn serve(args: &[String]) -> Result<(), String> {
    let mut level = logging::INFO;
    let cfg = parse_args(args, |a, _| {
        match a {
            "-v" | "--verbose" => level = (level + 1).min(logging::TRACE),
            "-vv" => level = logging::TRACE,
            "-q" | "--quiet" => level = logging::WARN,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    logging::set_level(level);
    nasdisk_engine::set_warning_sink(|m| warn!("{}", m));
    shutdown::install();
    #[cfg(windows)]
    shutdown::listen_for_stop(&cfg.name)?;
    info!("nasdisk {} starting with {}", env!("CARGO_PKG_VERSION"), cfg.file.display());

    let chap = match &cfg.chap_secret_file {
        Some(p) => Some(ChapCredentials { user: cfg.chap_user.clone(), secret: read_chap_secret(p)? }),
        None => {
            warn!("no chap_secret_file is set: logins to the disk need no password");
            None
        }
    };
    let _locks = (lock::lock_nas(&cfg)?, lock::lock_cache(&cfg)?);
    let (nas, desc) = open_nas(&cfg, false)?;
    info!("NAS volume: {}", desc);
    let ssd = open_cache(&cfg)?;
    info!("cache: {} ({})", cfg.cache_path.display(), fmt_size(ssd.size()));
    let opts = Options { fetch_unit: cfg.fetch_unit, warm_start: cfg.warm_start, ..Options::default() };
    let (engine, report) = Engine::open(nas, ssd, opts).map_err(|e| format!("cannot attach the volume: {e}"))?;
    let engine = Arc::new(engine);
    let img = engine.image();
    info!(
        "volume {} {:?}: {} virtual disk, generation {}",
        img.image_uuid,
        img.label,
        fmt_size(img.virtual_size),
        img.generation
    );
    if let Some(prev) = report.previous_cache {
        info!("the volume was last attached with another cache ({})", prev);
    }
    if report.warm {
        info!("warm start: {} cached lines ({}) loaded", report.lines, fmt_size(report.lines << 18));
    } else {
        info!("cold start: {}", report.cold_reason);
    }

    let result = run(&cfg, &engine, chap);
    let closed = engine.close();
    let total = engine.stats();
    info!("totals: {}", activity(&total, total.index.evictions));
    shutdown::finished();
    match (result, closed) {
        (Err(e), _) => Err(e),
        (Ok(()), Err(e)) => Err(format!("cannot close the cache cleanly (the next start will be cold): {e}")),
        (Ok(()), Ok(())) => {
            info!("closed: the cache map was saved");
            Ok(())
        }
    }
}

/// Serves the disk until a stop is requested or the listener fails.
fn run(cfg: &crate::config::Config, engine: &Arc<Engine>, chap: Option<ChapCredentials>) -> Result<(), String> {
    let uuid: String = engine.image().image_uuid.to_string().chars().filter(|c| *c != '-').collect();
    let serial = format!("NASDISK{}", uuid[..16].to_ascii_uppercase());
    let mut tc = TargetConfig::new(cfg.iqn.clone(), serial.clone());
    tc.alias = Some(format!("nasdisk {}", cfg.name));
    tc.workers = cfg.workers;
    tc.chap = chap;
    tc.allowed_peer_pids = cfg.allowed_pids.clone();
    let target = Target::new(tc, Arc::new(EngineDevice(engine.clone())));

    let listener = TcpListener::bind(cfg.listen).map_err(|e| format!("cannot listen on {}: {e}", cfg.listen))?;
    info!(
        "serving {} (serial {}) on {}{}",
        cfg.iqn,
        serial,
        cfg.listen,
        if target.config.chap.is_some() { " with CHAP" } else { "" }
    );
    let stop = Arc::new(AtomicBool::new(false));
    let server = {
        let (target, stop) = (target.clone(), stop.clone());
        std::thread::Builder::new()
            .name("iscsi-accept".into())
            .spawn(move || iscsi_target::serve_until(listener, target, stop))
            .map_err(|e| e.to_string())?
    };

    let interval = Duration::from_secs(cfg.stats_interval);
    let mut last = engine.stats();
    let mut next = Instant::now() + interval;
    while !shutdown::requested() && !server.is_finished() {
        shutdown::sleep(Duration::from_millis(500));
        if !interval.is_zero() && Instant::now() >= next {
            let now = engine.stats();
            let d = now.since(&last);
            if d.read_ops + d.write_ops + d.flush_ops + d.unmap_ops > 0 {
                info!(
                    "last {} s: {}",
                    interval.as_secs(),
                    activity(&d, now.index.evictions.saturating_sub(last.index.evictions))
                );
            }
            last = now;
            next += interval;
        }
    }

    stop.store(true, Ordering::SeqCst);
    let failed = if server.is_finished() {
        match server.join() {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(format!("the listener failed: {e}")),
            Err(_) => Some("the listener thread panicked".to_string()),
        }
    } else {
        info!("stopping");
        // The accept loop checks the flag after each connection.
        let _ = TcpStream::connect_timeout(&wake_address(cfg.listen), Duration::from_secs(2));
        let _ = server.join();
        None
    };
    let open = target.connections();
    if open > 0 {
        warn!(
            "closing {} open connection(s); log the initiator out before stopping (Disconnect-IscsiTarget), or \
             Windows may report failed writes",
            open
        );
        target.disconnect_all();
        let t = Instant::now();
        while target.connections() > 0 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        if target.connections() > 0 {
            error!("{} connection(s) did not end; closing the cache anyway", target.connections());
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Where to connect to reach a listener bound to `listen`.
fn wake_address(listen: SocketAddr) -> SocketAddr {
    match listen.ip() {
        IpAddr::V4(a) if a.is_unspecified() => SocketAddr::new(Ipv4Addr::LOCALHOST.into(), listen.port()),
        IpAddr::V6(a) if a.is_unspecified() => SocketAddr::new(Ipv6Addr::LOCALHOST.into(), listen.port()),
        _ => listen,
    }
}

fn mib(b: u64) -> String {
    format!("{:.1} MiB", b as f64 / (1u64 << 20) as f64)
}

/// One line about the counters in `d`.
fn activity(d: &Stats, evictions: u64) -> String {
    let mut s = format!("reads {} ({}", d.read_ops, mib(d.read_bytes));
    if d.read_bytes > 0 {
        s += &format!(", {:.1}% from the SSD", d.hit_bytes as f64 * 100.0 / d.read_bytes as f64);
    }
    s += &format!(
        "), NAS reads {}, SSD reads {}, SSD fills {}; writes {} ({}), flushes {}, trims {}; cache {}/{} lines \
         (small {}, main {}), evictions {}",
        mib(d.nas_read_bytes),
        mib(d.ssd_read_bytes),
        mib(d.fill_bytes),
        d.write_ops,
        mib(d.write_bytes),
        d.flush_ops,
        d.unmap_ops,
        d.index.used,
        d.index.slots,
        d.index.small,
        d.index.main,
        evictions
    );
    if d.rmw_ops > 0 {
        s += &format!(", partial-sector writes {}", d.rmw_ops);
    }
    if d.fills_dropped > 0 {
        s += &format!(", fills dropped {}", d.fills_dropped);
    }
    let errors = d.ssd_read_errors + d.ssd_write_errors + d.trim_errors;
    if errors > 0 {
        s += &format!(
            "; ERRORS: SSD reads {}, SSD writes {}, NAS trims {}",
            d.ssd_read_errors, d.ssd_write_errors, d.trim_errors
        );
    }
    s
}

/// `nasdisk stop`: asks the running `serve` to stop and waits until it has
/// saved the cache map and exited.
pub fn stop(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    #[cfg(windows)]
    {
        if !shutdown::request_stop(&cfg.name)? {
            println!("nasdisk serve for {:?} is not running.", cfg.name);
            return Ok(());
        }
        // serve holds the cache lock until it exits.
        let t = Instant::now();
        loop {
            match lock::lock_cache(&cfg) {
                Ok(_) => {
                    println!("Stopped.");
                    return Ok(());
                }
                Err(e) if e.contains("in use") && t.elapsed() < Duration::from_secs(120) => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                Err(e) => return Err(format!("serve was asked to stop, but: {e}")),
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = cfg;
        Err("stop works on Windows only; send SIGTERM or SIGINT to the serve process".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_addresses() {
        assert_eq!(wake_address("0.0.0.0:3260".parse().unwrap()).to_string(), "127.0.0.1:3260");
        assert_eq!(wake_address("[::]:3261".parse().unwrap()).to_string(), "[::1]:3261");
        assert_eq!(wake_address("127.0.0.2:3260".parse().unwrap()).to_string(), "127.0.0.2:3260");
    }

    #[test]
    fn activity_line() {
        let d = Stats { read_ops: 2, read_bytes: 4 << 20, hit_bytes: 1 << 20, ..Stats::default() };
        let s = activity(&d, 0);
        assert!(s.starts_with("reads 2 (4.0 MiB, 25.0% from the SSD)"), "{s}");
        assert!(!s.contains("ERRORS"));
    }
}
