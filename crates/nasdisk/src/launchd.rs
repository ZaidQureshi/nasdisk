//! The macOS service, under launchd: `nasdisk service install`,
//! `uninstall`, `start` and `restart`, and the entry point the daemon runs
//! (`nasdisk service-run`). See docs/macos.md, "Run it as a service".
//!
//! A LaunchDaemon serves the drive from boot, waiting for the NAS as long as
//! it takes, and starts serve again after a crash: the next serve takes the
//! attached disk back, so its volumes stay mounted. `nasdisk stop` asks the
//! drive, and is refused while a program has a file open on it; serve then
//! ends normally, which launchd leaves alone until `nasdisk service start`
//! or the next boot. At shutdown launchd sends SIGTERM and waits 60 s at
//! most: serve syncs the volumes through itself, then ejects the disk
//! whatever holds it.

use crate::admin::parse_args;
use crate::config::{Config, Frontend};
use crate::drives::{config_arg, Installed};
use crate::rootfiles::{check_root_only, install_program, must_be_root, write_atomic};
use crate::serve::{self, Host};
use crate::shutdown::{self, Mode, Reason};
use crate::status::{self, read_status};
use iscsi_target::{error, info, logging, warn};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// Where `service install` puts the program the daemon runs.
const BIN: &str = "/usr/local/bin/nasdisk";
const DAEMON_DIR: &str = "/Library/LaunchDaemons";
/// In every file `service install` writes.
const MARK: &str = "Written by `nasdisk service install`; `nasdisk service uninstall` removes it.";
/// The exit status of a restart in place; launchd starts serve again after
/// any exit but a clean one.
pub(crate) const RESTART_STATUS: i32 = 75;
/// How long `service start` and `restart` wait for the drive.
const START_WAIT: Duration = Duration::from_secs(120);
/// The service's log starts afresh past this size (the old one is kept as
/// NAME.log.old).
const LOG_LIMIT: u64 = 64 << 20;

pub(crate) fn label(cfg: &Config) -> String {
    format!("org.nasdisk.{}", cfg.name)
}

fn plist_path(cfg: &Config) -> PathBuf {
    Path::new(DAEMON_DIR).join(format!("{}.plist", label(cfg)))
}

/// launchctl's name for the daemon.
fn service_target(cfg: &Config) -> String {
    format!("system/{}", label(cfg))
}

/// Where launchd puts what serve prints itself, which is only a crash's
/// last words: serve writes its log to log_path.
fn stderr_path(cfg: &Config) -> PathBuf {
    let mut p = cfg.log_path.clone().into_os_string();
    p.push(".stderr");
    PathBuf::from(p)
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The LaunchDaemon: started at boot (RunAtLoad), and again after any exit
/// but a clean one (a crash, an error, a restart in place); 60 s to stop
/// at shutdown; no resource limits beyond an app's (Interactive).
fn daemon_plist(cfg: &Config, exe: &Path, conf: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- {MARK} -->
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>service-run</string>
		<string>-c</string>
		<string>{conf}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ExitTimeOut</key>
	<integer>60</integer>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>StandardErrorPath</key>
	<string>{err}</string>
</dict>
</plist>
"#,
        label = xml(&label(cfg)),
        exe = xml(&exe.to_string_lossy()),
        conf = xml(&conf.to_string_lossy()),
        err = xml(&stderr_path(cfg).to_string_lossy()),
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

/// Runs launchctl; its output on failure.
fn launchctl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("/bin/launchctl").args(args).output().map_err(|e| format!("cannot run launchctl: {e}"))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("launchctl {} failed: {}", args.join(" "), text.trim()))
    }
}

/// What launchd says of the daemon.
#[derive(Debug, PartialEq, Eq)]
enum Job {
    NotLoaded,
    Running,
    /// Loaded, not running: stopped cleanly, or waiting to be started
    /// again after a failure (`last exit code = N`).
    Waiting(Option<String>),
}

fn job(cfg: &Config) -> Job {
    match launchctl(&["print", &service_target(cfg)]) {
        Err(_) => Job::NotLoaded,
        Ok(text) => parse_job(&text),
    }
}

/// Reads `launchctl print`: the first "state = " line is the job's own.
fn parse_job(text: &str) -> Job {
    let field =
        |name: &str| text.lines().map(str::trim).find_map(|l| l.strip_prefix(name).map(|v| v.trim().to_string()));
    match field("state = ").as_deref() {
        Some("running") => Job::Running,
        _ => Job::Waiting(field("last exit code = ")),
    }
}

/// The process id in `launchctl print`'s answer for a running job.
fn job_pid(text: &str) -> Option<u32> {
    text.lines().map(str::trim).find_map(|l| l.strip_prefix("pid = ")).and_then(|p| p.trim().parse().ok())
}

/// Whether `launchctl print-disabled system` lists the label as disabled
/// (`"org.nasdisk.games" => disabled`, or `=> true` before macOS 11).
fn is_disabled(text: &str, label: &str) -> bool {
    let quoted = format!("\"{label}\"");
    text.lines().map(str::trim).any(|l| {
        l.strip_prefix(&quoted)
            .and_then(|r| r.trim().strip_prefix("=>"))
            .is_some_and(|v| matches!(v.trim(), "disabled" | "true"))
    })
}

/// The program's arguments in a daemon definition.
fn program_arguments(plist: &str) -> Vec<String> {
    crate::nfs::plist::parse(plist)
        .and_then(|v| {
            v.get("ProgramArguments").map(|a| a.array().iter().filter_map(|x| x.str()).map(str::to_string).collect())
        })
        .unwrap_or_default()
}

/// The drives installed as LaunchDaemons, for `nasdisk drives`. Needs no
/// root.
pub(crate) fn installed() -> Result<Vec<Installed>, String> {
    let Ok(dir) = fs::read_dir(DAEMON_DIR) else { return Ok(Vec::new()) };
    let disabled = launchctl(&["print-disabled", "system"]).unwrap_or_default();
    let mut out: Vec<Installed> = dir
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let name = file.strip_prefix("org.nasdisk.")?.strip_suffix(".plist")?.to_string();
            let text = fs::read_to_string(e.path()).ok()?;
            if !text.contains(MARK) {
                return None;
            }
            let label = format!("org.nasdisk.{name}");
            let (state, pid) = match launchctl(&["print", &format!("system/{label}")]) {
                Ok(t) if parse_job(&t) == Job::Running => ("running", job_pid(&t)),
                _ => ("stopped", None),
            };
            Some(Installed {
                name,
                state,
                pid,
                at_boot: Some(!is_disabled(&disabled, &label)),
                config: config_arg(&program_arguments(&text)),
                service: label,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn install(args: &[String]) -> Result<(), String> {
    let mut start_after = false;
    let cfg = parse_args(args, |a, _| {
        if a == "--start" {
            start_after = true;
            return Ok(true);
        }
        Ok(false)
    })?;
    must_be_root()?;
    if cfg.frontend != Frontend::Nfs {
        return Err("the macOS service serves the drive as a disk image: set frontend = nfs (the default)".into());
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
    let path = plist_path(&cfg);
    let old = fs::read_to_string(&path).ok();
    if old.as_ref().is_some_and(|t| !t.contains(MARK)) {
        return Err(format!("{} exists and was not written by nasdisk; leaving it alone", path.display()));
    }
    // The program, where only root can change it. A running service keeps
    // the one it started with until `nasdisk service restart`.
    let copied = install_program(Path::new(BIN))?;
    let text = daemon_plist(&cfg, Path::new(BIN), &conf);
    let changed = old.as_deref() != Some(text.as_str());
    write_atomic(&path, text.as_bytes(), 0o644)?;
    // A daemon that someone disabled would not start at boot.
    if let Err(e) = launchctl(&["enable", &service_target(&cfg)]) {
        warn!("{e}");
    }
    let name = label(&cfg);
    println!("{} {name} ({}): it starts at boot.", if old.is_some() { "Updated" } else { "Installed" }, path.display());
    match job(&cfg) {
        Job::Running => {
            if changed {
                println!("The running service keeps its old settings until it stops.");
            }
            if copied {
                println!("The service runs its old program until: nasdisk service restart -c {}", conf.display());
            }
        }
        state => {
            // launchd keeps what it loaded: a daemon that is not running is
            // loaded again with the new settings.
            if changed && state != Job::NotLoaded {
                launchctl(&["bootout", &service_target(&cfg)])?;
            }
            if start_after {
                start_job(&cfg)?;
            } else {
                println!("Start it with: nasdisk service start -c {}", conf.display());
            }
        }
    }
    Ok(())
}

fn uninstall(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let path = plist_path(&cfg);
    let name = label(&cfg);
    match fs::read_to_string(&path) {
        Err(_) => return Err(format!("{name} is not installed")),
        Ok(t) if !t.contains(MARK) => {
            return Err(format!("{} was not written by nasdisk; leaving it alone", path.display()))
        }
        Ok(_) => {}
    }
    // First the drive, which ejects it (refused while in use): unloading a
    // running daemon would make serve eject it by force.
    if serve::stop_and_wait(&cfg)? {
        println!("Stopped.");
    }
    if job(&cfg) != Job::NotLoaded {
        launchctl(&["bootout", &service_target(&cfg)])?;
    }
    fs::remove_file(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
    println!("Uninstalled {name}. The program stays in {BIN}; the cache and the volume are untouched.");
    Ok(())
}

fn start(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    if !plist_path(&cfg).exists() {
        return Err(format!("{} is not installed (nasdisk service install -c {})", label(&cfg), cfg.file.display()));
    }
    start_job(&cfg)
}

/// Starts the daemon if it is not running, and follows the status file
/// until the drive is served.
fn start_job(cfg: &Config) -> Result<(), String> {
    let old_pid = read_status(&cfg.status_path).ok().and_then(|st| st.get("pid").cloned());
    let asked = status::unix(SystemTime::now());
    let name = label(cfg);
    let state = job(cfg);
    match state {
        Job::Running => {}
        Job::NotLoaded => {
            launchctl(&["bootstrap", "system", &plist_path(cfg).to_string_lossy()])?;
        }
        Job::Waiting(_) => {
            launchctl(&["kickstart", &service_target(cfg)])?;
        }
    }
    println!("Starting {name}...");
    wait_serving(cfg, if state == Job::Running { None } else { old_pid }, asked)
}

/// Follows the status file until a serve other than `old_pid`, started at
/// or after `asked`, serves the drive.
fn wait_serving(cfg: &Config, old_pid: Option<String>, asked: u64) -> Result<(), String> {
    let name = label(cfg);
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
            if state == "serving" && drive.starts_with("/dev/disk") {
                println!("{name} is serving the drive as {drive}.");
                return Ok(());
            }
            if let (Some(e), Job::Waiting(_)) = (m.get("error"), job(cfg)) {
                return Err(format!(
                    "{name} failed: {e} (log: {}). launchd tries again every 10 s until the cause is fixed or the \
                     service is uninstalled",
                    cfg.log_path.display()
                ));
            }
        }
        if t.elapsed() > START_WAIT {
            return Err(format!(
                "{name} has not served the drive after {} s; see nasdisk status -c {} and the log {}",
                START_WAIT.as_secs(),
                cfg.file.display(),
                cfg.log_path.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// `service restart`: the running serve stops without ejecting the disk,
/// launchd starts the program again (a new one, after an upgrade), and it
/// takes the disk back. The volumes stay mounted.
fn restart(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let name = label(&cfg);
    if job(&cfg) != Job::Running {
        return Err(format!("{name} is not running; start it with nasdisk service start -c {}", cfg.file.display()));
    }
    let old_pid = read_status(&cfg.status_path).ok().and_then(|st| st.get("pid").cloned());
    let asked = status::unix(SystemTime::now());
    if !shutdown::signal_serve(&cfg, Reason::Restart)? {
        return Err(format!("{name} is running, but holds no cache lock: see its log {}", cfg.log_path.display()));
    }
    println!("Restarting {name} in place...");
    wait_serving(&cfg, old_pid.or(Some(String::new())), asked)
}

/// `nasdisk service-run`, which the daemon runs.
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
    let log = Mutex::new(LogFile::open(&cfg.log_path));
    logging::set_sink(Box::new(move |level, line| {
        log.lock().unwrap_or_else(|e| e.into_inner()).line(line);
        if level <= logging::WARN {
            status::note_problem(line);
        }
    }));
    nasdisk_engine::set_warning_sink(|m| warn!("{}", m));
    info!("nasdisk {} service-run, process {}", env!("CARGO_PKG_VERSION"), std::process::id());
    if cfg.frontend != Frontend::Nfs {
        let e = "the macOS service serves the drive as a disk image: set frontend = nfs (the default)".to_string();
        error!("{e}");
        return Err(e);
    }
    shutdown::install(Mode::Service);
    if let Err(e) = serve::run(&cfg, &mut Launchd) {
        error!("{e}");
        return Err(e);
    }
    if shutdown::reason() == Some(Reason::Restart) {
        info!("exiting with status {RESTART_STATUS}: launchd starts nasdisk again, and it takes the disk back");
        std::process::exit(RESTART_STATUS);
    }
    Ok(())
}

/// The daemon waits for the NAS volume at boot instead of failing; the rest
/// is in the status file.
struct Launchd;

impl Host for Launchd {
    fn waits_for_nas(&self) -> bool {
        true
    }
}

/// The service's log file, with the time on each line; started afresh
/// past [`LOG_LIMIT`].
struct LogFile {
    path: PathBuf,
    file: Option<File>,
    written: u64,
}

impl LogFile {
    fn open(path: &Path) -> LogFile {
        let mut l = LogFile { path: path.to_path_buf(), file: None, written: 0 };
        if fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT / 2) {
            l.rotate();
        } else {
            l.file = OpenOptions::new().create(true).append(true).open(path).ok();
            l.written = fs::metadata(path).map_or(0, |m| m.len());
        }
        l
    }

    fn rotate(&mut self) {
        self.file = None;
        let mut old = self.path.clone().into_os_string();
        old.push(".old");
        let _ = fs::remove_file(&old);
        let _ = fs::rename(&self.path, &old);
        self.file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
        self.written = 0;
    }

    fn line(&mut self, text: &str) {
        let line = format!("{} {text}\n", status::fmt_log_time(SystemTime::now()));
        if let Some(f) = &mut self.file {
            let _ = f.write_all(line.as_bytes());
        }
        self.written += line.len() as u64;
        if self.written > LOG_LIMIT {
            self.rotate();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(name: &str) -> Config {
        Config::parse(
            &format!("nas_serial = a\ncache_path = /var/db/nasdisk/c.bin\nname = {name}\n"),
            Path::new("/etc/nasdisk/t.conf"),
        )
        .unwrap()
    }

    #[test]
    fn the_daemon_definition() {
        let c = cfg("games");
        let p = daemon_plist(&c, Path::new(BIN), Path::new("/etc/nasdisk/a&b.conf"));
        assert!(p.contains(MARK));
        assert!(p.contains("<string>org.nasdisk.games</string>"), "{p}");
        assert!(p.contains("<string>/etc/nasdisk/a&amp;b.conf</string>"), "{p}");
        assert!(p.contains("<key>SuccessfulExit</key>\n\t\t<false/>"), "{p}");
        assert!(p.contains("<string>/etc/nasdisk/games.log.stderr</string>"), "{p}");
        let comment = p.split("<!--").nth(1).and_then(|r| r.split("-->").next()).unwrap();
        assert!(comment.contains(MARK) && !comment.contains("--"), "XML comments cannot hold --");
        assert_eq!(plist_path(&c), Path::new("/Library/LaunchDaemons/org.nasdisk.games.plist"));
        assert_eq!(service_target(&c), "system/org.nasdisk.games");
        // It parses, as launchd will read it.
        let v = crate::nfs::plist::parse(&p).unwrap();
        assert_eq!(v.get("Label").and_then(|l| l.str()), Some("org.nasdisk.games"));
    }

    #[test]
    fn the_drive_list_reads_back_what_install_writes() {
        let c = cfg("games");
        let p = daemon_plist(&c, Path::new(BIN), Path::new("/etc/nasdisk/a&b <c>.conf"));
        assert_eq!(config_arg(&program_arguments(&p)), Some(PathBuf::from("/etc/nasdisk/a&b <c>.conf")));
        let disabled = "disabled services = {\n\t\"com.apple.x\" => enabled\n\t\"org.nasdisk.games\" => disabled\n}\n";
        assert!(is_disabled(disabled, "org.nasdisk.games"));
        assert!(!is_disabled(disabled, "org.nasdisk.game"));
        assert!(!is_disabled(disabled, "com.apple.x"));
        assert!(is_disabled("\t\"org.nasdisk.a\" => true\n", "org.nasdisk.a"));
        assert_eq!(job_pid("x = {\n\tstate = running\n\tpid = 412\n}"), Some(412));
        assert_eq!(job_pid("x = {\n\tstate = waiting\n}"), None);
    }

    #[test]
    fn launchctl_print() {
        let running = "system/org.nasdisk.games = {\n\tactive count = 1\n\tpath = /Library/LaunchDaemons/org.nasdisk.games.plist\n\ttype = LaunchDaemon\n\tstate = running\n\n\tprogram = /usr/local/bin/nasdisk\n\tpid = 412\n\tlast exit code = 75\n\tendpoints = {\n\t\tstate = active\n\t}\n}\n";
        assert_eq!(parse_job(running), Job::Running);
        let waiting = running.replace("state = running", "state = not running").replace("\tpid = 412\n", "");
        assert_eq!(parse_job(&waiting), Job::Waiting(Some("75".into())));
        let never = "system/x = {\n\tstate = waiting\n\tlast exit code = (never exited)\n}\n";
        assert_eq!(parse_job(never), Job::Waiting(Some("(never exited)".into())));
    }

    #[test]
    fn the_log_starts_afresh_when_full() {
        let dir = std::env::temp_dir().join(format!("nasdisk-launchd-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.log");
        let mut l = LogFile::open(&p);
        l.line("first");
        l.written = LOG_LIMIT;
        l.line("second");
        l.line("third");
        let now = fs::read_to_string(&p).unwrap();
        let old = fs::read_to_string(dir.join("t.log.old")).unwrap();
        assert!(old.contains("first") && old.contains("second") && !now.contains("second"), "{old} / {now}");
        assert!(now.ends_with(" third\n"), "{now}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
