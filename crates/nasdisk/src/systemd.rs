//! The Linux service, under systemd: `nasdisk service install`,
//! `uninstall`, `start` and `restart`, and the entry point the unit runs
//! (`nasdisk service-run`). See docs/linux.md, "Run it as a service".
//!
//! The unit starts the drive at boot without holding the boot up while the
//! NAS is away; restarts it after a crash (the next serve takes the device
//! back, so a mount survives); refuses a plain `systemctl stop`, so that
//! nobody pulls the drive by accident (`nasdisk stop` asks the drive and is
//! refused while it is in use); and is stopped by the system at shutdown,
//! after the mount unit that `--mount` adds has unmounted the drive. If
//! something still holds the drive then, serve syncs its file systems
//! through itself and detaches it (SIGTERM means a shutdown here). A udev
//! rule names the drive's device /dev/nasdisk/NAME.

use crate::admin::parse_args;
use crate::config::{Config, Frontend};
use crate::drives::{config_arg, split_systemd, Installed};
use crate::rootfiles::{check_root_only, install_program, must_be_root, write_atomic};
use crate::serve::{self, Cx, Host};
use crate::shutdown::{self, Mode, Reason};
use crate::status::{self, read_status, State};
use crate::value;
use iscsi_target::{info, logging, warn};
use std::collections::HashMap;
use std::fs;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

/// Where `service install` puts the program the unit runs.
const BIN: &str = "/usr/local/bin/nasdisk";
const UNIT_DIR: &str = "/etc/systemd/system";
const RULES_DIR: &str = "/etc/udev/rules.d";
/// The first line of every file `service install` writes.
const MARK: &str = "# Written by `nasdisk service install`; `nasdisk service uninstall` removes it.";
/// The exit status of a restart in place; the unit restarts on it.
pub(crate) const RESTART_STATUS: i32 = 75;
/// How long `service start` and `restart` wait for the drive.
const START_WAIT: Duration = Duration::from_secs(120);

pub(crate) fn unit_name(cfg: &Config) -> String {
    format!("nasdisk-{}.service", cfg.name)
}

fn rule_path(cfg: &Config) -> PathBuf {
    Path::new(RULES_DIR).join(format!("61-nasdisk-{}.rules", cfg.name))
}

/// The device's name for the drive, from the udev rule.
pub(crate) fn device_link(cfg: &Config) -> String {
    format!("/dev/nasdisk/{}", cfg.name)
}

/// systemd's name for an absolute, normalized path (`systemd-escape
/// --path`); None for any other path.
fn escape_path(at: &Path) -> Option<String> {
    let s = at.to_str()?;
    if !s.starts_with('/') || s == "/" || s.split('/').skip(1).any(|c| c.is_empty() || c == "." || c == "..") {
        return None;
    }
    let mut out = String::new();
    for (i, b) in s[1..].bytes().enumerate() {
        match b {
            b'/' => out.push('-'),
            b'.' if i == 0 => out.push_str("\\x2e"),
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b':' | b'_' | b'.' => out.push(b as char),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    Some(out)
}

/// The name of the mount unit for the mount point `at`.
fn mount_unit_name(at: &Path) -> Result<String, String> {
    escape_path(at).map(|n| n + ".mount").ok_or_else(|| {
        format!("{}: the mount point must be an absolute path, other than /, without . or ..", at.display())
    })
}

/// The drop-in that lets a mount wait for the drive's device as long as
/// the service waits for the NAS.
fn device_dropin_path(cfg: &Config) -> Result<PathBuf, String> {
    let unit = escape_path(Path::new(&device_link(cfg)))
        .ok_or_else(|| format!("{:?} cannot name a device; give the drive another name", cfg.name))?;
    Ok(Path::new(UNIT_DIR).join(format!("{unit}.device.d")).join("nasdisk.conf"))
}

fn device_dropin() -> String {
    format!(
        "{MARK}
[Unit]
# The drive's device appears once the service serves it, which may be long
# after boot while the NAS is away. A mount of it waits as long as that
# takes, instead of failing after systemd's usual 90 s.
JobRunningTimeoutSec=infinity
"
    )
}

/// A path for a unit file line: quoted, with systemd's specifiers (%)
/// escaped.
fn quoted(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
    format!("\"{s}\"")
}

fn service_unit(cfg: &Config, exe: &Path, conf: &Path) -> String {
    format!(
        "{MARK}
[Unit]
Description=nasdisk drive {name}
Documentation=https://github.com/ZaidQureshi/nasdisk/blob/main/docs/linux.md
# A wait for the NAS must not hold up the boot: no ordering against the
# boot targets, which the default dependencies would add.
DefaultDependencies=no
Requires=sysinit.target
After=sysinit.target network-online.target
Wants=network-online.target
Conflicts=shutdown.target
Before=shutdown.target
# `nasdisk stop -c FILE` stops the drive, and is refused while it is in
# use. A plain `systemctl stop` is refused; the system still stops the
# drive at shutdown.
RefuseManualStop=yes
StartLimitIntervalSec=120
StartLimitBurst=10

[Service]
Type=notify
NotifyAccess=main
ExecStart={exe} service-run -c {conf}
Restart=on-failure
RestartSec=2
# `nasdisk service restart` exits with this status: a new serve takes the
# device back.
RestartForceExitStatus={RESTART_STATUS}
TimeoutStartSec=infinity
TimeoutStopSec=60
WatchdogSec=60
OOMScoreAdjust=-1000
LimitMEMLOCK=infinity

[Install]
WantedBy=multi-user.target
",
        name = cfg.name,
        exe = quoted(exe),
        conf = quoted(conf),
    )
}

fn mount_unit(cfg: &Config, at: &Path, options: &str) -> String {
    let unit = unit_name(cfg);
    format!(
        "{MARK}
[Unit]
Description=nasdisk drive {name} at {at}
Documentation=https://github.com/ZaidQureshi/nasdisk/blob/main/docs/linux.md
# Mounted once the drive serves, and never holding up the boot. Wants=,
# not Requires=: systemd would unmount and mount again at every automatic
# restart of a unit this one requires, and a restart of the drive's
# service (after a crash, or in place) leaves the mount as it is.
DefaultDependencies=no
Wants={unit}
After={unit}
Conflicts=umount.target
Before=umount.target

[Mount]
What={what}
Where={at}
Options={options}

[Install]
WantedBy=multi-user.target
",
        name = cfg.name,
        at = at.display(),
        what = device_link(cfg),
    )
}

/// /dev/nasdisk/NAME for the NBD device whose backend is this drive's.
fn udev_rule(cfg: &Config) -> String {
    format!(
        "{MARK}
SUBSYSTEM==\"block\", KERNEL==\"nbd*\", ENV{{DEVTYPE}}==\"disk\", ACTION!=\"remove\", \
ATTR{{backend}}==\"nasdisk:{name}:*\", SYMLINK+=\"nasdisk/{name}\"
",
        name = cfg.name
    )
}

pub fn command(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("install") => install(&args[1..]),
        Some("uninstall") => uninstall(&args[1..]),
        Some("start") => start(&args[1..]),
        Some("restart") => restart(&args[1..]),
        _ => Err("service needs install, uninstall, start or restart".into()),
    }
}

fn must_have_systemd() -> Result<(), String> {
    if !Path::new("/run/systemd/system").is_dir() {
        return Err("this system does not run systemd; run nasdisk serve instead (docs/linux.md)".into());
    }
    Ok(())
}

fn run_tool(tool: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(tool).args(args).output().map_err(|e| format!("cannot run {tool}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{tool} {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(())
}

fn unit_state(unit: &str) -> String {
    Command::new("systemctl")
        .args(["is-active", unit])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// `systemctl show` for several units: each unit's properties by its Id.
fn parse_show(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut out = HashMap::new();
    for block in text.split("\n\n") {
        let props: HashMap<String, String> =
            block.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        if let Some(id) = props.get("Id").cloned() {
            out.insert(id, props);
        }
    }
    out
}

/// The service's state as `nasdisk drives` names it.
fn drive_state(active: Option<&str>) -> &'static str {
    match active {
        Some("active" | "reloading") => "running",
        Some("inactive") => "stopped",
        Some("activating") => "starting",
        Some("deactivating") => "stopping",
        Some("failed") => "failed",
        _ => "unknown",
    }
}

/// The drives installed as systemd units, for `nasdisk drives`. Needs no
/// root.
pub(crate) fn installed() -> Result<Vec<Installed>, String> {
    let Ok(dir) = fs::read_dir(UNIT_DIR) else { return Ok(Vec::new()) };
    let mut units: Vec<(String, String, Option<PathBuf>)> = dir
        .flatten()
        .filter_map(|e| {
            let unit = e.file_name().to_string_lossy().into_owned();
            let name = unit.strip_prefix("nasdisk-")?.strip_suffix(".service")?.to_string();
            let text = fs::read_to_string(e.path()).ok()?;
            if !text.starts_with(MARK) {
                return None;
            }
            let config =
                text.lines().find_map(|l| l.strip_prefix("ExecStart=")).and_then(|c| config_arg(&split_systemd(c)));
            Some((name, unit, config))
        })
        .collect();
    if units.is_empty() {
        return Ok(Vec::new());
    }
    units.sort();
    // One systemctl for all of them.
    let shown = Command::new("systemctl")
        .args(["show", "--property=Id,ActiveState,UnitFileState,MainPID"])
        .args(units.iter().map(|u| &u.1))
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let props = parse_show(&shown);
    Ok(units
        .into_iter()
        .map(|(name, unit, config)| {
            let p = props.get(&unit);
            let get = |k: &str| p.and_then(|p| p.get(k)).map(String::as_str);
            Installed {
                name,
                state: drive_state(get("ActiveState")),
                pid: get("MainPID").and_then(|v| v.parse().ok()).filter(|&p| p != 0),
                at_boot: get("UnitFileState").map(|s| s == "enabled"),
                config,
                service: unit,
            }
        })
        .collect())
}

/// Whether systemd has a job queued or running for the unit.
fn has_job(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["show", "-p", "Job", "--value", unit])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u32>().is_ok_and(|j| j > 0))
        .unwrap_or(false)
}

/// The mount units `service install` wrote for the unit `unit`.
fn our_mount_units(unit: &str) -> Vec<String> {
    let Ok(dir) = fs::read_dir(UNIT_DIR) else { return Vec::new() };
    let mut out: Vec<String> = dir
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let text = fs::read_to_string(e.path()).ok()?;
            (name.ends_with(".mount") && text.starts_with(MARK) && text.lines().any(|l| l == format!("Wants={unit}")))
                .then_some(name)
        })
        .collect();
    out.sort();
    out
}

fn install(args: &[String]) -> Result<(), String> {
    let (mut start_after, mut mount, mut options) = (false, None, "defaults".to_string());
    let cfg = parse_args(args, |a, it| {
        match a {
            "--start" => start_after = true,
            "--mount" => mount = Some(PathBuf::from(value(it, a)?)),
            "--mount-options" => options = value(it, a)?.to_string(),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    must_be_root()?;
    must_have_systemd()?;
    if cfg.frontend != Frontend::Nbd {
        return Err("the Linux service serves the drive through the NBD driver: set frontend = nbd".into());
    }
    if options.is_empty() || options.chars().any(|c| c.is_whitespace() || c == '%') {
        return Err("--mount-options takes options as mount -o does, without spaces".into());
    }
    let conf = fs::canonicalize(&cfg.file).map_err(|e| format!("{}: {e}", cfg.file.display()))?;
    check_root_only(&conf, "the configuration")?;
    if !cfg.cache_path.exists() {
        return Err(format!(
            "the cache {} does not exist yet: make it first (nasdisk cache-create -c {})",
            cfg.cache_path.display(),
            conf.display()
        ));
    }
    if let Err(e) = cfg.cache_path.parent().map_or(Ok(()), |d| check_root_only(d, "the cache's folder")) {
        warn!("{e}");
    }
    let unit = unit_name(&cfg);
    let dropin = device_dropin_path(&cfg)?;
    // The drive is mounted in one place: a new mount point replaces the
    // old one, which must not be in use.
    let old_mounts = our_mount_units(&unit);
    let mount = match mount {
        None => None,
        Some(at) => {
            if !at.is_absolute() {
                return Err(format!("{}: the mount point must be an absolute path", at.display()));
            }
            fs::create_dir_all(&at).map_err(|e| format!("cannot create {}: {e}", at.display()))?;
            let at = fs::canonicalize(&at).map_err(|e| format!("{}: {e}", at.display()))?;
            let name = mount_unit_name(&at)?;
            let path = Path::new(UNIT_DIR).join(&name);
            if path.exists() && !fs::read_to_string(&path).unwrap_or_default().starts_with(MARK) {
                return Err(format!("{} exists and was not written by nasdisk; leaving it alone", path.display()));
            }
            if let Some(old) = old_mounts.iter().find(|m| **m != name && unit_state(m) == "active") {
                return Err(format!(
                    "the drive is mounted by {old}: unmount it first (systemctl stop {old}), then install again"
                ));
            }
            Some((at, name))
        }
    };
    // The program, where only root can change it. A running service keeps
    // the one it started with until `nasdisk service restart`.
    let bin = Path::new(BIN);
    let copied = install_program(bin)?;
    let unit_path = Path::new(UNIT_DIR).join(&unit);
    let had = unit_path.exists();
    write_atomic(&unit_path, service_unit(&cfg, bin, &conf).as_bytes(), 0o644)?;
    write_atomic(&rule_path(&cfg), udev_rule(&cfg).as_bytes(), 0o644)?;
    let mounts = match &mount {
        Some((at, name)) => {
            for old in old_mounts.iter().filter(|m| *m != name) {
                let _ = run_tool("systemctl", &["disable", "--quiet", old]);
                let p = Path::new(UNIT_DIR).join(old);
                fs::remove_file(&p).map_err(|e| format!("cannot remove {}: {e}", p.display()))?;
                println!("Removed {old}: the drive is mounted at {} instead.", at.display());
            }
            write_atomic(&Path::new(UNIT_DIR).join(name), mount_unit(&cfg, at, &options).as_bytes(), 0o644)?;
            vec![name.clone()]
        }
        None => old_mounts,
    };
    if !mounts.is_empty() {
        write_atomic(&dropin, device_dropin().as_bytes(), 0o644)?;
    }
    run_tool("systemctl", &["daemon-reload"])?;
    if let Err(e) = run_tool("udevadm", &["control", "--reload"]) {
        warn!("{e}; udev picks the new rule up within a few seconds");
    }
    let mut units = vec![unit.clone()];
    units.extend(mounts.iter().cloned());
    let mut enable = vec!["enable", "--quiet"];
    enable.extend(units.iter().map(String::as_str));
    run_tool("systemctl", &enable)?;
    println!(
        "{} {}: it starts at boot{}.",
        if had { "Updated" } else { "Installed" },
        units.join(" and "),
        if mounts.is_empty() { "" } else { " and mounts the drive" }
    );
    println!("The drive's device is {} while it is served.", device_link(&cfg));
    let running = unit_state(&unit) == "active";
    if start_after || (running && mount.is_some()) {
        // A running service only needs its new mount started.
        start_units(&cfg, &units)?;
    } else if !running {
        println!("Start it with: nasdisk service start -c {}", conf.display());
    }
    if running && copied {
        println!("The service runs its old program until: nasdisk service restart -c {}", conf.display());
    }
    Ok(())
}

fn uninstall(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let unit = unit_name(&cfg);
    let unit_path = Path::new(UNIT_DIR).join(&unit);
    if !unit_path.exists() {
        return Err(format!("{unit} is not installed"));
    }
    let mounts = our_mount_units(&unit);
    for m in &mounts {
        if unit_state(m) == "active" {
            run_tool("systemctl", &["stop", m])
                .map_err(|e| format!("cannot unmount the drive ({e}); close what uses it and try again"))?;
            println!("Unmounted ({m}).");
        }
    }
    if serve::stop_and_wait(&cfg)? {
        println!("Stopped.");
    }
    let mut disable = vec!["disable", "--quiet", unit.as_str()];
    disable.extend(mounts.iter().map(String::as_str));
    if let Err(e) = run_tool("systemctl", &disable) {
        warn!("{e}");
    }
    for p in std::iter::once(unit_path).chain(mounts.iter().map(|m| Path::new(UNIT_DIR).join(m))) {
        fs::remove_file(&p).map_err(|e| format!("cannot remove {}: {e}", p.display()))?;
    }
    let _ = fs::remove_file(rule_path(&cfg));
    if let Ok(dropin) = device_dropin_path(&cfg) {
        if fs::read_to_string(&dropin).is_ok_and(|t| t.starts_with(MARK)) {
            let _ = fs::remove_file(&dropin);
            // The folder goes too, unless it holds someone else's file.
            let _ = dropin.parent().map(fs::remove_dir);
        }
    }
    run_tool("systemctl", &["daemon-reload"])?;
    let _ = run_tool("systemctl", &["reset-failed", &unit]);
    let _ = run_tool("udevadm", &["control", "--reload"]);
    println!("Uninstalled {}. The program stays in {BIN}; the cache and the volume are untouched.", unit);
    Ok(())
}

fn start(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let unit = unit_name(&cfg);
    if !Path::new(UNIT_DIR).join(&unit).exists() {
        return Err(format!("{unit} is not installed (nasdisk service install -c {})", cfg.file.display()));
    }
    let mut units = vec![unit.clone()];
    units.extend(our_mount_units(&unit));
    start_units(&cfg, &units)
}

/// Starts the units without waiting on systemd (the service waits for the
/// NAS as long as it takes), and follows the status file until the drive
/// is served.
fn start_units(cfg: &Config, units: &[String]) -> Result<(), String> {
    let old_pid = read_status(&cfg.status_path).ok().and_then(|st| st.get("pid").cloned());
    let running = unit_state(&units[0]) == "active";
    let asked = status::unix(SystemTime::now());
    let mut args = vec!["start", "--no-block"];
    args.extend(units.iter().map(String::as_str));
    run_tool("systemctl", &args)?;
    println!("Starting {}...", units[0]);
    wait_serving(cfg, &units[0], &units[1..], if running { None } else { old_pid }, asked)
}

/// Follows the status file until a serve other than `old_pid`, started at
/// or after `asked`, serves the drive, systemd has its word for it, and the
/// `mounts` are mounted.
fn wait_serving(
    cfg: &Config,
    unit: &str,
    mounts: &[String],
    old_pid: Option<String>,
    asked: u64,
) -> Result<(), String> {
    let t = Instant::now();
    let mut said = String::new();
    loop {
        let st = read_status(&cfg.status_path).ok();
        let fresh = st.filter(|m| {
            m.get("updated_unix").and_then(|v| v.parse::<u64>().ok()) >= Some(asked)
                && (old_pid.is_none() || m.get("pid") != old_pid.as_ref())
        });
        if let Some(m) = &fresh {
            let state = m.get("state").map_or("?", |s| s.as_str());
            let drive = m.get("drive").map_or("-", |s| s.as_str());
            let now = format!("{state}; drive: {drive}");
            if now != said {
                println!("  {now}");
                said = now;
            }
            // systemd calls the unit active once serve has told it so.
            if state == "serving" && drive.starts_with("/dev/nbd") && unit_state(unit) == "active" {
                let states: Vec<String> = mounts.iter().map(|m| unit_state(m)).collect();
                // Failed, or its start job ended without mounting (a unit it
                // needs, such as the mount of a folder above it, failed).
                if let Some(i) = (0..mounts.len())
                    .find(|&i| states[i] == "failed" || states[i] == "inactive" && !has_job(&mounts[i]))
                {
                    return Err(format!(
                        "the drive is served, but {m} did not mount it; see systemctl status {m} and journalctl -b -u {m}",
                        m = mounts[i]
                    ));
                }
                if states.iter().all(|s| s == "active") {
                    println!("{unit} is serving the drive as {} ({}).", drive, device_link(cfg));
                    return Ok(());
                }
            }
        }
        if t.elapsed() > Duration::from_secs(2) && unit_state(unit) == "failed" {
            let why = fresh.and_then(|m| m.get("error").cloned()).unwrap_or_else(|| "see its log".into());
            return Err(format!("{unit} failed: {why} (journalctl -u {unit})"));
        }
        if t.elapsed() > START_WAIT {
            return Err(format!(
                "{unit} has not served the drive after {} s; see nasdisk status -c {} and journalctl -u {unit}",
                START_WAIT.as_secs(),
                cfg.file.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// `service restart`: the running serve stops without detaching the
/// device, systemd starts the program again (a new one, after an
/// upgrade), and it takes the device back. A mount stays mounted.
fn restart(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let unit = unit_name(&cfg);
    if unit_state(&unit) != "active" {
        return Err(format!("{unit} is not running; start it with nasdisk service start -c {}", cfg.file.display()));
    }
    let old_pid = read_status(&cfg.status_path).ok().and_then(|st| st.get("pid").cloned());
    let asked = status::unix(SystemTime::now());
    if !shutdown::signal_serve(&cfg, Reason::Restart)? {
        return Err(format!("{unit} is running, but holds no cache lock: see journalctl -u {unit}"));
    }
    println!("Restarting {unit} in place...");
    wait_serving(&cfg, &unit, &[], old_pid.or(Some(String::new())), asked)
}

/// `nasdisk service-run`, which the unit runs.
pub fn run(args: &[String]) -> Result<(), String> {
    let mut level = logging::INFO;
    let cfg = parse_args(args, |a, _| {
        match a {
            "-v" | "--verbose" => level = (level + 1).min(logging::TRACE),
            "-q" | "--quiet" => level = logging::WARN,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    logging::set_level(level);
    // journald takes each line's priority from its "<N>" prefix.
    logging::set_sink(Box::new(|level, line| {
        let prio = match level {
            logging::ERROR => 3,
            logging::WARN => 4,
            logging::INFO => 6,
            _ => 7,
        };
        eprintln!("<{prio}>{line}");
        if level <= logging::WARN {
            status::note_problem(line);
        }
    }));
    nasdisk_engine::set_warning_sink(|m| warn!("{}", m));
    if cfg.frontend != Frontend::Nbd {
        return Err("the Linux service serves the drive through the NBD driver: set frontend = nbd".into());
    }
    crate::nbd::harden();
    shutdown::install(Mode::Service);
    let mut host = Systemd::new();
    serve::run(&cfg, &mut host)?;
    if shutdown::reason() == Some(Reason::Restart) {
        info!("exiting with status {RESTART_STATUS}: systemd starts nasdisk again, and it takes the device back");
        std::process::exit(RESTART_STATUS);
    }
    Ok(())
}

/// The service's side of systemd's notify protocol (sd_notify(3)), without
/// libsystemd: datagrams to $NOTIFY_SOCKET.
struct Systemd {
    notify: Option<(UnixDatagram, SocketAddr)>,
    watchdog: Option<Duration>,
    last_ping: Instant,
    last_status: Instant,
}

impl Systemd {
    fn new() -> Systemd {
        let notify = std::env::var("NOTIFY_SOCKET").ok().and_then(|p| {
            let addr = match p.strip_prefix('@') {
                Some(name) => SocketAddr::from_abstract_name(name.as_bytes()).ok()?,
                None => SocketAddr::from_pathname(&p).ok()?,
            };
            Some((UnixDatagram::unbound().ok()?, addr))
        });
        // The watchdog is ours only if WATCHDOG_PID is unset or names us.
        let ours = std::env::var("WATCHDOG_PID").map_or(true, |p| p == std::process::id().to_string());
        let watchdog = std::env::var("WATCHDOG_USEC")
            .ok()
            .and_then(|u| u.parse::<u64>().ok())
            .filter(|&u| ours && u > 0)
            .map(Duration::from_micros);
        let now = Instant::now();
        Systemd { notify, watchdog, last_ping: now, last_status: now }
    }

    fn send(&self, msg: &str) {
        if let Some((sock, addr)) = &self.notify {
            if let Err(e) = sock.send_to_addr(msg.as_bytes(), addr) {
                warn!("cannot notify systemd ({msg:?}): {e}");
            }
        }
    }

    fn ping(&mut self) {
        if let Some(w) = self.watchdog {
            if self.last_ping.elapsed() >= w / 4 {
                self.send("WATCHDOG=1");
                self.last_ping = Instant::now();
            }
        }
    }
}

impl Host for Systemd {
    fn waits_for_nas(&self) -> bool {
        true
    }

    fn waiting_for_nas(&mut self, _cfg: &Config, why: &str, _normal: bool) -> Option<String> {
        self.send(&format!("STATUS=waiting for the NAS volume: {why}"));
        self.ping();
        None
    }

    fn state(&mut self, state: State) {
        match state {
            State::Starting => self.send("STATUS=starting"),
            State::Detaching => self.send("STATUS=detaching: writing the write log back to the NAS"),
            // A restart in place is not a stop: systemd must start it again.
            State::Stopping if shutdown::reason() == Some(Reason::Restart) => self.send("STATUS=restarting in place"),
            State::Stopping => self.send("STOPPING=1\nSTATUS=stopping"),
            State::WaitingForNas | State::Serving | State::Stopped => {}
        }
    }

    fn serving(&mut self, _cx: &Cx) {
        self.send("READY=1\nSTATUS=serving");
        self.last_ping = Instant::now();
    }

    fn tick(&mut self, cx: &Cx) {
        self.ping();
        if self.last_status.elapsed() >= Duration::from_secs(10) {
            self.last_status = Instant::now();
            let s = cx.engine.stats();
            let link = cx.engine.link_status();
            self.send(&format!(
                "STATUS=serving; {} MiB in the write log; NAS {}",
                s.log.used >> 20,
                match link.state {
                    nasdisk_engine::LinkState::Up => "reachable",
                    nasdisk_engine::LinkState::Down => "away",
                    nasdisk_engine::LinkState::Fenced => "fenced",
                }
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(name: &str) -> Config {
        Config::parse(&format!("nas_serial = a\ncache_path = /var/lib/nasdisk/c.bin\nname = {name}\n"), Path::new("t"))
            .unwrap()
    }

    #[test]
    fn mount_unit_names_follow_systemd_escape() {
        let n = |p: &str| mount_unit_name(Path::new(p));
        assert_eq!(n("/mnt/data").unwrap(), "mnt-data.mount");
        assert_eq!(n("/srv/my-disk").unwrap(), "srv-my\\x2ddisk.mount");
        assert_eq!(n("/mnt/a b/.x").unwrap(), "mnt-a\\x20b-.x.mount");
        assert_eq!(n("/.hidden").unwrap(), "\\x2ehidden.mount");
        assert_eq!(n("/mnt/ünï").unwrap(), "mnt-\\xc3\\xbcn\\xc3\\xaf.mount");
        assert!(n("/").is_err() && n("mnt").is_err() && n("/mnt//x").is_err() && n("/mnt/../x").is_err());
        assert!(n("/mnt/x/").is_err());
    }

    #[test]
    fn the_drive_list_reads_back_what_install_writes() {
        let c = cfg("data");
        let conf = r#"/etc/nas disk/my "100%" \x.conf"#;
        let s = service_unit(&c, Path::new("/usr/local/bin/nasdisk"), Path::new(conf));
        let exec = s.lines().find_map(|l| l.strip_prefix("ExecStart=")).unwrap();
        assert_eq!(config_arg(&split_systemd(exec)), Some(PathBuf::from(conf)));

        let shown = "Id=nasdisk-a.service\nActiveState=active\nUnitFileState=enabled\nMainPID=42\n\n\
                     MainPID=0\nId=nasdisk-b.service\nActiveState=inactive\nUnitFileState=disabled\n";
        let p = parse_show(shown);
        assert_eq!(p["nasdisk-a.service"]["MainPID"], "42");
        assert_eq!(p["nasdisk-b.service"]["UnitFileState"], "disabled");
        assert_eq!(drive_state(p["nasdisk-a.service"].get("ActiveState").map(String::as_str)), "running");
        assert_eq!(drive_state(Some("activating")), "starting");
        assert_eq!(drive_state(None), "unknown");
    }

    #[test]
    fn units_tie_the_mount_to_the_service() {
        let c = cfg("data");
        let s = service_unit(&c, Path::new("/usr/local/bin/nasdisk"), Path::new("/etc/nasdisk/my 100%.conf"));
        assert!(s.starts_with(MARK));
        assert!(s.contains("\nExecStart=\"/usr/local/bin/nasdisk\" service-run -c \"/etc/nasdisk/my 100%%.conf\"\n"));
        for line in ["RefuseManualStop=yes", "Type=notify", "DefaultDependencies=no", "RestartForceExitStatus=75"] {
            assert!(s.lines().any(|l| l == line), "{line}");
        }
        let m = mount_unit(&c, Path::new("/mnt/data"), "noatime");
        for line in [
            "Wants=nasdisk-data.service",
            "After=nasdisk-data.service",
            "What=/dev/nasdisk/data",
            "Where=/mnt/data",
            "Options=noatime",
            "DefaultDependencies=no",
        ] {
            assert!(m.lines().any(|l| l == line), "{line}");
        }
        let r = udev_rule(&c);
        assert!(r.contains("ATTR{backend}==\"nasdisk:data:*\"") && r.contains("SYMLINK+=\"nasdisk/data\""), "{r}");
        assert_eq!(unit_name(&c), "nasdisk-data.service");
    }

    #[test]
    fn the_device_waits_as_long_as_the_service() {
        let p = device_dropin_path(&cfg("my-disk.2")).unwrap();
        assert_eq!(p, Path::new("/etc/systemd/system/dev-nasdisk-my\\x2ddisk.2.device.d/nasdisk.conf"));
        let d = device_dropin();
        assert!(d.starts_with(MARK) && d.lines().any(|l| l == "JobRunningTimeoutSec=infinity"), "{d}");
        assert!(device_dropin_path(&cfg("..")).is_err());
    }
}
