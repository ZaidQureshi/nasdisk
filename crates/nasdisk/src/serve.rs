//! `nasdisk serve`: attaches the NAS volume and the cache, and serves the
//! virtual disk over iSCSI on the loopback address until stopped.

use crate::admin::{fmt_size, open_cache, parse_args};
use crate::config::{read_chap_secret, NasSource};
use crate::device::EngineDevice;
use crate::lock;
use crate::nas::nas_device;
use crate::shutdown;
use iscsi_target::chap::ChapCredentials;
use iscsi_target::{error, info, logging, warn, Target, TargetConfig, TargetStats};
use nasdisk_engine::{Engine, LinkState, LinkStatus, Options, Stats};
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
    let (nas, desc) = nas_device(&cfg)?;
    info!("NAS volume: {}", desc);
    match nas.connection() {
        Some(c) => info!("NAS login: {c}"),
        None if matches!(cfg.nas, NasSource::Serial(_)) => warn!(
            "cannot find the NAS disk's iSCSI session: a NAS restart that the initiator rides out will not be \
             noticed"
        ),
        None => {}
    }
    let ssd = open_cache(&cfg)?;
    info!("cache: {} ({})", cfg.cache_path.display(), fmt_size(ssd.size()));
    #[cfg(windows)]
    info!("I/O to the NAS disk and the cache file: {}", cfg.io);
    let opts = Options {
        fetch_unit: cfg.fetch_unit,
        warm_start: cfg.warm_start,
        cache_writes: cfg.cache_writes,
        nas_wait: Duration::from_secs(cfg.nas_wait),
        nas_fail_fast: Duration::from_secs(cfg.nas_fail_fast),
        ..Options::default()
    };
    let (engine, report) = Engine::open_device(nas, ssd, opts).map_err(|e| format!("cannot attach the volume: {e}"))?;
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
    if report.write_back {
        info!(
            "write-back: {} write log; {} records ({}) from earlier runs still to be written back",
            fmt_size(report.log_size),
            report.log_records,
            fmt_size(report.log_dirty_bytes)
        );
    } else {
        info!("write-through: writes go straight to the NAS");
    }
    engine.start().map_err(|e| format!("cannot start the background threads: {e}"))?;

    let started = Instant::now();
    let result = run(&cfg, &engine, chap);
    let closed = engine.close();
    let total = engine.stats();
    let target_total = result.as_ref().map_or(TargetStats::default(), |t| *t);
    let result = result.map(|_| ());
    let link = engine.link_status();
    info!(
        "totals: {}{}; NAS login checks {} (avg {})",
        activity(&total, total.index.evictions, &target_total, started.elapsed().as_secs_f64()),
        link_note(&link, 0),
        link.connection_checks,
        ms_each(link.connection_check_time.as_nanos() as u64, link.connection_checks)
    );
    shutdown::finished();
    match (result, closed) {
        (Err(e), _) => Err(e),
        (Ok(()), Err(e)) => Err(format!("cannot close the cache cleanly (the next start will be cold): {e}")),
        (Ok(()), Ok(())) => {
            info!("closed: the cache map was saved");
            if total.log.used > 0 {
                info!(
                    "{} of the write log is not yet on the NAS; writeback continues at the next start, and the \
                     volume stays tied to this cache until then",
                    fmt_size(total.log.used)
                );
            }
            Ok(())
        }
    }
}

/// Serves the disk until a stop is requested or the listener fails; returns
/// the target's final counters.
fn run(
    cfg: &crate::config::Config,
    engine: &Arc<Engine>,
    chap: Option<ChapCredentials>,
) -> Result<TargetStats, String> {
    let uuid: String = engine.image().image_uuid.to_string().chars().filter(|c| *c != '-').collect();
    let serial = format!("NASDISK{}", uuid[..16].to_ascii_uppercase());
    let mut tc = TargetConfig::new(cfg.iqn.clone(), serial.clone());
    tc.alias = Some(format!("nasdisk {}", cfg.name));
    tc.workers = cfg.workers;
    tc.chap = chap;
    tc.allowed_peer_pids = cfg.allowed_pids.clone();
    tc.allowed_peer_services = cfg.allowed_services.clone();
    let target = Target::new(tc, Arc::new(EngineDevice(engine.clone())));

    let listener = bind(cfg.listen)?;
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
    let (mut last, mut last_target, mut last_at) = (engine.stats(), target.stats(), Instant::now());
    let mut last_outages = 0;
    let mut next = last_at + interval;
    while !shutdown::requested() && !server.is_finished() {
        let wait = if interval.is_zero() {
            Duration::from_millis(500)
        } else {
            next.saturating_duration_since(Instant::now())
        };
        shutdown::sleep(wait.min(Duration::from_millis(500)));
        let at = Instant::now();
        if !interval.is_zero() && at >= next {
            let (now, now_target, link) = (engine.stats(), target.stats(), engine.link_status());
            let d = now.since(&last);
            let note = link_note(&link, last_outages);
            if d.read_ops + d.write_ops + d.flush_ops + d.unmap_ops + d.wb_writes + d.wb_batches + d.wb_verifies > 0
                || !note.is_empty()
            {
                info!(
                    "last {} s: {}{}",
                    interval.as_secs(),
                    activity(
                        &d,
                        now.index.evictions.saturating_sub(last.index.evictions),
                        &now_target.since(&last_target),
                        (at - last_at).as_secs_f64()
                    ),
                    note
                );
            }
            last_outages = link.outages;
            (last, last_target, last_at) = (now, now_target, at);
            // Skip intervals missed while the machine slept.
            while next <= at {
                next += interval;
            }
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
    failed.map_or(Ok(target.stats()), Err)
}

/// Where to connect to reach a listener bound to `listen`.
fn wake_address(listen: SocketAddr) -> SocketAddr {
    match listen.ip() {
        IpAddr::V4(a) if a.is_unspecified() => SocketAddr::new(Ipv4Addr::LOCALHOST.into(), listen.port()),
        IpAddr::V6(a) if a.is_unspecified() => SocketAddr::new(Ipv6Addr::LOCALHOST.into(), listen.port()),
        _ => listen,
    }
}

/// Listens on `addr`. A serve that was just killed can hold the port until
/// its process has fully ended, so a busy port is tried again for a few
/// seconds; the initiator holds its requests meanwhile.
fn bind(addr: SocketAddr) -> Result<TcpListener, String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut warned = false;
    loop {
        match TcpListener::bind(addr) {
            Ok(l) => return Ok(l),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                if !warned {
                    warn!("{addr} is in use; trying again for up to 5 s");
                    warned = true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(format!("cannot listen on {addr}: {e}")),
        }
    }
}

fn mib(b: u64) -> String {
    format!("{:.1} MiB", b as f64 / (1u64 << 20) as f64)
}

/// Milliseconds per request, or "-" when there were none.
fn ms_each(ns: u64, count: u64) -> String {
    if count == 0 {
        return "-".into();
    }
    format!("{:.3} ms", ns as f64 / count as f64 / 1e6)
}

/// Where the time went: average latencies, and how many requests were in
/// flight on average over `secs` seconds (total time / elapsed time).
fn timing(d: &Stats, t: &TargetStats, secs: f64) -> String {
    let secs = secs.max(1e-3);
    let flight = |ns: u64| ns as f64 / 1e9 / secs;
    let mut s = String::new();
    if d.read_ops > 0 {
        s += &format!(
            "reads avg {} ({:.1} in flight; SSD {} per request x{}, NAS {} per request x{})",
            ms_each(d.read_ns, d.read_ops),
            flight(d.read_ns),
            ms_each(d.ssd_read_ns, d.ssd_reads),
            d.ssd_reads,
            ms_each(d.nas_read_ns, d.nas_reads),
            d.nas_reads
        );
    }
    if d.write_ops > 0 {
        if !s.is_empty() {
            s += ", ";
        }
        s += &format!("writes avg {} ({:.1} in flight)", ms_each(d.write_ns, d.write_ops), flight(d.write_ns));
    }
    if t.commands > 0 {
        if !s.is_empty() {
            s += "; ";
        }
        s += &format!(
            "target: {} commands, avg {} ({} waiting for a worker), {:.1} in flight",
            t.commands,
            ms_each(t.command_ns, t.commands),
            ms_each(t.queued_ns, t.commands),
            flight(t.command_ns)
        );
    }
    s
}

/// The NAS link's state for a statistics line: empty while it is up and
/// has not gone down since `outages_before` outages.
fn link_note(l: &LinkStatus, outages_before: u64) -> String {
    let state = match l.state {
        LinkState::Up if l.outages == outages_before => return String::new(),
        LinkState::Up => format!("up for {:.0} s", l.duration.as_secs_f64()),
        LinkState::Down => format!("DOWN for {:.0} s ({})", l.duration.as_secs_f64(), l.reason),
        LinkState::Fenced => format!("FENCED ({})", l.reason),
    };
    format!(
        "; NAS link {state}, {} outage(s) in all, {} request(s) past their deadline ({} still running)",
        l.outages, l.timeouts, l.abandoned
    )
}

/// One line about the counters in `d`, gathered over `secs` seconds.
fn activity(d: &Stats, evictions: u64, t: &TargetStats, secs: f64) -> String {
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
    if d.wb_reconnects > 0 {
        s += &format!(", NAS reconnects noticed by writeback {}", d.wb_reconnects);
    }
    if d.log.size > 0 {
        s += &format!(
            "; log {} of {} used ({} unsent, {} unverified, {} dirty), {} records, cache flushes {}, waits for \
             space {}, for order {}; written back {} in {} writes ({} batches, {} trims, {} partial-sector reads), \
             NAS flushes {} ({} for overlaps)",
            mib(d.log.used),
            mib(d.log.size),
            mib(d.log.unsent),
            mib(d.log.unverified),
            mib(d.log.dirty_bytes),
            d.log_records,
            d.log_flushes,
            d.log_waits,
            d.log_order_waits,
            mib(d.wb_bytes),
            d.wb_writes,
            d.wb_batches,
            d.wb_trims,
            d.wb_rmw_reads,
            d.wb_verifies,
            d.wb_overlap_verifies
        );
        s += &format!(
            ", NAS flush avg {} (verify avg {}), {:.1} writes in flight, waits at epoch ends {} and for verifies {}, \
             copied to the read cache {} ({} dropped), {} of the log in flight",
            ms_each(d.wb_flush_ns, d.wb_verifies),
            ms_each(d.wb_verify_ns, d.wb_verifies),
            d.wb_send_ns as f64 / 1e9 / secs.max(1e-3),
            d.wb_epoch_waits,
            d.wb_verify_waits,
            mib(d.wb_cache_bytes),
            mib(d.wb_cache_dropped),
            mib(d.log.in_flight)
        );
    }
    let errors = d.ssd_read_errors + d.ssd_write_errors + d.trim_errors + d.wb_errors;
    if errors > 0 {
        s += &format!(
            "; ERRORS: SSD reads {}, SSD writes {}, NAS trims {}, writeback {}",
            d.ssd_read_errors, d.ssd_write_errors, d.trim_errors, d.wb_errors
        );
    }
    let tm = timing(d, t, secs);
    if !tm.is_empty() {
        s += "; timing: ";
        s += &tm;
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
        let s = activity(&d, 0, &TargetStats::default(), 1.0);
        assert!(s.starts_with("reads 2 (4.0 MiB, 25.0% from the SSD)"), "{s}");
        assert!(!s.contains("ERRORS") && !s.contains("; log "));
    }

    #[test]
    fn writeback_part() {
        use nasdisk_engine::LogStats;
        let log = LogStats { size: 1 << 30, used: 300 << 20, in_flight: 64 << 20, ..LogStats::default() };
        let d = Stats {
            wb_bytes: 256 << 20,
            wb_writes: 512,
            wb_batches: 8,
            wb_verifies: 2,
            wb_verify_ns: 500_000_000,
            wb_flush_ns: 400_000_000,
            wb_send_ns: 4_000_000_000,
            wb_epoch_waits: 3,
            wb_verify_waits: 1,
            wb_cache_bytes: 200 << 20,
            wb_cache_dropped: 1 << 20,
            log,
            ..Stats::default()
        };
        let s = activity(&d, 0, &TargetStats::default(), 1.0);
        // The trial scripts read these parts.
        assert!(s.contains("; log 300.0 MiB of 1024.0 MiB used ("), "{s}");
        assert!(s.contains("written back 256.0 MiB in 512 writes (8 batches,"), "{s}");
        assert!(
            s.contains(
                "NAS flushes 2 (0 for overlaps), NAS flush avg 200.000 ms (verify avg 250.000 ms), 4.0 writes in \
                 flight, waits at epoch ends 3 and for verifies 1, copied to the read cache 200.0 MiB (1.0 MiB \
                 dropped), 64.0 MiB of the log in flight"
            ),
            "{s}"
        );
    }

    #[test]
    fn timing_part() {
        let d = Stats {
            read_ops: 1000,
            read_ns: 2_000_000_000,
            ssd_reads: 1000,
            ssd_read_ns: 1_500_000_000,
            ..Stats::default()
        };
        let t = TargetStats { commands: 1000, command_ns: 8_000_000_000, queued_ns: 6_000_000_000 };
        let s = activity(&d, 0, &t, 0.25);
        assert!(
            s.contains(
                "timing: reads avg 2.000 ms (8.0 in flight; SSD 1.500 ms per request x1000, NAS - per request x0)"
            ),
            "{s}"
        );
        assert!(
            s.contains("target: 1000 commands, avg 8.000 ms (6.000 ms waiting for a worker), 32.0 in flight"),
            "{s}"
        );
        assert!(!activity(&Stats::default(), 0, &TargetStats::default(), 1.0).contains("timing"));
    }
}
