//! Ctrl+C, console close and SIGTERM handling: they set a flag that the
//! main thread polls, and wait (on Windows, briefly) for it to finish
//! shutting down. On Windows `nasdisk stop` sets a named event that does the
//! same.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);
static DONE: AtomicBool = AtomicBool::new(false);

/// Whether a stop was requested.
pub fn requested() -> bool {
    STOP.load(Ordering::SeqCst)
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

#[cfg(unix)]
pub fn install() {
    extern "C" fn on_signal(_: i32) {
        STOP.store(true, Ordering::SeqCst);
    }
    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    let handler = on_signal as extern "C" fn(i32) as usize;
    // SAFETY: the handler only stores to an atomic, which is
    // async-signal-safe.
    unsafe {
        signal(SIGINT, handler);
        signal(SIGTERM, handler);
    }
}

#[cfg(windows)]
pub fn install() {
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    extern "system" fn on_ctrl(kind: u32) -> i32 {
        STOP.store(true, Ordering::SeqCst);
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
        .spawn(move || {
            // SAFETY: the handle stays open for the life of the process.
            unsafe { event::WaitForSingleObject(h as event::Handle, event::INFINITE) };
            STOP.store(true, Ordering::SeqCst);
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
