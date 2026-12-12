//! Stop requests: Ctrl+C, console close and signals, `nasdisk stop` (a
//! named event on Windows, a signal elsewhere), the Service Control Manager
//! and systemd. They record a request that the main thread polls; the
//! console handlers wait (on Windows, briefly) for it to finish shutting
//! down.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

/// What was asked for. A stronger request replaces a weaker one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    /// Write everything back, release the volume, then stop.
    Detach = 1,
    /// Stop serving, but leave the device attached for the next serve to
    /// take back: the Linux service restarts in place this way, so that a
    /// new binary takes over without an unmount.
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    Restart = 2,
    Stop = 3,
    /// The system is shutting down: stop now, whatever holds the drive.
    Shutdown = 4,
}

/// How a serve takes signals: SIGTERM asks a console serve to stop, and
/// tells a service that the system is shutting down (systemd refuses a
/// manual stop of the unit).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Console,
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    Service,
}

/// The pending request (a `Reason`), or 0.
static STOP: AtomicU8 = AtomicU8::new(0);
static DONE: AtomicBool = AtomicBool::new(false);

/// Asks the main thread to stop, detach or shut down.
pub fn request(r: Reason) {
    STOP.fetch_max(r as u8, Ordering::SeqCst);
}

/// The pending request, if any.
pub fn reason() -> Option<Reason> {
    match STOP.load(Ordering::SeqCst) {
        0 => None,
        1 => Some(Reason::Detach),
        2 => Some(Reason::Restart),
        3 => Some(Reason::Stop),
        _ => Some(Reason::Shutdown),
    }
}

/// Forgets a request that was refused or taken up, unless a stronger one
/// came meanwhile.
pub fn clear(r: Reason) {
    let _ = STOP.compare_exchange(r as u8, 0, Ordering::SeqCst, Ordering::SeqCst);
}

/// Whether a request is pending.
pub fn requested() -> bool {
    STOP.load(Ordering::SeqCst) != 0
}

/// Tells a waiting console handler that shutdown has finished.
pub fn finished() {
    DONE.store(true, Ordering::SeqCst);
}

/// Sleeps up to `d`, waking early when a stop is requested.
pub fn sleep(d: Duration) {
    let step = Duration::from_millis(100);
    let mut left = d;
    while !requested() && !left.is_zero() {
        let s = left.min(step);
        std::thread::sleep(s);
        left -= s;
    }
}

/// Signal numbers that differ between Linux and the BSDs (macOS).
#[cfg(unix)]
mod sig {
    pub const SIGHUP: i32 = 1;
    pub const SIGINT: i32 = 2;
    pub const SIGTERM: i32 = 15;
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    pub const SIGUSR1: i32 = 30;
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    pub const SIGUSR2: i32 = 31;
    #[cfg(not(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd")))]
    pub const SIGUSR1: i32 = 10;
    #[cfg(not(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd")))]
    pub const SIGUSR2: i32 = 12;
}

/// SIGINT and SIGUSR2 (`nasdisk stop`) stop; SIGUSR1 (`nasdisk detach`)
/// detaches. SIGTERM stops a console serve, and shuts a service down. A
/// service also takes SIGHUP (`nasdisk service restart`): restart in place.
#[cfg(unix)]
pub fn install(mode: Mode) {
    extern "C" fn on_stop(_: i32) {
        request(Reason::Stop);
    }
    extern "C" fn on_detach(_: i32) {
        request(Reason::Detach);
    }
    extern "C" fn on_shutdown(_: i32) {
        request(Reason::Shutdown);
    }
    extern "C" fn on_restart(_: i32) {
        request(Reason::Restart);
    }
    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    let h = |f: extern "C" fn(i32)| f as usize;
    // SAFETY: the handlers only store to an atomic, which is
    // async-signal-safe.
    unsafe {
        signal(sig::SIGINT, h(on_stop));
        signal(sig::SIGUSR2, h(on_stop));
        signal(sig::SIGUSR1, h(on_detach));
        signal(sig::SIGTERM, if mode == Mode::Service { h(on_shutdown) } else { h(on_stop) });
        if mode == Mode::Service {
            signal(sig::SIGHUP, h(on_restart));
        }
    }
}

/// Signals the `nasdisk serve` of this configuration: SIGUSR2 to stop,
/// SIGUSR1 to detach, SIGHUP to restart in place. Returns false if none is
/// running. The process is the
/// one the status file names, and it must hold the cache's lock (on Linux
/// it must also be a nasdisk serve), so a stale status file never gets
/// another process signalled.
#[cfg(unix)]
pub fn signal_serve(cfg: &crate::config::Config, r: Reason) -> Result<bool, String> {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    match crate::lock::lock_cache(cfg) {
        Ok(_) => return Ok(false),
        Err(e) if e.contains("in use") => {}
        Err(e) if e.contains("os error 13") => return Err(format!("{e}; run this as the user serve runs as")),
        Err(e) => return Err(e),
    }
    let st = crate::status::read_status(&cfg.status_path)
        .map_err(|e| format!("a nasdisk process holds the cache, but its status file is unreadable: {e}"))?;
    let pid: i32 = st
        .get("pid")
        .and_then(|p| p.parse().ok())
        .ok_or("a nasdisk process holds the cache, but its status file names no process")?;
    #[cfg(target_os = "linux")]
    {
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let args: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
        let is_serve = args.first().is_some_and(|a| a.ends_with(b"nasdisk"))
            && args.iter().any(|a| *a == b"serve" || *a == b"service-run");
        if !is_serve {
            return Err(format!(
                "process {pid}, which the status file names, is not a nasdisk serve; the cache is held by another \
                 nasdisk command"
            ));
        }
    }
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn proc_pidpath(pid: i32, buf: *mut std::ffi::c_void, size: u32) -> i32;
        }
        let mut path = [0u8; 4096];
        // SAFETY: a buffer of the size passed (PROC_PIDPATHINFO_MAXSIZE).
        let n = unsafe { proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        if n > 0 && !path[..n as usize].ends_with(b"/nasdisk") {
            return Err(format!(
                "process {pid}, which the status file names, is not nasdisk; the cache is held by another program"
            ));
        }
    }
    let sig = match r {
        Reason::Detach => sig::SIGUSR1,
        Reason::Restart => sig::SIGHUP,
        Reason::Stop | Reason::Shutdown => sig::SIGUSR2,
    };
    // SAFETY: kill(2) with plain integers.
    if unsafe { kill(pid, sig) } != 0 {
        let e = std::io::Error::last_os_error();
        let hint =
            if e.kind() == std::io::ErrorKind::PermissionDenied { "; run this as the user serve runs as" } else { "" };
        return Err(format!("cannot signal process {pid}: {e}{hint}"));
    }
    Ok(true)
}

#[cfg(windows)]
pub fn install(_mode: Mode) {
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    extern "system" fn on_ctrl(kind: u32) -> i32 {
        request(Reason::Stop);
        if matches!(kind, CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT) {
            // Windows ends the process when this returns: give the main
            // thread time to save the cache map first.
            for _ in 0..45 {
                if DONE.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        1
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }
    // SAFETY: registers a handler with the right signature.
    unsafe {
        SetConsoleCtrlHandler(Some(on_ctrl), 1);
    }
}

#[cfg(windows)]
mod event {
    use std::ffi::c_void;

    pub type Handle = *mut c_void;
    pub const EVENT_MODIFY_STATE: u32 = 2;
    pub const ERROR_FILE_NOT_FOUND: u32 = 2;
    pub const ERROR_ALREADY_EXISTS: u32 = 183;
    pub const INFINITE: u32 = u32::MAX;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateEventW(attributes: *const c_void, manual_reset: i32, initial: i32, name: *const u16) -> Handle;
        pub fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> Handle;
        pub fn SetEvent(event: Handle) -> i32;
        pub fn ResetEvent(event: Handle) -> i32;
        pub fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
        pub fn CloseHandle(handle: Handle) -> i32;
        pub fn GetLastError() -> u32;
    }

    pub fn name(disk: &str) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        std::ffi::OsStr::new(&format!("Global\\nasdisk-stop-{disk}")).encode_wide().chain([0]).collect()
    }
}

/// Lets `nasdisk stop` end this process: a thread waits on an event named
/// after the disk. Only administrators can open it.
#[cfg(windows)]
pub fn listen_for_stop(disk: &str) -> Result<(), String> {
    let name = event::name(disk);
    // SAFETY: a NUL-terminated name and default security.
    let (h, err) = unsafe { (event::CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()), event::GetLastError()) };
    if h.is_null() {
        return Err(format!("cannot create the stop event: {}", std::io::Error::from_raw_os_error(err as i32)));
    }
    if err == event::ERROR_ALREADY_EXISTS {
        // SAFETY: closes the handle just opened.
        unsafe { event::CloseHandle(h) };
        return Err(format!("another nasdisk serve for the disk named {disk:?} is running"));
    }
    let h = h as usize;
    std::thread::Builder::new()
        .name("stop-event".into())
        .spawn(move || loop {
            // SAFETY: the handle stays open for the life of the process.
            // Reset after each request, so that a stop that was refused
            // (the drive was in use) can be asked for again.
            unsafe {
                event::WaitForSingleObject(h as event::Handle, event::INFINITE);
                event::ResetEvent(h as event::Handle);
            }
            request(Reason::Stop);
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Asks the `nasdisk serve` of the disk named `disk` to stop. Returns false
/// if none is running.
#[cfg(windows)]
pub fn request_stop(disk: &str) -> Result<bool, String> {
    let name = event::name(disk);
    // SAFETY: a NUL-terminated name.
    let (h, err) = unsafe { (event::OpenEventW(event::EVENT_MODIFY_STATE, 0, name.as_ptr()), event::GetLastError()) };
    if h.is_null() {
        if err == event::ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        return Err(format!("cannot open the stop event: {}", std::io::Error::from_raw_os_error(err as i32)));
    }
    // SAFETY: h is a valid event handle, closed right after.
    unsafe {
        event::SetEvent(h);
        event::CloseHandle(h);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stronger_requests_win_and_clear_only_their_own() {
        assert_eq!(reason(), None);
        request(Reason::Detach);
        assert_eq!(reason(), Some(Reason::Detach));
        request(Reason::Stop);
        request(Reason::Detach);
        assert_eq!(reason(), Some(Reason::Stop));
        clear(Reason::Detach);
        assert_eq!(reason(), Some(Reason::Stop));
        clear(Reason::Stop);
        assert!(!requested());
        request(Reason::Shutdown);
        request(Reason::Stop);
        assert_eq!(reason(), Some(Reason::Shutdown));
        clear(Reason::Shutdown);
        assert_eq!(reason(), None);
        request(Reason::Restart);
        request(Reason::Detach);
        assert_eq!(reason(), Some(Reason::Restart));
        request(Reason::Stop);
        assert_eq!(reason(), Some(Reason::Stop));
        clear(Reason::Stop);
    }
}
