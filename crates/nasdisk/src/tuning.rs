//! Process-wide switches for speed tests: the timer resolution Windows
//! keeps while the disk is served, and the process priority.
//!
//! Windows wakes timed waits on its clock tick, 15.6 ms by default. Games
//! and browsers often ask for 1 ms while they run, which changes how long
//! such waits take anywhere in the system, so it is something to measure.

use crate::config::{Config, Priority};
use iscsi_target::{info, warn};

/// Keeps the switches applied; dropping it ends the timer request.
pub struct Tuning {
    timer_ms: u32,
}

/// Applies the switches in `cfg` until the result is dropped.
pub fn apply(cfg: &Config) -> Tuning {
    let mut timer_ms = 0;
    if cfg.timer_resolution > 0 {
        match imp::begin_timer(cfg.timer_resolution) {
            Ok(()) => {
                info!("asked Windows for a {} ms timer resolution while serving", cfg.timer_resolution);
                timer_ms = cfg.timer_resolution;
            }
            Err(e) => warn!("cannot set the timer resolution to {} ms: {e}", cfg.timer_resolution),
        }
    }
    if cfg.priority != Priority::Normal {
        match imp::set_priority(cfg.priority) {
            Ok(()) => info!("running at {} priority", cfg.priority.name()),
            Err(e) => warn!("cannot set the process priority to {}: {e}", cfg.priority.name()),
        }
    }
    Tuning { timer_ms }
}

impl Drop for Tuning {
    fn drop(&mut self) {
        if self.timer_ms > 0 {
            imp::end_timer(self.timer_ms);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use crate::config::Priority;

    pub fn begin_timer(_: u32) -> Result<(), String> {
        Err("only on Windows".into())
    }

    pub fn end_timer(_: u32) {}

    pub fn set_priority(_: Priority) -> Result<(), String> {
        Err("only on Windows".into())
    }
}

#[cfg(windows)]
mod imp {
    use crate::config::Priority;
    use std::ffi::c_void;

    #[link(name = "winmm")]
    extern "system" {
        fn timeBeginPeriod(ms: u32) -> u32;
        fn timeEndPeriod(ms: u32) -> u32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn SetPriorityClass(process: *mut c_void, class: u32) -> i32;
        fn SetProcessInformation(process: *mut c_void, class: i32, info: *const c_void, size: u32) -> i32;
    }

    /// PROCESS_INFORMATION_CLASS ProcessPowerThrottling.
    const PROCESS_POWER_THROTTLING: i32 = 4;
    const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
    const PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION: u32 = 0x4;

    /// PROCESS_POWER_THROTTLING_STATE.
    #[repr(C)]
    struct PowerThrottling {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }

    pub fn begin_timer(ms: u32) -> Result<(), String> {
        // Windows 11 may ignore the request of a process it finds hidden;
        // this keeps it honoured (the flag controlled, its state off).
        let t = PowerThrottling {
            version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            control_mask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            state_mask: 0,
        };
        // SAFETY: the pseudo handle of this process and a valid structure
        // of the size given. Failing only leaves Windows' default policy.
        unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                PROCESS_POWER_THROTTLING,
                (&t as *const PowerThrottling).cast(),
                std::mem::size_of::<PowerThrottling>() as u32,
            );
        }
        // SAFETY: no pointers involved.
        match unsafe { timeBeginPeriod(ms) } {
            0 => Ok(()),
            e => Err(format!("timeBeginPeriod returned {e}")),
        }
    }

    pub fn end_timer(ms: u32) {
        // SAFETY: no pointers; pairs with a successful timeBeginPeriod.
        unsafe { timeEndPeriod(ms) };
    }

    pub fn set_priority(p: Priority) -> Result<(), String> {
        let class = match p {
            Priority::Normal => 0x20,        // NORMAL_PRIORITY_CLASS
            Priority::AboveNormal => 0x8000, // ABOVE_NORMAL_PRIORITY_CLASS
            Priority::High => 0x80,          // HIGH_PRIORITY_CLASS
        };
        // SAFETY: the pseudo handle of this process.
        if unsafe { SetPriorityClass(GetCurrentProcess(), class) } != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().to_string())
        }
    }
}
