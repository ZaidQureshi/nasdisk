//! What the service tells people: the Application event log (source
//! `nasdisk`) and alerts, message boxes in the console session for the
//! problems someone should act on. A console `serve` prints instead.
//!
//! Each thing gets one event: a log line that has an event of its own is
//! not also copied to the event log as a warning (200) or an error (300).
//!
//! The event source uses `EventCreate.exe`'s message table, whose ids 1 to
//! 1000 each show their text as it is, so nasdisk needs no message DLL.

// Only the Windows service raises events and alerts.
#![cfg_attr(not(windows), allow(dead_code))]

use nasdisk_engine::{LinkState, LinkStatus, Stats};
use std::time::{Duration, Instant};

pub const STARTED: u32 = 100;
pub const STOPPED: u32 = 101;
pub const DETACHED: u32 = 102;
pub const WARNING: u32 = 200;
pub const STOP_REFUSED: u32 = 201;
pub const NAS_DOWN: u32 = 202;
pub const LOG_NEARLY_FULL: u32 = 203;
pub const ERROR: u32 = 300;
pub const START_REFUSED: u32 = 301;
pub const FENCED: u32 = 302;
pub const CACHE_ERRORS: u32 = 303;
pub const TEST_ALERT: u32 = 400;

/// How an event is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
    Error,
}

/// The conditions an alert is raised for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alert {
    NasDown,
    LogNearlyFull,
    Fenced,
    CacheErrors,
}

const ALERTS: [Alert; 4] = [Alert::NasDown, Alert::LogNearlyFull, Alert::Fenced, Alert::CacheErrors];

impl Alert {
    pub fn event_id(self) -> u32 {
        match self {
            Alert::NasDown => NAS_DOWN,
            Alert::LogNearlyFull => LOG_NEARLY_FULL,
            Alert::Fenced => FENCED,
            Alert::CacheErrors => CACHE_ERRORS,
        }
    }

    pub fn level(self) -> Level {
        match self {
            Alert::LogNearlyFull => Level::Info,
            Alert::NasDown => Level::Warning,
            Alert::Fenced | Alert::CacheErrors => Level::Error,
        }
    }

    /// Whether the alert also opens a message box. A nearly full log only
    /// goes to the event log: a big copy fills it whenever the NAS takes
    /// writes more slowly than the SSD, which needs no one to act, and a
    /// box that takes the foreground would interrupt a game or the copy.
    pub fn shows_box(self) -> bool {
        self != Alert::LogNearlyFull
    }
}

/// Decides when alerts fire: when a condition starts, at most once an hour
/// for each kind, and only again after the condition has cleared.
pub struct Alerts {
    active: [bool; 4],
    last: [Option<Instant>; 4],
    cache_errors: u64,
}

impl Default for Alerts {
    fn default() -> Self {
        Self::new()
    }
}

impl Alerts {
    pub fn new() -> Alerts {
        Alerts { active: [false; 4], last: [None; 4], cache_errors: 0 }
    }

    /// The alerts to raise now, with their text, given the engine's state.
    pub fn check(&mut self, s: &Stats, l: &LinkStatus, now: Instant) -> Vec<(Alert, String)> {
        let log = &s.log;
        let pct = if log.size > 0 { log.used as f64 * 100.0 / log.size as f64 } else { 0.0 };
        let errors = s.ssd_read_errors + s.ssd_write_errors;
        let new_errors = errors.saturating_sub(self.cache_errors);
        self.cache_errors = errors;
        let mut out = Vec::new();
        for (i, kind) in ALERTS.iter().enumerate() {
            let text = match kind {
                Alert::NasDown if l.state == LinkState::Down && l.duration >= Duration::from_secs(30) && pct > 50.0 => {
                    Some(format!(
                        "The NAS has not answered for {:.0} s ({}), and the write log is {pct:.0}% full. The drive \
                         keeps working until the log is full; then writes wait for the NAS.",
                        l.duration.as_secs_f64(),
                        l.reason
                    ))
                }
                Alert::LogNearlyFull if pct > 90.0 => Some(format!(
                    "The write log is {pct:.0}% full: writes are coming in faster than they reach the NAS, and \
                     will soon wait for it."
                )),
                Alert::Fenced if l.state == LinkState::Fenced => Some(format!(
                    "nasdisk stopped writing to the NAS volume: {}. Cached data is still served; see the log.",
                    l.reason
                )),
                Alert::CacheErrors if new_errors > 0 => Some(format!(
                    "The cache device reported {new_errors} new I/O error(s) ({errors} in all). Check the SSD."
                )),
                _ => None,
            };
            let was = std::mem::replace(&mut self.active[i], text.is_some());
            let Some(text) = text else { continue };
            let quiet = self.last[i].is_some_and(|t| now.duration_since(t) < Duration::from_secs(3600));
            if !was && !quiet {
                self.last[i] = Some(now);
                out.push((*kind, text));
            }
        }
        out
    }
}

#[cfg(windows)]
pub use self::windows::*;

#[cfg(windows)]
mod windows {
    use super::Level;
    use std::ffi::c_void;
    use std::io;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as i32 as isize;
    const KEY_SET_VALUE: u32 = 0x2;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;
    const EVENTLOG_ERROR_TYPE: u16 = 1;
    const EVENTLOG_WARNING_TYPE: u16 = 2;
    const EVENTLOG_INFORMATION_TYPE: u16 = 4;
    const MB_OK: u32 = 0;
    const MB_ICONERROR: u32 = 0x10;
    const MB_ICONWARNING: u32 = 0x30;
    const MB_ICONINFORMATION: u32 = 0x40;
    const MB_SETFOREGROUND: u32 = 0x10000;
    const MB_TOPMOST: u32 = 0x40000;
    const NO_CONSOLE_SESSION: u32 = 0xFFFF_FFFF;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegisterEventSourceW(server: *const u16, source: *const u16) -> *mut c_void;
        fn ReportEventW(
            log: *mut c_void,
            kind: u16,
            category: u16,
            id: u32,
            sid: *const c_void,
            strings: u16,
            data_size: u32,
            texts: *const *const u16,
            data: *const c_void,
        ) -> i32;
        fn RegCreateKeyExW(
            key: isize,
            subkey: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            access: u32,
            security: *const c_void,
            result: *mut isize,
            disposition: *mut u32,
        ) -> i32;
        fn RegSetValueExW(key: isize, name: *const u16, reserved: u32, kind: u32, data: *const u8, size: u32) -> i32;
        fn RegCloseKey(key: isize) -> i32;
    }

    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSSendMessageW(
            server: *mut c_void,
            session: u32,
            title: *const u16,
            title_len: u32,
            message: *const u16,
            message_len: u32,
            style: u32,
            timeout: u32,
            response: *mut u32,
            wait: i32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn WTSGetActiveConsoleSessionId() -> u32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// Registers the event source `nasdisk` (needs administrator rights).
    pub fn register_source() -> io::Result<()> {
        let key = wide(r"SYSTEM\CurrentControlSet\Services\EventLog\Application\nasdisk");
        let mut h = 0isize;
        // SAFETY: valid strings and out-pointers; the key is closed below.
        let r = unsafe {
            RegCreateKeyExW(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, null(), 0, KEY_SET_VALUE, null(), &mut h, null_mut())
        };
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r));
        }
        let file = wide(r"%SystemRoot%\System32\EventCreate.exe");
        let types: u32 = 7;
        let set = |name: &str, kind: u32, data: &[u8]| {
            let n = wide(name);
            // SAFETY: `data` is valid for its length.
            match unsafe { RegSetValueExW(h, n.as_ptr(), 0, kind, data.as_ptr(), data.len() as u32) } {
                0 => Ok(()),
                e => Err(io::Error::from_raw_os_error(e)),
            }
        };
        // SAFETY: the UTF-16 file name viewed as its bytes.
        let file_bytes = unsafe { std::slice::from_raw_parts(file.as_ptr().cast::<u8>(), file.len() * 2) };
        // CustomSource marks it as eventcreate's kind of source, which
        // eventcreate.exe itself also writes events for.
        let result = set("EventMessageFile", REG_EXPAND_SZ, file_bytes)
            .and_then(|_| set("TypesSupported", REG_DWORD, &types.to_le_bytes()))
            .and_then(|_| set("CustomSource", REG_DWORD, &1u32.to_le_bytes()));
        // SAFETY: closes the key opened above.
        unsafe { RegCloseKey(h) };
        result
    }

    static SOURCE: AtomicUsize = AtomicUsize::new(0);

    /// Starts writing events (the service calls this once).
    pub fn open_event_log() {
        let name = wide("nasdisk");
        // SAFETY: a valid source name; the handle stays open for the life
        // of the process.
        let h = unsafe { RegisterEventSourceW(null(), name.as_ptr()) };
        SOURCE.store(h as usize, Ordering::SeqCst);
    }

    /// Writes an event, if the event log was opened.
    pub fn report(level: Level, id: u32, text: &str) {
        let h = SOURCE.load(Ordering::SeqCst);
        if h == 0 {
            return;
        }
        let kind = match level {
            Level::Info => EVENTLOG_INFORMATION_TYPE,
            Level::Warning => EVENTLOG_WARNING_TYPE,
            Level::Error => EVENTLOG_ERROR_TYPE,
        };
        // An event's text is limited to 31,839 characters.
        let t: String = text.chars().take(30_000).collect();
        let w = wide(&t);
        let texts = [w.as_ptr()];
        // SAFETY: one valid string; no binary data.
        unsafe { ReportEventW(h as *mut c_void, kind, 0, id, null(), 1, 0, texts.as_ptr(), null()) };
    }

    /// Warnings and errors from the log that also go to the event log: at
    /// most 30 an hour.
    static LOGGED: Mutex<(Option<Instant>, u32, u32)> = Mutex::new((None, 0, 0));

    /// Sends a warning or error log line to the event log, within the
    /// hourly allowance.
    pub fn report_log_line(level: Level, text: &str) {
        let mut g = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if g.0.is_none_or_old(now) {
            let dropped = g.2;
            *g = (Some(now), 0, 0);
            if dropped > 0 {
                report(
                    Level::Warning,
                    super::WARNING,
                    &format!("{dropped} more warning(s) in the last hour are only in the nasdisk log file"),
                );
            }
        }
        if g.1 >= 30 {
            g.2 += 1;
            return;
        }
        g.1 += 1;
        drop(g);
        report(level, if level == Level::Error { super::ERROR } else { super::WARNING }, text);
    }

    trait HourOld {
        fn is_none_or_old(&self, now: Instant) -> bool;
    }

    impl HourOld for Option<Instant> {
        fn is_none_or_old(&self, now: Instant) -> bool {
            match self {
                Some(t) => now.duration_since(*t) >= Duration::from_secs(3600),
                None => true,
            }
        }
    }

    /// Opens a message box in the console session, if someone is signed in
    /// there, without waiting for it to be closed.
    pub fn alert(level: Level, text: &str) -> bool {
        // SAFETY: no arguments.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if session == NO_CONSOLE_SESSION {
            return false;
        }
        let title = wide("nasdisk");
        let msg = wide(text);
        let icon = match level {
            Level::Info => MB_ICONINFORMATION,
            Level::Warning => MB_ICONWARNING,
            Level::Error => MB_ICONERROR,
        };
        let mut response = 0u32;
        // SAFETY: lengths in bytes, without the terminating NUL.
        let ok = unsafe {
            WTSSendMessageW(
                null_mut(),
                session,
                title.as_ptr(),
                ((title.len() - 1) * 2) as u32,
                msg.as_ptr(),
                ((msg.len() - 1) * 2) as u32,
                MB_OK | icon | MB_SETFOREGROUND | MB_TOPMOST,
                0,
                &mut response,
                0,
            )
        };
        ok != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasdisk_engine::LogStats;

    fn link(state: LinkState, secs: u64) -> LinkStatus {
        LinkStatus {
            state,
            duration: Duration::from_secs(secs),
            reason: "timed out".into(),
            outages: 1,
            abandoned: 0,
            timeouts: 0,
            connection_checks: 0,
            connection_check_time: Duration::ZERO,
        }
    }

    fn stats(used_pct: u64) -> Stats {
        Stats { log: LogStats { size: 100 << 20, used: used_pct << 20, ..LogStats::default() }, ..Stats::default() }
    }

    #[test]
    fn alerts_fire_once_per_episode_and_hour() {
        let mut a = Alerts::new();
        let t0 = Instant::now();
        let up = link(LinkState::Up, 100);
        assert!(a.check(&stats(80), &up, t0).is_empty());
        // NAS down for 10 s: too early; for 31 s with the log 60% full: fires.
        assert!(a.check(&stats(60), &link(LinkState::Down, 10), t0).is_empty());
        let fired = a.check(&stats(60), &link(LinkState::Down, 31), t0);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].0, Alert::NasDown);
        assert!(fired[0].1.contains("60% full"), "{}", fired[0].1);
        // Still down: nothing new. Then 95% full: that alert fires.
        assert!(a.check(&stats(60), &link(LinkState::Down, 40), t0).is_empty());
        let fired = a.check(&stats(95), &link(LinkState::Down, 45), t0);
        assert_eq!(fired.iter().map(|f| f.0).collect::<Vec<_>>(), vec![Alert::LogNearlyFull]);
        // Only the event log hears of a nearly full log.
        assert_eq!(
            ALERTS.iter().filter(|a| a.shows_box()).copied().collect::<Vec<_>>(),
            vec![Alert::NasDown, Alert::Fenced, Alert::CacheErrors]
        );
        assert_eq!(Alert::LogNearlyFull.level(), Level::Info);
        // Up again, then down again within the hour: quiet.
        assert!(a.check(&stats(40), &up, t0 + Duration::from_secs(60)).is_empty());
        assert!(a.check(&stats(60), &link(LinkState::Down, 31), t0 + Duration::from_secs(120)).is_empty());
        // After clearing and an hour later: fires again.
        assert!(a.check(&stats(40), &up, t0 + Duration::from_secs(3700)).is_empty());
        let fired = a.check(&stats(60), &link(LinkState::Down, 31), t0 + Duration::from_secs(3701));
        assert_eq!(fired.len(), 1);
    }

    #[test]
    fn fencing_and_cache_errors() {
        let mut a = Alerts::new();
        let t0 = Instant::now();
        let fired = a.check(&stats(0), &link(LinkState::Fenced, 0), t0);
        assert_eq!(fired.iter().map(|f| f.0).collect::<Vec<_>>(), vec![Alert::Fenced]);
        let up = link(LinkState::Up, 0);
        let mut s = stats(0);
        s.ssd_write_errors = 2;
        let fired = a.check(&s, &up, t0);
        assert_eq!(fired.iter().map(|f| f.0).collect::<Vec<_>>(), vec![Alert::CacheErrors]);
        assert!(fired[0].1.contains("2 new I/O error(s)"));
        // No new errors: the condition clears; more errors within the hour: quiet.
        assert!(a.check(&s, &up, t0).is_empty());
        s.ssd_read_errors = 1;
        assert!(a.check(&s, &up, t0 + Duration::from_secs(10)).is_empty());
        // A write-through cache (no log) never reports the log.
        let mut wt = Stats::default();
        wt.log.size = 0;
        assert!(a.check(&wt, &link(LinkState::Down, 100), t0).is_empty());
    }
}
