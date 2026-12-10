//! Ctrl+C, console close and SIGTERM handling: they set a flag that the
//! main thread polls, and wait (on Windows, briefly) for it to finish
//! shutting down.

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
