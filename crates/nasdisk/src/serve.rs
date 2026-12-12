//! `nasdisk serve`: attaches the NAS volume and the cache, and serves the
//! virtual disk over iSCSI on the loopback address until stopped. The
//! Windows service runs the same code with a [`Host`] that logs the drive
//! in and out and reports to the Service Control Manager.

use crate::admin::{fmt_size, open_cache, parse_args};
use crate::config::{read_chap_secret, Config, Frontend, NasSource};
use crate::device::EngineDevice;
use crate::lock;
use crate::nas::nas_device;
use crate::shutdown::{self, Reason};
use crate::status::{self, State, StatusFile};
use iscsi_target::chap::ChapCredentials;
use iscsi_target::{error, info, logging, warn, Target, TargetConfig, TargetStats};
use nasdisk_engine::{Engine, LinkState, LinkStatus, NasDevice, Options, Stats};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What runs around the served disk: a console, or the Windows service.
/// Every method has a default that does nothing, which is a console
/// `serve` without `--login`.
pub(crate) trait Host {
    /// Whether a NAS volume that cannot be opened yet is waited for (the
    /// service) rather than an error.
    fn waits_for_nas(&self) -> bool {
        false
    }
    /// Called about every second while waiting, with why the volume is not
    /// open yet, and whether the wait is still `normal` (see
    /// [`NAS_WAIT_NORMAL`]). The service logs in to the NAS from here, and
    /// returns what stands in the way of that login, if anything.
    fn waiting_for_nas(&mut self, _cfg: &Config, _why: &str, _normal: bool) -> Option<String> {
        None
    }
    /// The state changed (the service tells the Service Control Manager).
    fn state(&mut self, _state: State) {}
    /// The disk is served: log the drive in, if this host does.
    fn serving(&mut self, _cx: &Cx) {}
    /// About every 250 ms while serving.
    fn tick(&mut self, _cx: &Cx) {}
    /// What the status file says about the drive.
    fn drive(&self) -> String {
        "-".into()
    }
    /// A stop or detach was asked for: log the drive out without forcing
    /// anything. An error says what holds the drive.
    fn release_drive(&mut self, _cx: &Cx) -> Result<(), String> {
        Ok(())
    }
    /// Windows is shutting down: flush, dismount and log the drive out,
    /// forcing it.
    fn shutdown_drive(&mut self, _cx: &Cx) {}
    /// A stop or detach was refused (`why` names what holds the drive):
    /// log it (the service also writes an event).
    fn refused(&mut self, reason: Reason, why: &str) {
        warn!("{} refused: {why}", if reason == Reason::Detach { "detach" } else { "stop" });
    }
    /// The volume was released after a detach.
    fn detached(&mut self) {}
}

/// What a host gets to see of the served disk.
pub(crate) struct Cx<'a> {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub cfg: &'a Config,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub engine: &'a Arc<Engine>,
    /// The served disk's SCSI serial number.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub serial: &'a str,
}

/// A console `serve`: logs the drive in and out only with `--login`.
struct Console {
    #[cfg(windows)]
    drive: Option<crate::drive::Drive>,
}

impl Host for Console {
    #[cfg(windows)]
    fn serving(&mut self, cx: &Cx) {
        if let Some(d) = &mut self.drive {
            d.log_in(cx);
        }
    }
    #[cfg(windows)]
    fn tick(&mut self, cx: &Cx) {
        if let Some(d) = &mut self.drive {
            d.tick(cx);
        }
    }
    #[cfg(windows)]
    fn drive(&self) -> String {
        self.drive.as_ref().map_or_else(|| "-".into(), |d| d.describe())
    }
    #[cfg(windows)]
    fn release_drive(&mut self, cx: &Cx) -> Result<(), String> {
        match &mut self.drive {
            Some(d) => d.log_out(cx),
            None => Ok(()),
        }
    }
}

pub fn serve(args: &[String]) -> Result<(), String> {
    let mut level = logging::INFO;
    let mut login = false;
    let cfg = parse_args(args, |a, _| {
        match a {
            "-v" | "--verbose" => level = (level + 1).min(logging::TRACE),
            "-vv" => level = logging::TRACE,
            "-q" | "--quiet" => level = logging::WARN,
            "--login" => login = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    if login && !cfg!(windows) {
        return Err("--login works on Windows only".into());
    }
    logging::set_level(level);
    logging::set_sink(Box::new(|level, line| {
        eprintln!("{line}");
        if level <= logging::WARN {
            status::note_problem(line);
        }
    }));
    nasdisk_engine::set_warning_sink(|m| warn!("{}", m));
    // Before any thread starts: the flag is inherited, not shared.
    #[cfg(target_os = "linux")]
    if cfg.frontend == Frontend::Nbd {
        crate::nbd::harden();
    }
    shutdown::install(shutdown::Mode::Console);
    #[cfg(windows)]
    shutdown::listen_for_stop(&cfg.name)?;
    #[cfg(windows)]
    let mut host = Console { drive: login.then(|| crate::drive::Drive::new(&cfg)).transpose()? };
    #[cfg(not(windows))]
    let mut host = Console {};
    run(&cfg, &mut host)
}

/// Attaches the volume and serves it until a stop, with `host` around it,
/// keeping the status file up to date throughout.
pub(crate) fn run(cfg: &Config, host: &mut dyn Host) -> Result<(), String> {
    let mut status = StatusFile::new(cfg);
    host.state(State::Starting);
    info!("nasdisk {} starting with {}", env!("CARGO_PKG_VERSION"), cfg.file.display());
    let tuning = crate::tuning::apply(cfg);
    let result = attach_and_serve(cfg, host, &mut status);
    drop(tuning);
    // Failed before the volume and cache were locked.
    if status.state() != State::Stopped {
        finish(&mut status, &result);
    }
    host.state(State::Stopped);
    shutdown::finished();
    result
}

/// Writes how the serve ended to the status file.
fn finish(status: &mut StatusFile, result: &Result<(), String>) {
    if let Err(e) = result {
        status.set_error(e);
    }
    status.set_state(State::Stopped, None);
}

/// The opened NAS volume and its description.
type NasVolume = (Arc<dyn NasDevice>, String);

/// How long a wait for the NAS volume is normal: at boot the service logs
/// in to the NAS itself, while the network may still be coming up. Until
/// then the wait is logged as information, after it as a warning.
const NAS_WAIT_NORMAL: Duration = Duration::from_secs(60);

/// What to log about the wait for the NAS volume, after waiting `waited`
/// so far.
#[derive(Debug, PartialEq, Eq)]
enum WaitNote {
    Nothing,
    Info,
    Warn,
    /// The wait has stopped being normal: one warning that says so.
    StillWaiting,
}

fn wait_note(waited: Duration, reason_changed: bool, warned: bool) -> WaitNote {
    if waited >= NAS_WAIT_NORMAL && !warned {
        WaitNote::StillWaiting
    } else if !reason_changed {
        WaitNote::Nothing
    } else if warned {
        WaitNote::Warn
    } else {
        WaitNote::Info
    }
}

/// Opens the NAS volume, waiting for it if the host does (logging the
/// reason each time it changes, as information for the first minute and
/// as a warning after it). `None` if a stop came first. A detach cannot be
/// done without the NAS, so it is refused meanwhile.
fn open_nas_volume(
    cfg: &Config,
    isid_seed: Option<&[u8]>,
    host: &mut dyn Host,
    status: &mut StatusFile,
) -> Result<Option<NasVolume>, String> {
    let mut last = String::new();
    let mut since: Option<Instant> = None;
    let mut warned = false;
    loop {
        match nas_device(cfg, isid_seed) {
            Ok(x) => {
                if let Some(t) = since {
                    info!("the NAS volume is there, after waiting {} s", t.elapsed().as_secs());
                }
                return Ok(Some(x));
            }
            Err(e) if host.waits_for_nas() => {
                let waited = since.get_or_insert_with(Instant::now).elapsed();
                let note = wait_note(waited, e != last, warned);
                match note {
                    WaitNote::Info => info!("waiting for the NAS volume: {e}"),
                    WaitNote::Warn => warn!("waiting for the NAS volume: {e}"),
                    WaitNote::Nothing | WaitNote::StillWaiting => {}
                }
                last = e.clone();
                if status.state() != State::WaitingForNas {
                    status.set_state(State::WaitingForNas, None);
                    host.state(State::WaitingForNas);
                }
                let login = host.waiting_for_nas(cfg, &e, waited < NAS_WAIT_NORMAL);
                if note == WaitNote::StillWaiting {
                    warned = true;
                    warn!(
                        "still waiting for the NAS volume after {} s: {e}{}",
                        waited.as_secs(),
                        login.map(|l| format!("; {l}")).unwrap_or_default()
                    );
                }
                shutdown::sleep(Duration::from_secs(1));
                match shutdown::reason() {
                    Some(Reason::Detach) => {
                        let why = format!(
                            "the NAS volume is not there yet, and the log can only be written back to it ({e})"
                        );
                        status.stop_refused(&why);
                        status.set_state(State::WaitingForNas, None);
                        host.refused(Reason::Detach, &why);
                        shutdown::clear(Reason::Detach);
                    }
                    Some(_) => {
                        info!("stopped while waiting for the NAS volume");
                        return Ok(None);
                    }
                    None => {}
                }
            }
            Err(e) => return Err(e),
        }
    }
}

fn attach_and_serve(cfg: &Config, host: &mut dyn Host, status: &mut StatusFile) -> Result<(), String> {
    let chap = match (&cfg.chap_secret_file, cfg.frontend) {
        (_, Frontend::Nbd | Frontend::Nfs) => None,
        (Some(p), Frontend::Iscsi) => {
            Some(ChapCredentials { user: cfg.chap_user.clone(), secret: read_chap_secret(p)? })
        }
        (None, Frontend::Iscsi) => {
            warn!("no chap_secret_file is set: logins to the disk need no password");
            None
        }
    };
    let _locks = (lock::lock_nas(cfg)?, lock::lock_cache(cfg)?);
    let result = attach_locked(cfg, chap, host, status);
    // While the locks are held: a stop or detach command that finds the
    // cache free reads how this serve ended.
    finish(status, &result);
    result
}

fn attach_locked(
    cfg: &Config,
    chap: Option<ChapCredentials>,
    host: &mut dyn Host,
    status: &mut StatusFile,
) -> Result<(), String> {
    let ssd = open_cache(cfg)?;
    // The cache's ID, for the ISID of nasdisk's own NAS logins.
    let cache_id = nasdisk_engine::format::read_superblock(&*ssd).ok().map(|sb| sb.cache_uuid.0);
    let Some((nas, desc)) = open_nas_volume(cfg, cache_id.as_ref().map(|c| &c[..]), host, status)? else {
        return Ok(());
    };
    info!("NAS volume: {}", desc);
    match nas.connection() {
        Some(c) => info!("NAS login: {c}"),
        None if matches!(cfg.nas, NasSource::Serial(_)) => warn!(
            "cannot find the NAS disk's iSCSI session: a NAS restart that the initiator rides out will not be \
             noticed"
        ),
        None => {}
    }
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
    let result = serve_disk(cfg, &engine, chap, host, status);
    let closed = engine.close();
    let total = engine.stats();
    let detaching = matches!(result, Ok((_, true)));
    let target_total = result.as_ref().map_or(TargetStats::default(), |t| t.0);
    let result = result.map(|_| ());
    let link = engine.link_status();
    info!(
        "totals: {}{}; NAS login checks {} (avg {})",
        activity(&total, total.index.evictions, &target_total, started.elapsed().as_secs_f64()),
        link_note(&link, 0),
        link.connection_checks,
        ms_each(link.connection_check_time.as_nanos() as u64, link.connection_checks)
    );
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
            } else if detaching {
                info!("detached: everything is on the NAS, and the volume is released");
                status.set_detached();
                host.detached();
            }
            Ok(())
        }
    }
}

/// What serves the disk to this computer's programs.
enum Served {
    /// The iSCSI target on the loopback address, with its accepting thread
    /// and the flag that ends it.
    Iscsi { target: Arc<Target>, server: std::thread::JoinHandle<std::io::Result<()>>, stop: Arc<AtomicBool> },
    /// /dev/nbdN.
    #[cfg(target_os = "linux")]
    Nbd(crate::nbd::Nbd),
    /// /dev/diskN, a disk image on serve's NFS export.
    #[cfg(target_os = "macos")]
    Nfs(crate::nfs::Nfs),
}

impl Served {
    fn start(
        cfg: &Config,
        engine: &Arc<Engine>,
        chap: Option<ChapCredentials>,
        serial: &str,
    ) -> Result<Served, String> {
        match cfg.frontend {
            Frontend::Iscsi => {
                let mut tc = TargetConfig::new(cfg.iqn.clone(), serial.to_string());
                tc.alias = Some(format!("nasdisk {}", cfg.name));
                tc.workers = cfg.workers;
                tc.chap = chap;
                tc.allowed_peer_pids = cfg.allowed_pids.clone();
                tc.allowed_peer_services = cfg.allowed_services.clone();
                tc.quick_ack = cfg.tcp_quick_ack;
                tc.send_buffer = cfg.tcp_send_buffer;
                tc.send_each = cfg.tcp_send_each;
                tc.idle_ping = (cfg.tcp_idle_ping_us > 0).then(|| Duration::from_micros(cfg.tcp_idle_ping_us.into()));
                tc.coalesce = (cfg.tcp_coalesce_us > 0).then(|| Duration::from_micros(cfg.tcp_coalesce_us.into()));
                tc.send_gap = (cfg.tcp_send_gap_us > 0).then(|| Duration::from_micros(cfg.tcp_send_gap_us.into()));
                tc.in_order = cfg.tcp_in_order;
                tc.send_chunk = cfg.tcp_send_chunk;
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
                Ok(Served::Iscsi { target, server, stop })
            }
            #[cfg(target_os = "linux")]
            Frontend::Nbd => {
                let nbd = crate::nbd::Nbd::attach(engine.clone(), &cfg.name, cfg.workers)?;
                info!("serving the disk as {} (backend {})", nbd.device(), nbd.backend());
                Ok(Served::Nbd(nbd))
            }
            #[cfg(not(target_os = "linux"))]
            Frontend::Nbd => Err("frontend nbd works on Linux only".into()),
            #[cfg(target_os = "macos")]
            Frontend::Nfs => {
                let nfs = crate::nfs::Nfs::attach(engine.clone(), cfg)?;
                info!("serving the disk as {}", nfs.device());
                Ok(Served::Nfs(nfs))
            }
            #[cfg(not(target_os = "macos"))]
            Frontend::Nfs => Err("frontend nfs works on macOS only".into()),
        }
    }

    fn stats(&self) -> TargetStats {
        match self {
            Served::Iscsi { target, .. } => target.stats(),
            #[cfg(target_os = "linux")]
            Served::Nbd(n) => n.stats(),
            #[cfg(target_os = "macos")]
            Served::Nfs(n) => n.stats(),
        }
    }

    /// Where the iSCSI connections' time went; none for NBD and NFS.
    fn wire_stats(&self) -> Option<iscsi_target::wire::WireStats> {
        match self {
            Served::Iscsi { target, .. } => Some(target.wire_stats()),
            #[cfg(target_os = "linux")]
            Served::Nbd(_) => None,
            #[cfg(target_os = "macos")]
            Served::Nfs(_) => None,
        }
    }

    /// What the TCP stack reports about each iSCSI connection (Windows).
    fn tcp_report(&self) -> Vec<String> {
        match self {
            Served::Iscsi { target, .. } => target.tcp_report(),
            #[cfg(target_os = "linux")]
            Served::Nbd(_) => Vec::new(),
            #[cfg(target_os = "macos")]
            Served::Nfs(_) => Vec::new(),
        }
    }

    /// Why serving ended by itself (the listener failed, or the device went
    /// away), if it did.
    fn ended(&self) -> Option<String> {
        match self {
            Served::Iscsi { server, .. } => server.is_finished().then(|| "the listener stopped".to_string()),
            #[cfg(target_os = "linux")]
            Served::Nbd(n) => n.lost().map(|why| format!("{} went away: {why}", n.device())),
            #[cfg(target_os = "macos")]
            Served::Nfs(n) => n.lost(),
        }
    }

    /// Takes the disk away from this computer's programs before a stop or
    /// detach; refused (saying why) while they use it. The iSCSI target has
    /// nothing to do here: the host logs the initiator out.
    fn release(&mut self) -> Result<(), String> {
        match self {
            Served::Iscsi { .. } => Ok(()),
            #[cfg(target_os = "linux")]
            Served::Nbd(n) => n.release(),
            #[cfg(target_os = "macos")]
            Served::Nfs(n) => n.release(),
        }
    }

    /// The system is shutting down: whatever still uses the disk, push what
    /// it has written to the cache, then take the disk away. (On Windows the
    /// host dismounts the drive and logs it out.)
    fn shutdown(&mut self) {
        match self {
            Served::Iscsi { .. } => {}
            #[cfg(target_os = "linux")]
            Served::Nbd(n) => n.shutdown(),
            #[cfg(target_os = "macos")]
            Served::Nfs(n) => n.shutdown(),
        }
    }

    /// What the status file says about the drive, when the host says
    /// nothing.
    fn drive(&self) -> Option<String> {
        match self {
            Served::Iscsi { .. } => None,
            #[cfg(target_os = "linux")]
            Served::Nbd(n) => Some(n.describe()),
            #[cfg(target_os = "macos")]
            Served::Nfs(n) => Some(n.describe()),
        }
    }

    /// Stops serving; returns the final counters, or why the listener failed.
    fn close(self, cfg: &Config) -> Result<TargetStats, String> {
        match self {
            Served::Iscsi { target, server, stop } => {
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
                        "closing {} open connection(s); log the initiator out before stopping \
                         (Disconnect-IscsiTarget), or Windows may report failed writes",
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
            #[cfg(target_os = "linux")]
            Served::Nbd(n) => {
                info!("stopping");
                Ok(n.stop())
            }
            #[cfg(target_os = "macos")]
            Served::Nfs(n) => {
                info!("stopping");
                Ok(n.stop())
            }
        }
    }
}

/// Serves the disk until a stop is requested or serving ends by itself;
/// returns the frontend's final counters, and whether the serve ended in a
/// finished detach.
fn serve_disk(
    cfg: &Config,
    engine: &Arc<Engine>,
    chap: Option<ChapCredentials>,
    host: &mut dyn Host,
    status: &mut StatusFile,
) -> Result<(TargetStats, bool), String> {
    let uuid: String = engine.image().image_uuid.to_string().chars().filter(|c| *c != '-').collect();
    let serial = format!("NASDISK{}", uuid[..16].to_ascii_uppercase());
    let mut served = Served::start(cfg, engine, chap, &serial)?;

    let cx = Cx { cfg, engine, serial: &serial };
    status.set_state(State::Serving, Some((&engine.stats(), &engine.link_status())));
    host.state(State::Serving);
    host.serving(&cx);
    let drive = |host: &dyn Host, served: &Served| {
        let d = host.drive();
        match served.drive() {
            Some(s) if d == "-" => s,
            _ => d,
        }
    };

    let interval = Duration::from_secs(cfg.stats_interval);
    let (mut last, mut last_target, mut last_at) = (engine.stats(), served.stats(), Instant::now());
    let mut last_wire = served.wire_stats();
    let mut last_outages = 0;
    let mut next = last_at + interval;
    let mut detaching = false;
    let mut finished_detach = false;
    loop {
        if let Some(why) = served.ended() {
            warn!("{why}; stopping");
            break;
        }
        if let Some(reason) = shutdown::reason() {
            if reason == Reason::Shutdown {
                info!("the system is shutting down: releasing the drive, whatever holds it");
                status.set_state(State::Stopping, None);
                host.state(State::Stopping);
                host.shutdown_drive(&cx);
                served.shutdown();
                status.set_drive(&drive(host, &served));
                break;
            }
            if reason == Reason::Restart {
                info!("restarting in place: the drive stays attached for the next serve to take back");
                status.set_state(State::Stopping, None);
                host.state(State::Stopping);
                break;
            }
            let released = if detaching { Ok(()) } else { served.release().and_then(|()| host.release_drive(&cx)) };
            status.set_drive(&drive(host, &served));
            match released {
                Ok(()) if reason == Reason::Stop => {
                    status.set_state(State::Stopping, None);
                    host.state(State::Stopping);
                    break;
                }
                Ok(()) => {
                    shutdown::clear(Reason::Detach);
                    if !detaching {
                        detaching = true;
                        info!(
                            "detaching: the drive is logged out; writing back the {} left in the log, then releasing \
                             the volume",
                            fmt_size(engine.stats().log.used)
                        );
                        status.set_state(State::Detaching, Some((&engine.stats(), &engine.link_status())));
                        host.state(State::Detaching);
                    }
                }
                Err(why) => {
                    status.stop_refused(&why);
                    host.refused(reason, &why);
                    shutdown::clear(reason);
                }
            }
        }
        if detaching && engine.stats().log.used == 0 {
            finished_detach = true;
            break;
        }
        shutdown::sleep(Duration::from_millis(250));
        host.tick(&cx);
        status.set_drive(&drive(host, &served));
        let at = Instant::now();
        let (now, link) = (engine.stats(), engine.link_status());
        status.tick(&now, &link);
        if !interval.is_zero() && at >= next {
            let now_target = served.stats();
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
            // Where the loopback connection's time went (iSCSI).
            let now_wire = served.wire_stats();
            let tcp = served.tcp_report();
            if let (Some(now_w), Some(last_w)) = (&now_wire, &last_wire) {
                let dw = now_w.since(last_w);
                if dw.scsi_pdus > 0 {
                    let mut line = dw.describe();
                    for t in &tcp {
                        line += "; ";
                        line += t;
                    }
                    info!("last {} s connection: {}", interval.as_secs(), line);
                }
            }
            last_wire = now_wire;
            last_outages = link.outages;
            (last, last_target, last_at) = (now, now_target, at);
            // Skip intervals missed while the machine slept.
            while next <= at {
                next += interval;
            }
        }
    }
    let stats = served.close(cfg)?;
    Ok((stats, finished_detach))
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
        // Reads have workers of their own: a wait here means that many
        // reads at once, not writes in their way.
        if t.reads > 0 {
            s += &format!(", reads {} waiting for a worker", ms_each(t.read_queued_ns, t.reads));
        }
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
            "; log {} of {} used ({} unsent, {} unverified, {} dirty), {} records, cache flushes {} (avg {}), waits \
             for space {}, for order {}; written back {} in {} writes ({} batches, {} trims, {} partial-sector reads), \
             NAS flushes {} ({} for overlaps)",
            mib(d.log.used),
            mib(d.log.size),
            mib(d.log.unsent),
            mib(d.log.unverified),
            mib(d.log.dirty_bytes),
            d.log_records,
            d.log_flushes,
            ms_each(d.log_flush_ns, d.log_flushes),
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

/// `nasdisk stop`: stops the service if it runs, else asks a console
/// `serve` to stop; waits until it has saved the cache map and exited.
/// Fails, saying why, when the drive is in use.
pub fn stop(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    #[cfg(windows)]
    {
        if let Some(r) = crate::service::stop_service(&cfg)? {
            return r;
        }
        let asked = status::unix_ms(std::time::SystemTime::now());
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
                    let refused = status::read_status(&cfg.status_path).ok().and_then(|st| {
                        let at: u64 = st.get("stop_refused_unix_ms")?.parse().ok()?;
                        (at >= asked).then(|| st.get("stop_refused").cloned().unwrap_or_default())
                    });
                    if let Some(why) = refused {
                        return Err(format!("serve refused to stop: {why}. Close it and stop again."));
                    }
                    std::thread::sleep(Duration::from_millis(100))
                }
                Err(e) => return Err(format!("serve was asked to stop, but: {e}")),
            }
        }
    }
    #[cfg(unix)]
    {
        if stop_and_wait(&cfg)? {
            println!("Stopped.");
        } else {
            println!("nasdisk serve for {:?} is not running.", cfg.name);
        }
        Ok(())
    }
}

/// Asks the serve of this configuration (console or service) to stop and
/// waits until it has; false if none was running. Fails, saying why, when
/// the drive is in use.
#[cfg(unix)]
pub(crate) fn stop_and_wait(cfg: &Config) -> Result<bool, String> {
    let asked = status::unix_ms(std::time::SystemTime::now());
    if !shutdown::signal_serve(cfg, Reason::Stop)? {
        return Ok(false);
    }
    // serve holds the cache lock until it exits.
    let t = Instant::now();
    loop {
        if lock::lock_cache(cfg).is_ok() {
            return Ok(true);
        }
        if let Some(why) = refusal(cfg, asked) {
            return Err(format!("serve refused to stop: {why}"));
        }
        if t.elapsed() > Duration::from_secs(120) {
            return Err("serve was asked to stop two minutes ago and is still running; see nasdisk status".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Why a stop or detach asked for at `asked` (unix ms) was refused, if the
/// status file says it was.
#[cfg(unix)]
fn refusal(cfg: &Config, asked: u64) -> Option<String> {
    let st = status::read_status(&cfg.status_path).ok()?;
    let at: u64 = st.get("stop_refused_unix_ms")?.parse().ok()?;
    (at >= asked).then(|| st.get("stop_refused").cloned().unwrap_or_default())
}

/// `nasdisk detach` for a console serve (Linux, macOS): takes the drive
/// away, writes everything back, releases the volume and stops, then says
/// how it went. Refused while the drive is in use.
#[cfg(unix)]
pub fn detach(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    let asked = status::unix_ms(std::time::SystemTime::now());
    if !shutdown::signal_serve(&cfg, Reason::Detach)? {
        return Err(format!("nasdisk serve for {:?} is not running", cfg.name));
    }
    println!("Asked serve to detach...");
    let t = Instant::now();
    let mut last_print = Instant::now() - Duration::from_secs(10);
    loop {
        if lock::lock_cache(&cfg).is_ok() {
            // serve wrote how it ended before it let go of the cache.
            let st = status::read_status(&cfg.status_path).unwrap_or_default();
            let detached = st.get("detached_unix_ms").and_then(|v| v.parse::<u64>().ok()).is_some_and(|at| at >= asked);
            return match st.get("error") {
                Some(e) => Err(format!("serve stopped with an error: {e}")),
                None if !detached => Err("serve stopped before everything was written back (another stop came \
                                          first?); the rest is written back when it starts again"
                    .into()),
                None => {
                    println!("Detached: everything is on the NAS, and the volume is released.");
                    Ok(())
                }
            };
        }
        if let Some(why) = refusal(&cfg, asked) {
            return Err(format!("serve refused to detach: {why}"));
        }
        let st = status::read_status(&cfg.status_path).unwrap_or_default();
        if st.get("state").map(String::as_str) == Some("detaching") && last_print.elapsed() >= Duration::from_secs(5) {
            println!(
                "  {} left to write back; NAS {}",
                st.get("detach_left").map_or("?", |s| s),
                st.get("nas").map_or("?", |s| s)
            );
            last_print = Instant::now();
        }
        if t.elapsed() > Duration::from_secs(3600) {
            return Err("serve has been detaching for an hour; see nasdisk status".into());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nas_wait_is_information_for_a_minute() {
        let s = Duration::from_secs;
        // At boot: the first reason and its changes are information.
        assert_eq!(wait_note(s(0), true, false), WaitNote::Info);
        assert_eq!(wait_note(s(5), false, false), WaitNote::Nothing);
        assert_eq!(wait_note(s(59), true, false), WaitNote::Info);
        // After a minute, one warning that says so, whether or not the
        // reason changed then; after it, each change is a warning.
        assert_eq!(wait_note(s(60), false, false), WaitNote::StillWaiting);
        assert_eq!(wait_note(s(60), true, false), WaitNote::StillWaiting);
        assert_eq!(wait_note(s(61), false, true), WaitNote::Nothing);
        assert_eq!(wait_note(s(3600), true, true), WaitNote::Warn);
    }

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
        let t = TargetStats {
            commands: 1000,
            command_ns: 8_000_000_000,
            queued_ns: 6_000_000_000,
            reads: 400,
            read_queued_ns: 20_000_000,
        };
        let s = activity(&d, 0, &t, 0.25);
        assert!(
            s.contains(
                "timing: reads avg 2.000 ms (8.0 in flight; SSD 1.500 ms per request x1000, NAS - per request x0)"
            ),
            "{s}"
        );
        assert!(
            s.contains(
                "target: 1000 commands, avg 8.000 ms (6.000 ms waiting for a worker), 32.0 in flight, \
                 reads 0.050 ms waiting for a worker"
            ),
            "{s}"
        );
        let t = TargetStats { reads: 0, read_queued_ns: 0, ..t };
        assert!(activity(&d, 0, &t, 0.25).ends_with("32.0 in flight"), "no reads, no read part");
        assert!(!activity(&Stats::default(), 0, &TargetStats::default(), 1.0).contains("timing"));
    }
}
