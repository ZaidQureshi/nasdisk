//! Minimal leveled logging to stderr, or to a sink the program sets (a
//! service writes its log to a file), so the crate needs no dependencies.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

/// Where log lines go instead of stderr: the level and the line, without
/// its newline.
pub type Sink = Box<dyn Fn(u8, &str) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();

/// Sends every later log line to `sink` instead of stderr. Only the first
/// call has an effect.
pub fn set_sink(sink: Sink) {
    let _ = SINK.set(sink);
}

pub const ERROR: u8 = 0;
pub const WARN: u8 = 1;
pub const INFO: u8 = 2;
pub const DEBUG: u8 = 3;
pub const TRACE: u8 = 4;

static LEVEL: AtomicU8 = AtomicU8::new(INFO);
static START: OnceLock<Instant> = OnceLock::new();

/// Sets the most verbose level that is printed.
pub fn set_level(level: u8) {
    START.get_or_init(Instant::now);
    LEVEL.store(level.min(TRACE), Ordering::Relaxed);
}

#[inline]
pub fn enabled(level: u8) -> bool {
    level <= LEVEL.load(Ordering::Relaxed)
}

#[doc(hidden)]
pub fn emit(level: u8, args: std::fmt::Arguments<'_>) {
    let tag = match level {
        ERROR => "ERROR",
        WARN => "WARN ",
        INFO => "INFO ",
        DEBUG => "DEBUG",
        _ => "TRACE",
    };
    let t = START.get_or_init(Instant::now).elapsed();
    match SINK.get() {
        Some(sink) => sink(level, &format!("{:>9.3} {} {}", t.as_secs_f64(), tag, args)),
        None => eprintln!("{:>9.3} {} {}", t.as_secs_f64(), tag, args),
    }
}

#[macro_export]
macro_rules! log_at {
    ($level:expr, $($arg:tt)*) => {
        if $crate::logging::enabled($level) {
            $crate::logging::emit($level, format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! error { ($($arg:tt)*) => { $crate::log_at!($crate::logging::ERROR, $($arg)*) }; }
#[macro_export]
macro_rules! warn { ($($arg:tt)*) => { $crate::log_at!($crate::logging::WARN, $($arg)*) }; }
#[macro_export]
macro_rules! info { ($($arg:tt)*) => { $crate::log_at!($crate::logging::INFO, $($arg)*) }; }
#[macro_export]
macro_rules! debug { ($($arg:tt)*) => { $crate::log_at!($crate::logging::DEBUG, $($arg)*) }; }
#[macro_export]
macro_rules! trace { ($($arg:tt)*) => { $crate::log_at!($crate::logging::TRACE, $($arg)*) }; }
