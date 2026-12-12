//! The status file: what `serve` (or the service) is doing, rewritten every
//! second through a temporary file, for `nasdisk status`, `nasdisk stop`,
//! the nasdisk app and scripts. One `key = value` per line; numbers also
//! appear raw (keys ending in `_bytes`, `_unix` for Unix seconds and
//! `_unix_ms` for Unix milliseconds) beside the text meant for people. It
//! holds no secrets, and every user of the computer may read it (on Windows
//! too, where the folder it is in is for administrators only).

use crate::admin::{fmt_size, parse_args};
use crate::config::{Config, NasSource};
use crate::json::{self, obj};
use nasdisk_engine::format::LINE_SIZE;
use nasdisk_engine::{LinkState, LinkStatus, Stats};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// What serve is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Starting,
    WaitingForNas,
    Serving,
    Detaching,
    Stopping,
    Stopped,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::WaitingForNas => "waiting for the NAS volume",
            State::Serving => "serving",
            State::Detaching => "detaching",
            State::Stopping => "stopping",
            State::Stopped => "stopped",
        }
    }
}

/// Seconds since the Unix epoch.
pub fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Milliseconds since the Unix epoch: refusals and detaches are matched
/// to the request that `nasdisk stop` or `detach` made, which can come
/// within the same second as an earlier one.
pub fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Whether a status line is one of the raw numbers for scripts.
fn is_raw(line: &str) -> bool {
    is_raw_key(line.split(" = ").next().unwrap_or("").trim())
}

/// Whether a status key is one of the raw numbers for scripts.
pub fn is_raw_key(key: &str) -> bool {
    key.ends_with("_bytes") || key.ends_with("_unix") || key.ends_with("_unix_ms")
}

/// `2026-12-11 14:40:12 UTC`.
pub fn fmt_time(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (date, secs) = civil(d.as_secs());
    format!("{date} {:02}:{:02}:{:02} UTC", secs / 3600, secs / 60 % 60, secs % 60)
}

/// `2026-12-11 14:40:12.123Z`, for the service's log lines.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn fmt_log_time(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (date, secs) = civil(d.as_secs());
    format!("{date} {:02}:{:02}:{:02}.{:03}Z", secs / 3600, secs / 60 % 60, secs % 60, d.subsec_millis())
}

/// The date of a Unix time and the seconds into that day.
fn civil(t: u64) -> (String, u64) {
    let (days, secs) = ((t / 86_400) as i64, t % 86_400);
    // Howard Hinnant's days_from_civil, inverted.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (format!("{year:04}-{month:02}-{day:02}"), secs)
}

/// The last warning or error logged, for the status file.
static LAST_PROBLEM: Mutex<Option<(SystemTime, String)>> = Mutex::new(None);

/// Remembers a warning or error line for the status file.
pub fn note_problem(line: &str) {
    // Log lines start with the seconds since start and the level.
    let text = line.trim_start().split_once(' ').map_or(line, |(_, rest)| rest).trim();
    *LAST_PROBLEM.lock().unwrap_or_else(|e| e.into_inner()) = Some((SystemTime::now(), text.to_string()));
}

fn last_problem() -> Option<(SystemTime, String)> {
    LAST_PROBLEM.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn mib(b: u64) -> String {
    format!("{:.1} MiB", b as f64 / (1u64 << 20) as f64)
}

/// Keeps the status of one serve and writes it out.
pub struct StatusFile {
    path: PathBuf,
    name: String,
    /// The configuration file and the cache, for the app: on Windows only
    /// administrators can read the configuration.
    config: PathBuf,
    cache_path: PathBuf,
    /// The NAS volume (no secrets), so that the app can tell which volumes
    /// are in use here.
    nas_serial: Option<String>,
    nas_target: Option<String>,
    state: State,
    since: SystemTime,
    /// Written back bytes over time (for the rate over the last 10 s), and
    /// read bytes and those from the SSD (for the hit rate over a minute).
    wb: VecDeque<(Instant, u64)>,
    reads: VecDeque<(Instant, u64, u64)>,
    stop_refused: Option<(SystemTime, String)>,
    detached: Option<SystemTime>,
    error: Option<String>,
    drive: String,
    last_write: Option<Instant>,
    warned: bool,
}

impl StatusFile {
    pub fn new(cfg: &Config) -> StatusFile {
        let mut s = StatusFile {
            path: cfg.status_path.clone(),
            name: cfg.name.clone(),
            config: std::path::absolute(&cfg.file).unwrap_or_else(|_| cfg.file.clone()),
            cache_path: std::path::absolute(&cfg.cache_path).unwrap_or_else(|_| cfg.cache_path.clone()),
            nas_serial: match &cfg.nas {
                NasSource::Serial(s) => Some(s.clone()),
                NasSource::Path { .. } => None,
            },
            nas_target: cfg.nas_login.as_ref().map(|l| l.target.clone()),
            state: State::Starting,
            since: SystemTime::now(),
            wb: VecDeque::new(),
            reads: VecDeque::new(),
            stop_refused: None,
            detached: None,
            error: None,
            drive: "-".into(),
            last_write: None,
            warned: false,
        };
        s.write(None, None);
        s
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// Moves to a new state and writes the file at once.
    pub fn set_state(&mut self, state: State, stats: Option<(&Stats, &LinkStatus)>) {
        if state != self.state {
            self.state = state;
            self.since = SystemTime::now();
        }
        self.write(stats.map(|s| s.0), stats.map(|s| s.1));
    }

    /// What the host says about the drive ("logged in, disk 5", "-").
    pub fn set_drive(&mut self, drive: &str) {
        self.drive = drive.to_string();
    }

    /// A stop or detach was refused; written with the next tick or state.
    pub fn stop_refused(&mut self, why: &str) {
        self.stop_refused = Some((SystemTime::now(), why.to_string()));
        self.last_write = None;
    }

    /// A detach finished: everything is on the NAS and the volume is
    /// released.
    pub fn set_detached(&mut self) {
        self.detached = Some(SystemTime::now());
    }

    pub fn set_error(&mut self, error: &str) {
        self.error = Some(error.to_string());
    }

    /// Rewrites the file if a second has passed since the last time.
    pub fn tick(&mut self, stats: &Stats, link: &LinkStatus) {
        let now = Instant::now();
        self.wb.push_back((now, stats.wb_bytes));
        self.reads.push_back((now, stats.read_bytes, stats.hit_bytes));
        while self.wb.len() > 2 && now - self.wb[1].0 >= Duration::from_secs(10) {
            self.wb.pop_front();
        }
        while self.reads.len() > 2 && now - self.reads[1].0 >= Duration::from_secs(60) {
            self.reads.pop_front();
        }
        let due = match self.last_write {
            Some(t) => now - t >= Duration::from_secs(1),
            None => true,
        };
        if due {
            self.write(Some(stats), Some(link));
        }
    }

    fn write(&mut self, stats: Option<&Stats>, link: Option<&LinkStatus>) {
        self.last_write = Some(Instant::now());
        let text = self.render(stats, link, SystemTime::now());
        if let Err(e) = replace_file(&self.path, &text) {
            if !self.warned {
                self.warned = true;
                iscsi_target::warn!("cannot write the status file {}: {e}", self.path.display());
            }
        }
    }

    fn render(&self, stats: Option<&Stats>, link: Option<&LinkStatus>, now: SystemTime) -> String {
        let mut s = String::from("# nasdisk status, rewritten every second while serve runs\n");
        let mut kv = |k: &str, v: &str| {
            s += k;
            s += " = ";
            s += &v.replace(['\r', '\n'], " ");
            s += "\n";
        };
        kv("name", &self.name);
        kv("state", self.state.as_str());
        kv("state_since", &fmt_time(self.since));
        kv("state_since_unix", &unix(self.since).to_string());
        kv("pid", &std::process::id().to_string());
        kv("version", env!("CARGO_PKG_VERSION"));
        kv("updated", &fmt_time(now));
        kv("updated_unix", &unix(now).to_string());
        kv("config", &self.config.to_string_lossy());
        kv("cache_path", &self.cache_path.to_string_lossy());
        if let Some(serial) = &self.nas_serial {
            kv("nas_serial", serial);
        }
        if let Some(target) = &self.nas_target {
            kv("nas_target", target);
        }
        if let Some(l) = link {
            let nas = match l.state {
                LinkState::Up => "up".to_string(),
                LinkState::Down => format!("down for {:.0} s ({})", l.duration.as_secs_f64(), l.reason),
                LinkState::Fenced => format!("fenced ({})", l.reason),
            };
            kv("nas", &nas);
            kv("nas_outages", &l.outages.to_string());
        }
        kv("drive", &self.drive);
        if let Some(st) = stats {
            let (size, filled) = (st.index.slots * LINE_SIZE, st.index.used * LINE_SIZE);
            if size > 0 {
                kv("cache", &format!("{}, {:.1}% filled", fmt_size(size), filled as f64 * 100.0 / size as f64));
            }
            kv("cache_size_bytes", &size.to_string());
            kv("cache_filled_bytes", &filled.to_string());
            let log = &st.log;
            if log.size > 0 {
                kv(
                    "log",
                    &format!(
                        "{} of {} used ({:.1}%), {} not yet sent",
                        mib(log.used),
                        mib(log.size),
                        log.used as f64 * 100.0 / log.size as f64,
                        mib(log.unsent)
                    ),
                );
            } else {
                kv("log", "none (write-through)");
            }
            kv("log_size_bytes", &log.size.to_string());
            kv("log_used_bytes", &log.used.to_string());
            kv("log_unsent_bytes", &log.unsent.to_string());
            let rate = match (self.wb.front(), self.wb.back()) {
                (Some(a), Some(b)) if b.0 > a.0 => (b.1 - a.1) as f64 / (b.0 - a.0).as_secs_f64(),
                _ => 0.0,
            };
            kv("writeback", &format!("{}/s over the last 10 s, {} in all", mib(rate as u64), mib(st.wb_bytes)));
            kv("writeback_per_second_bytes", &(rate as u64).to_string());
            kv("written_back_bytes", &st.wb_bytes.to_string());
            let (read, hit) = match (self.reads.front(), self.reads.back()) {
                (Some(a), Some(b)) => (b.1 - a.1, b.2 - a.2),
                _ => (0, 0),
            };
            if read > 0 {
                kv(
                    "reads",
                    &format!(
                        "{:.1}% from the SSD over the last minute ({} read)",
                        hit as f64 * 100.0 / read as f64,
                        mib(read)
                    ),
                );
            } else {
                kv("reads", "none in the last minute");
            }
            kv("reads_last_minute_bytes", &read.to_string());
            kv("reads_from_ssd_last_minute_bytes", &hit.to_string());
            if self.state == State::Detaching {
                kv("detach_left", &mib(log.used));
                kv("detach_left_bytes", &log.used.to_string());
            }
        }
        if let Some((t, p)) = last_problem() {
            kv("last_problem", &format!("{}: {p}", fmt_time(t)));
        }
        if let Some((t, why)) = &self.stop_refused {
            kv("stop_refused", &format!("{}: {why}", fmt_time(*t)));
            kv("stop_refused_unix_ms", &unix_ms(*t).to_string());
        }
        if let Some(t) = self.detached {
            kv("detached", &format!("{}: everything is on the NAS, and the volume is released", fmt_time(t)));
            kv("detached_unix_ms", &unix_ms(t).to_string());
        }
        if let Some(e) = &self.error {
            kv("error", e);
        }
        s
    }
}

/// Writes `path` through a temporary file, so readers never see half of it.
/// On Windows the file gets its own permissions: SYSTEM, Administrators and
/// its owner may change it, and every signed-in user may read it.
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    #[cfg(windows)]
    {
        use std::io::Write as _;
        // A new file takes the permissions it is created with; one left by
        // a crash would keep its own.
        match std::fs::remove_file(&tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut f = nasdisk_engine::win::create_readable_file(&tmp)?;
        f.write_all(text.as_bytes())?;
    }
    #[cfg(not(windows))]
    std::fs::write(&tmp, text)?;
    // A reader can hold the file open for a moment (Windows refuses the
    // rename then).
    let mut tries = 0;
    loop {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(_) if tries < 5 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    }
}

/// The status file's keys and values.
pub fn read_status(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut tries = 0;
    let text = loop {
        match std::fs::read_to_string(path) {
            Ok(t) => break t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("no status file at {} (serve has not run with this configuration)", path.display()))
            }
            Err(_) if tries < 10 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        }
    };
    Ok(parse_status(&text))
}

pub fn parse_status(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once(" = ").map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
        .collect()
}

/// Seconds since the status file was last written, if it says.
pub fn age(st: &BTreeMap<String, String>) -> Option<u64> {
    let t: u64 = st.get("updated_unix")?.parse().ok()?;
    Some(unix(SystemTime::now()).saturating_sub(t))
}

/// `nasdisk status`: prints the status file, and says whether it is fresh.
pub fn status(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    let cfg = parse_args(args, |a, _| {
        as_json |= a == "--json";
        Ok(a == "--json")
    })?;
    if as_json {
        let (st, error) = match read_status(&cfg.status_path) {
            Ok(st) => (Some(st), None),
            Err(e) => (None, Some(e)),
        };
        let out = obj()
            .add("name", cfg.name.as_str())
            .add("config", cfg.file.as_path())
            .add("status_path", cfg.status_path.as_path())
            .add("status", st.as_ref().map(json::status_object))
            .add("status_error", error)
            .add("status_age_seconds", st.as_ref().and_then(age));
        print!("{}", out.pretty());
        return Ok(());
    }
    #[cfg(windows)]
    if let Some(s) = crate::service::describe(&cfg) {
        println!("service = {s}");
    }
    let st = read_status(&cfg.status_path)?;
    let text = std::fs::read_to_string(&cfg.status_path).unwrap_or_default();
    for line in text.lines().filter(|l| !l.starts_with('#') && !is_raw(l)) {
        println!("{line}");
    }
    match (st.get("state").map(String::as_str), age(&st)) {
        (Some("stopped"), _) => {}
        (_, Some(a)) if a > 5 => {
            println!("(this was written {a} s ago and not since: serve is not running, or is stuck)")
        }
        (_, None) => println!("(the file does not say when it was written)"),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasdisk_engine::LogStats;

    #[test]
    fn dates() {
        assert_eq!(fmt_time(UNIX_EPOCH), "1970-01-01 00:00:00 UTC");
        let t = UNIX_EPOCH + Duration::from_secs(1_796_999_612);
        assert_eq!(fmt_time(t), "2026-12-11 14:33:32 UTC");
        assert_eq!(fmt_time(UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29 00:00:00 UTC");
        assert_eq!(fmt_log_time(UNIX_EPOCH + Duration::from_millis(4_102_444_799_999)), "2099-12-31 23:59:59.999Z");
    }

    fn cfg(dir: &Path) -> Config {
        Config::parse("nas_path = n\ncache_path = c\nname = t\n", &dir.join("t.conf")).unwrap()
    }

    #[test]
    fn writes_and_reads_back() {
        let dir = std::env::temp_dir().join(format!("nasdisk-status-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = cfg(&dir);
        let mut s = StatusFile::new(&c);
        let st = read_status(&c.status_path).unwrap();
        assert_eq!(st["state"], "starting");
        assert_eq!(st["pid"], std::process::id().to_string());
        assert!(age(&st).unwrap() <= 1);

        let link = LinkStatus {
            state: LinkState::Down,
            duration: Duration::from_secs(12),
            reason: "timed out".into(),
            outages: 3,
            abandoned: 0,
            timeouts: 1,
            connection_checks: 0,
            connection_check_time: Duration::ZERO,
        };
        let mut stats = Stats {
            log: LogStats { size: 4 << 30, used: 1 << 30, unsent: 512 << 20, ..LogStats::default() },
            ..Stats::default()
        };
        s.set_drive("logged in, disk 5");
        s.set_state(State::Detaching, Some((&stats, &link)));
        // The rates are measured from the first tick.
        s.tick(&stats, &link);
        std::thread::sleep(Duration::from_millis(20));
        stats.wb_bytes = 100 << 20;
        stats.read_bytes = 10 << 20;
        stats.hit_bytes = 9 << 20;
        std::thread::sleep(Duration::from_millis(50));
        s.stop_refused("powershell.exe (process 42) has the drive open");
        s.tick(&stats, &link);
        let st = read_status(&c.status_path).unwrap();
        assert_eq!(st["state"], "detaching");
        assert_eq!(st["drive"], "logged in, disk 5");
        assert_eq!(st["nas"], "down for 12 s (timed out)");
        assert_eq!(st["log_used_bytes"], (1u64 << 30).to_string());
        assert!(st["log"].starts_with("1024.0 MiB of 4096.0 MiB used (25.0%)"), "{}", st["log"]);
        assert_eq!(st["detach_left_bytes"], (1u64 << 30).to_string());
        assert!(st["stop_refused"].ends_with("powershell.exe (process 42) has the drive open"));
        let refused: u64 = st["stop_refused_unix_ms"].parse().unwrap();
        assert!(refused.abs_diff(unix_ms(SystemTime::now())) < 5_000);
        assert!(!st.contains_key("detached"));
        assert!(st["writeback"].ends_with("100.0 MiB in all"), "{}", st["writeback"]);
        assert!(st["reads"].starts_with("90.0% from the SSD"), "{}", st["reads"]);

        note_problem("   12.345 WARN  the NAS did not answer\nin time");
        s.set_error("cannot attach");
        s.set_detached();
        s.set_state(State::Stopped, None);
        let st = read_status(&c.status_path).unwrap();
        assert_eq!(st["state"], "stopped");
        assert!(st["detached"].ends_with("the volume is released"));
        assert!(st["detached_unix_ms"].parse::<u64>().unwrap() >= refused);
        assert!(is_raw("detached_unix_ms = 5") && is_raw("log_used_bytes = 0") && is_raw("updated_unix = 1"));
        assert!(!is_raw("detached = x") && !is_raw("drive = logged in, disk 5"));
        assert!(st["last_problem"].ends_with("WARN  the NAS did not answer in time"), "{}", st["last_problem"]);
        assert_eq!(st["error"], "cannot attach");
        assert!(!st.contains_key("log"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
