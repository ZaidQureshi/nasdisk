//! The Windows service (Windows only): `nasdisk service install`,
//! `uninstall` and `start`, the Service Control Manager's entry point
//! (`nasdisk service-run`), and the stop and detach requests that
//! `nasdisk stop` and `nasdisk detach` send it. See docs/hardening.md,
//! sections 5 and 6.

use crate::admin::parse_args;
use crate::config::Config;
use crate::drive::{Drive, NasLoginState};
use crate::drives::{config_arg, split_command_line, Installed};
use crate::events::{self, Alerts, Level};
use crate::serve::{self, Cx, Host};
use crate::shutdown::{self, Reason};
use crate::status::{self, fmt_log_time, read_status, unix, unix_ms, State};
use crate::value;
use iscsi_target::{error, info, logging, warn};
use std::cell::Cell;
use std::ffi::{c_void, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

type Handle = *mut c_void;

const SC_MANAGER_CONNECT: u32 = 0x1;
const SC_MANAGER_CREATE_SERVICE: u32 = 0x2;
const SC_MANAGER_ENUMERATE_SERVICE: u32 = 0x4;
const SERVICE_QUERY_CONFIG: u32 = 0x1;
const SERVICE_CHANGE_CONFIG: u32 = 0x2;
const SERVICE_NO_CHANGE: u32 = 0xFFFF_FFFF;
const SERVICE_DEMAND_START: u32 = 3;
const SERVICE_WIN32: u32 = 0x30;
const SERVICE_STATE_ALL: u32 = 3;
const SC_ENUM_PROCESS_INFO: u32 = 0;
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
const ERROR_MORE_DATA: i32 = 234;
const SERVICE_QUERY_STATUS: u32 = 0x4;
const SERVICE_START: u32 = 0x10;
const SERVICE_USER_DEFINED_CONTROL: u32 = 0x100;
const SERVICE_ALL_ACCESS: u32 = 0xF01FF;
const DELETE: u32 = 0x10000;
const READ_CONTROL: u32 = 0x2_0000;
const WRITE_DAC: u32 = 0x4_0000;
const DACL_SECURITY_INFORMATION: u32 = 0x4;
const SDDL_REVISION_1: u32 = 1;
const SERVICE_WIN32_OWN_PROCESS: u32 = 0x10;
const SERVICE_AUTO_START: u32 = 2;
const SERVICE_ERROR_NORMAL: u32 = 1;
const SERVICE_STOPPED: u32 = 1;
const SERVICE_START_PENDING: u32 = 2;
const SERVICE_STOP_PENDING: u32 = 3;
const SERVICE_RUNNING: u32 = 4;
const SERVICE_ACCEPT_PRESHUTDOWN: u32 = 0x100;
const SERVICE_CONTROL_INTERROGATE: u32 = 4;
const SERVICE_CONTROL_PRESHUTDOWN: u32 = 0xF;
const SERVICE_CONFIG_DESCRIPTION: u32 = 1;
const SERVICE_CONFIG_FAILURE_ACTIONS: u32 = 2;
const SERVICE_CONFIG_FAILURE_ACTIONS_FLAG: u32 = 4;
const SERVICE_CONFIG_PRESHUTDOWN_INFO: u32 = 7;
const SC_ACTION_RESTART: u32 = 1;
const SC_STATUS_PROCESS_INFO: u32 = 0;
const NO_ERROR: u32 = 0;
const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_SERVICE_CANNOT_ACCEPT_CTRL: i32 = 1061;
const ERROR_SERVICE_NOT_ACTIVE: i32 = 1062;
const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: i32 = 1063;
const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;
const ERROR_SERVICE_EXISTS: i32 = 1073;

/// Our own service controls. The service does not accept Windows' own
/// stop: once the Service Control Manager has sent a service
/// `SERVICE_CONTROL_STOP`, it sends it no other control, so a service that
/// refused a stop (the drive was in use) and kept running would never get
/// its preshutdown notification. `nasdisk stop` sends `CONTROL_STOP`
/// instead, which can be refused and asked again.
const CONTROL_DETACH: u32 = 128;
const CONTROL_TEST_ALERT: u32 = 129;
const CONTROL_STOP: u32 = 130;

/// The preshutdown allowance asked for, and how soon a crashed service is
/// started again.
const PRESHUTDOWN_MS: u32 = 60_000;
const RESTART_MS: u32 = 5_000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ServiceStatus {
    service_type: u32,
    current_state: u32,
    controls_accepted: u32,
    win32_exit_code: u32,
    service_specific_exit_code: u32,
    check_point: u32,
    wait_hint: u32,
}

#[repr(C)]
struct ServiceTableEntry {
    name: *mut u16,
    proc_: Option<extern "system" fn(u32, *mut *mut u16)>,
}

#[repr(C)]
struct ScAction {
    kind: u32,
    delay: u32,
}

#[repr(C)]
struct FailureActions {
    reset_period: u32,
    reboot_message: *const u16,
    command: *const u16,
    count: u32,
    actions: *const ScAction,
}

/// ENUM_SERVICE_STATUS_PROCESSW.
#[repr(C)]
struct EnumServiceStatusProcess {
    name: *const u16,
    display_name: *const u16,
    service_type: u32,
    current_state: u32,
    controls_accepted: u32,
    win32_exit_code: u32,
    service_specific_exit_code: u32,
    check_point: u32,
    wait_hint: u32,
    process_id: u32,
    service_flags: u32,
}

/// QUERY_SERVICE_CONFIGW.
#[repr(C)]
struct QueryServiceConfig {
    service_type: u32,
    start_type: u32,
    error_control: u32,
    binary_path: *const u16,
    load_order_group: *const u16,
    tag_id: u32,
    dependencies: *const u16,
    service_start_name: *const u16,
    display_name: *const u16,
}

type HandlerEx = extern "system" fn(u32, u32, *mut c_void, *mut c_void) -> u32;

#[link(name = "advapi32")]
extern "system" {
    fn OpenSCManagerW(machine: *const u16, database: *const u16, access: u32) -> Handle;
    fn CreateServiceW(
        scm: Handle,
        name: *const u16,
        display: *const u16,
        access: u32,
        kind: u32,
        start: u32,
        error_control: u32,
        binary: *const u16,
        group: *const u16,
        tag: *mut u32,
        dependencies: *const u16,
        account: *const u16,
        password: *const u16,
    ) -> Handle;
    fn OpenServiceW(scm: Handle, name: *const u16, access: u32) -> Handle;
    fn ChangeServiceConfigW(
        service: Handle,
        kind: u32,
        start: u32,
        error_control: u32,
        binary: *const u16,
        group: *const u16,
        tag: *mut u32,
        dependencies: *const u16,
        account: *const u16,
        password: *const u16,
        display: *const u16,
    ) -> i32;
    fn ChangeServiceConfig2W(service: Handle, level: u32, info: *const c_void) -> i32;
    fn DeleteService(service: Handle) -> i32;
    fn StartServiceW(service: Handle, argc: u32, argv: *const *const u16) -> i32;
    fn ControlService(service: Handle, control: u32, status: *mut ServiceStatus) -> i32;
    fn QueryServiceStatusEx(service: Handle, level: u32, buf: *mut u8, size: u32, needed: *mut u32) -> i32;
    fn EnumServicesStatusExW(
        scm: Handle,
        level: u32,
        kind: u32,
        state: u32,
        buf: *mut u8,
        size: u32,
        needed: *mut u32,
        returned: *mut u32,
        resume: *mut u32,
        group: *const u16,
    ) -> i32;
    fn QueryServiceConfigW(service: Handle, config: *mut QueryServiceConfig, size: u32, needed: *mut u32) -> i32;
    fn CloseServiceHandle(h: Handle) -> i32;
    fn StartServiceCtrlDispatcherW(table: *const ServiceTableEntry) -> i32;
    fn RegisterServiceCtrlHandlerExW(name: *const u16, handler: HandlerEx, context: *mut c_void) -> Handle;
    fn SetServiceStatus(h: Handle, status: *const ServiceStatus) -> i32;
    fn QueryServiceObjectSecurity(service: Handle, info: u32, sd: *mut c_void, size: u32, needed: *mut u32) -> i32;
    fn SetServiceObjectSecurity(service: Handle, info: u32, sd: *const c_void) -> i32;
    fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
        sd: *const c_void,
        revision: u32,
        info: u32,
        text: *mut *mut u16,
        len: *mut u32,
    ) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        sd: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
}

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

struct Sc(Handle);

impl Drop for Sc {
    fn drop(&mut self) {
        // SAFETY: a handle from OpenSCManagerW, OpenServiceW or
        // CreateServiceW, closed once.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn scm(access: u32) -> Result<Sc, String> {
    // SAFETY: null machine and database name the local, active database.
    let h = unsafe { OpenSCManagerW(null(), null(), access) };
    if h.is_null() {
        let e = io::Error::last_os_error();
        return Err(format!("cannot open the Service Control Manager: {e} (run this as administrator)"));
    }
    Ok(Sc(h))
}

/// The service's name for a configuration.
pub(crate) fn service_name(cfg: &Config) -> String {
    format!("nasdisk-{}", cfg.name)
}

/// Opens the configuration's service; `None` if it is not installed.
fn open_service(cfg: &Config, access: u32) -> Result<Option<Sc>, String> {
    let m = scm(SC_MANAGER_CONNECT)?;
    let name = wide(service_name(cfg));
    // SAFETY: a valid manager handle and name.
    let h = unsafe { OpenServiceW(m.0, name.as_ptr(), access) };
    if h.is_null() {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) {
            return Ok(None);
        }
        return Err(format!("cannot open the service {}: {e}", service_name(cfg)));
    }
    Ok(Some(Sc(h)))
}

/// The service's state and process id.
fn query(s: &Sc) -> Result<(u32, u32), String> {
    let mut b = [0u8; 36];
    let mut need = 0u32;
    // SAFETY: SERVICE_STATUS_PROCESS is 36 bytes.
    if unsafe { QueryServiceStatusEx(s.0, SC_STATUS_PROCESS_INFO, b.as_mut_ptr(), 36, &mut need) } == 0 {
        return Err(format!("cannot query the service: {}", io::Error::last_os_error()));
    }
    let le = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    Ok((le(4), le(28)))
}

fn state_name(state: u32) -> &'static str {
    match state {
        SERVICE_STOPPED => "stopped",
        SERVICE_START_PENDING => "starting",
        SERVICE_STOP_PENDING => "stopping",
        SERVICE_RUNNING => "running",
        _ => "changing state",
    }
}

/// The service's state for `nasdisk status`.
pub(crate) fn describe(cfg: &Config) -> Option<String> {
    let s = open_service(cfg, SERVICE_QUERY_STATUS).ok()?;
    let Some(s) = s else { return Some(format!("{} is not installed", service_name(cfg))) };
    let (state, pid) = query(&s).ok()?;
    Some(match state {
        SERVICE_STOPPED => format!("{} is stopped", service_name(cfg)),
        _ => format!("{} is {} (process {pid})", service_name(cfg), state_name(state)),
    })
}

/// A NUL-terminated UTF-16 string from Windows.
///
/// # Safety
///
/// `p` is null or points to a NUL-terminated string.
unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
}

/// The nasdisk services (`nasdisk-NAME`): their names, states and
/// processes. Needs no administrator rights.
fn nasdisk_services(m: &Sc) -> Result<Vec<(String, u32, u32)>, String> {
    // ENUM_SERVICE_STATUS_PROCESSW holds pointers: an 8-byte aligned buffer.
    let mut buf = vec![0u64; 8 << 10];
    let mut resume = 0u32;
    let mut out = Vec::new();
    loop {
        let (mut need, mut count) = (0u32, 0u32);
        // SAFETY: the buffer's length in bytes is passed; resume carries on
        // where a call that ran out of room stopped.
        let ok = unsafe {
            EnumServicesStatusExW(
                m.0,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_STATE_ALL,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut need,
                &mut count,
                &mut resume,
                null(),
            )
        };
        let more = ok == 0;
        if more {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_MORE_DATA) {
                return Err(format!("cannot list the services: {e}"));
            }
        }
        // SAFETY: Windows wrote `count` entries at the start of the buffer,
        // their strings after them.
        let entries =
            unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<EnumServiceStatusProcess>(), count as usize) };
        for e in entries {
            // SAFETY: the name is a NUL-terminated string in the buffer.
            let name = unsafe { from_wide(e.name) };
            if name.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("nasdisk-")) && name.len() > 8 {
                out.push((name, e.current_state, e.process_id));
            }
        }
        if !more {
            return Ok(out);
        }
        if need as usize > buf.len() * 8 {
            buf = vec![0u64; need as usize / 8 + 1];
        }
    }
}

/// A service's start type and command line.
fn service_config(s: &Sc) -> Result<(u32, String), String> {
    let mut need = 0u32;
    // SAFETY: a null buffer of size 0 asks for the size needed.
    if unsafe { QueryServiceConfigW(s.0, null_mut(), 0, &mut need) } == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER) {
            return Err(format!("cannot read the service's configuration: {e}"));
        }
    }
    let mut buf = vec![0u64; need as usize / 8 + 1];
    // SAFETY: the buffer is 8-byte aligned and its length is passed.
    if unsafe { QueryServiceConfigW(s.0, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut need) } == 0 {
        return Err(format!("cannot read the service's configuration: {}", io::Error::last_os_error()));
    }
    // SAFETY: Windows filled the structure at the start of the buffer.
    let c = unsafe { &*buf.as_ptr().cast::<QueryServiceConfig>() };
    // SAFETY: the path is a NUL-terminated string in the buffer.
    Ok((c.start_type, unsafe { from_wide(c.binary_path) }))
}

/// The drives installed as Windows services, for `nasdisk drives`. Needs no
/// administrator rights.
pub(crate) fn installed() -> Result<Vec<Installed>, String> {
    let m = scm(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    let mut out = Vec::new();
    for (service, state, pid) in nasdisk_services(&m)? {
        let wname = wide(&service);
        // SAFETY: a valid manager handle and name.
        let h = unsafe { OpenServiceW(m.0, wname.as_ptr(), SERVICE_QUERY_CONFIG) };
        let (at_boot, config) = if h.is_null() {
            (None, None)
        } else {
            match service_config(&Sc(h)) {
                Ok((start, cmd)) => (Some(start == SERVICE_AUTO_START), config_arg(&split_command_line(&cmd))),
                Err(_) => (None, None),
            }
        };
        out.push(Installed {
            name: service[8..].to_ascii_lowercase(),
            state: match state {
                SERVICE_STOPPED => "stopped",
                SERVICE_START_PENDING => "starting",
                SERVICE_STOP_PENDING => "stopping",
                SERVICE_RUNNING => "running",
                _ => "unknown",
            },
            pid: (state != SERVICE_STOPPED && pid != 0).then_some(pid),
            at_boot,
            config,
            service,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

// ------------------------------------------------------------- install --

/// `nasdisk service install|uninstall|start|test-alert`.
pub fn command(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("install") => install(&args[1..]),
        Some("uninstall") => uninstall(&args[1..]),
        Some("start") => start(&args[1..]),
        Some("test-alert") => {
            let cfg = parse_args(&args[1..], |_, _| Ok(false))?;
            control(&cfg, CONTROL_TEST_ALERT)?;
            println!("Asked {} to show a test alert.", service_name(&cfg));
            Ok(())
        }
        _ => Err("service needs install, uninstall, start or test-alert".into()),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn install(args: &[String]) -> Result<(), String> {
    let mut start_after = false;
    let cfg = parse_args(args, |a, _| {
        Ok(match a {
            "--start" => {
                start_after = true;
                true
            }
            _ => false,
        })
    })?;
    let name = service_name(&cfg);
    if let Some(s) = open_service(&cfg, SERVICE_QUERY_STATUS)? {
        let (state, _) = query(&s)?;
        if state != SERVICE_STOPPED {
            return Err(format!(
                "{name} is {}; stop it first (nasdisk stop -c {})",
                state_name(state),
                cfg.file.display()
            ));
        }
    }
    let config = std::path::absolute(&cfg.file).map_err(|e| format!("{}: {e}", cfg.file.display()))?;
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program's path: {e}"))?;
    let dir =
        PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into())).join("nasdisk");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let dest = dir.join("nasdisk.exe");
    if !same_file(&exe, &dest) {
        std::fs::copy(&exe, &dest).map_err(|e| {
            format!("cannot copy the program to {} ({e}); is another nasdisk service running from it?", dest.display())
        })?;
    }
    events::register_source().map_err(|e| format!("cannot register the event log source: {e}"))?;

    let binary = wide(format!("\"{}\" service-run -c \"{}\"", dest.display(), config.display()));
    let display = wide(format!("nasdisk {}", cfg.name));
    let deps: Vec<u16> = "MSiSCSI\0\0".encode_utf16().collect();
    let m = scm(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let wname = wide(&name);
    // SAFETY: valid strings; a null account is LocalSystem.
    let mut h = unsafe {
        CreateServiceW(
            m.0,
            wname.as_ptr(),
            display.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            binary.as_ptr(),
            null(),
            null_mut(),
            deps.as_ptr(),
            null(),
            null(),
        )
    };
    let mut updated = false;
    if h.is_null() {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_SERVICE_EXISTS) {
            return Err(format!("cannot create the service {name}: {e}"));
        }
        // SAFETY: as above.
        h = unsafe { OpenServiceW(m.0, wname.as_ptr(), SERVICE_ALL_ACCESS) };
        if h.is_null() {
            return Err(format!("cannot open the service {name}: {}", io::Error::last_os_error()));
        }
        // SAFETY: valid handle and strings; null leaves the account as is.
        let ok = unsafe {
            ChangeServiceConfigW(
                h,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                binary.as_ptr(),
                null(),
                null_mut(),
                deps.as_ptr(),
                null(),
                null(),
                display.as_ptr(),
            )
        };
        if ok == 0 {
            // SAFETY: closes the handle just opened.
            unsafe { CloseServiceHandle(h) };
            return Err(format!("cannot update the service {name}: {}", io::Error::last_os_error()));
        }
        updated = true;
    }
    let s = Sc(h);
    let description = wide(format!(
        "Serves the nasdisk drive {:?}: the NAS volume cached on {}. Stop it with nasdisk stop -c \"{}\" (it \
         refuses while a program has the drive open; Windows' own Stop is off for that reason).",
        cfg.name,
        cfg.cache_path.display(),
        config.display()
    ));
    let desc_info: *const u16 = description.as_ptr();
    let preshutdown = PRESHUTDOWN_MS;
    let actions = [
        ScAction { kind: SC_ACTION_RESTART, delay: RESTART_MS },
        ScAction { kind: SC_ACTION_RESTART, delay: RESTART_MS },
        ScAction { kind: SC_ACTION_RESTART, delay: 60_000 },
    ];
    let failure = FailureActions {
        reset_period: 86_400,
        reboot_message: null(),
        command: null(),
        count: actions.len() as u32,
        actions: actions.as_ptr(),
    };
    // Only a crash restarts it: a start that fails stops with an error.
    let crashes_only: i32 = 0;
    let configs: [(u32, *const c_void, &str); 4] = [
        (SERVICE_CONFIG_DESCRIPTION, (&desc_info as *const *const u16).cast(), "description"),
        (SERVICE_CONFIG_PRESHUTDOWN_INFO, (&preshutdown as *const u32).cast(), "preshutdown allowance"),
        (SERVICE_CONFIG_FAILURE_ACTIONS, (&failure as *const FailureActions).cast(), "recovery actions"),
        (SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, (&crashes_only as *const i32).cast(), "recovery actions flag"),
    ];
    for (level, info, what) in configs {
        // SAFETY: each pointer is to the structure its level expects,
        // alive for the call.
        if unsafe { ChangeServiceConfig2W(s.0, level, info) } == 0 {
            return Err(format!("cannot set the service's {what}: {}", io::Error::last_os_error()));
        }
    }
    println!(
        "{} {name}: {}\n  runs {} as LocalSystem, starts at boot after MSiSCSI,\n  is restarted 5 s after a \
         crash, and has {} s to dismount the drive at shutdown.\n  Stop it with nasdisk stop (not the Services \
         console, whose Stop is off: it could not be refused while a program has the drive open).",
        if updated { "Updated" } else { "Installed" },
        cfg.file.display(),
        dest.display(),
        PRESHUTDOWN_MS / 1000
    );
    if start_after {
        start_service(&cfg, Duration::from_secs(180))?;
    } else {
        println!("Start it with: nasdisk service start -c {}", cfg.file.display());
    }
    Ok(())
}

fn uninstall(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    if let Some(r) = stop_service(&cfg)? {
        r?;
    }
    let Some(s) = open_service(&cfg, DELETE)? else {
        println!("{} is not installed.", service_name(&cfg));
        return Ok(());
    };
    // SAFETY: a handle with DELETE access.
    if unsafe { DeleteService(s.0) } == 0 {
        return Err(format!("cannot remove {}: {}", service_name(&cfg), io::Error::last_os_error()));
    }
    println!("Removed {}.", service_name(&cfg));
    Ok(())
}

fn start(args: &[String]) -> Result<(), String> {
    let mut wait = 180u64;
    let cfg = parse_args(args, |a, it| {
        Ok(match a {
            "--wait" => {
                wait = value(it, a)?.parse().map_err(|_| "--wait needs seconds".to_string())?;
                true
            }
            _ => false,
        })
    })?;
    start_service(&cfg, Duration::from_secs(wait))
}

/// Starts the service and waits until it serves the drive and the drive is
/// logged in.
fn start_service(cfg: &Config, wait: Duration) -> Result<(), String> {
    let name = service_name(cfg);
    let s = open_service(cfg, SERVICE_START | SERVICE_QUERY_STATUS)?
        .ok_or_else(|| format!("{name} is not installed (nasdisk service install -c {})", cfg.file.display()))?;
    let asked = unix(SystemTime::now());
    // SAFETY: no arguments.
    if unsafe { StartServiceW(s.0, 0, null()) } == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_SERVICE_ALREADY_RUNNING) {
            return Err(format!("cannot start {name}: {e}"));
        }
    }
    println!("Starting {name}...");
    let t = Instant::now();
    let mut said = String::new();
    loop {
        let (state, _) = query(&s)?;
        let st = read_status(&cfg.status_path).ok();
        let fresh = st.as_ref().filter(|m| m.get("updated_unix").and_then(|v| v.parse::<u64>().ok()) >= Some(asked));
        if state == SERVICE_STOPPED && t.elapsed() > Duration::from_secs(1) {
            let why = fresh
                .and_then(|m| m.get("error").cloned())
                .unwrap_or_else(|| "see its log, or the Application event log (source nasdisk)".into());
            return Err(format!("{name} stopped: {why} (log: {})", cfg.log_path.display()));
        }
        if let Some(m) = fresh {
            let now = format!(
                "{}; drive: {}",
                m.get("state").map_or("?", |s| s.as_str()),
                m.get("drive").map_or("-", |s| s.as_str())
            );
            if now != said {
                println!("  {now}");
                said = now;
            }
            if m.get("state").map(String::as_str) == Some("serving")
                && m.get("drive").is_some_and(|d| d.starts_with("logged in, disk"))
            {
                println!("{name} is serving the drive.");
                return Ok(());
            }
        }
        if t.elapsed() > wait {
            return Err(format!(
                "{name} is {} but has not logged the drive in after {} s",
                state_name(state),
                wait.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Opens a service by its name.
fn open_by_name(service: &str, access: u32) -> Result<Sc, String> {
    let m = scm(SC_MANAGER_CONNECT)?;
    let name = wide(service);
    // SAFETY: a valid manager handle and name.
    let h = unsafe { OpenServiceW(m.0, name.as_ptr(), access) };
    if h.is_null() {
        return Err(format!("cannot open the service {service}: {}", io::Error::last_os_error()));
    }
    Ok(Sc(h))
}

/// Makes a service start at boot, or only when asked: for `nasdisk setup`
/// (the Microsoft iSCSI Initiator service, and a drive that should not be
/// mounted at startup).
pub(crate) fn set_start_at_boot(service: &str, at_boot: bool) -> Result<(), String> {
    let s = open_by_name(service, SERVICE_CHANGE_CONFIG)?;
    let start = if at_boot { SERVICE_AUTO_START } else { SERVICE_DEMAND_START };
    // SAFETY: a handle with SERVICE_CHANGE_CONFIG; SERVICE_NO_CHANGE and
    // the null pointers leave everything else as it is.
    let ok = unsafe {
        ChangeServiceConfigW(
            s.0,
            SERVICE_NO_CHANGE,
            start,
            SERVICE_NO_CHANGE,
            null(),
            null(),
            null_mut(),
            null(),
            null(),
            null(),
            null(),
        )
    };
    if ok == 0 {
        return Err(format!("cannot change how {service} starts: {}", io::Error::last_os_error()));
    }
    Ok(())
}

/// Starts a service by its name, if it is not running, and waits until it
/// runs.
pub(crate) fn start_by_name(service: &str, wait: Duration) -> Result<(), String> {
    let s = open_by_name(service, SERVICE_START | SERVICE_QUERY_STATUS)?;
    // SAFETY: no arguments.
    if unsafe { StartServiceW(s.0, 0, null()) } == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_SERVICE_ALREADY_RUNNING) {
            return Err(format!("cannot start {service}: {e}"));
        }
    }
    let t = Instant::now();
    loop {
        let (state, _) = query(&s)?;
        if state == SERVICE_RUNNING {
            return Ok(());
        }
        if state == SERVICE_STOPPED && t.elapsed() > Duration::from_secs(2) {
            return Err(format!("{service} stopped right after it was started"));
        }
        if t.elapsed() > wait {
            return Err(format!("{service} is still {} after {} s", state_name(state), wait.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Whether this account may start the service and send it nasdisk's own
/// stop and detach requests: whether `nasdisk mount` and `unmount` work
/// without administrator rights.
pub(crate) fn may_start_and_stop(service: &str) -> bool {
    open_by_name(service, SERVICE_START | SERVICE_USER_DEFINED_CONTROL | SERVICE_QUERY_STATUS).is_ok()
}

/// Lets the account `sid` start the service and stop it with nasdisk's
/// own requests, without administrator rights: adds it to the service's
/// permissions (its DACL), keeping everything already there. Returns
/// whether anything changed.
pub(crate) fn allow_start_and_stop(service: &str, sid: &str) -> Result<bool, String> {
    if !crate::setup::is_sid(sid) {
        return Err(format!("{sid:?} is not an account's SID"));
    }
    let written = written_as(sid).map_err(|e| format!("cannot read the SID {sid}: {e}"))?;
    let s = open_by_name(service, READ_CONTROL | WRITE_DAC)?;
    let current = dacl_of(&s).map_err(|e| format!("cannot read the permissions of {service}: {e}"))?;
    let Some(new) = crate::setup::dacl_with_user(&current, sid, &written)? else { return Ok(false) };
    let sd = Sd::from_sddl(&new).map_err(|e| format!("cannot make the permissions {new:?}: {e}"))?;
    // SAFETY: a handle with WRITE_DAC and a valid descriptor.
    if unsafe { SetServiceObjectSecurity(s.0, DACL_SECURITY_INFORMATION, sd.0) } == 0 {
        return Err(format!("cannot change the permissions of {service}: {}", io::Error::last_os_error()));
    }
    Ok(true)
}

/// How Windows writes the account `sid` (a checked SID) in permissions:
/// the SID itself, or a short name for some accounts, such as `LA` for
/// this computer's own Administrator account.
fn written_as(sid: &str) -> io::Result<String> {
    let sd = Sd::from_sddl(&format!("D:(A;;GA;;;{sid})"))?;
    let text = dacl_text(sd.0)?;
    Ok(text.strip_prefix("D:(A;;GA;;;").and_then(|t| t.strip_suffix(')')).unwrap_or(sid).to_string())
}

/// A security descriptor made from SDDL; freed with LocalFree, as the call
/// that makes it requires.
struct Sd(*mut c_void);

impl Sd {
    fn from_sddl(sddl: &str) -> io::Result<Sd> {
        let text = wide(sddl);
        let mut sd = null_mut();
        // SAFETY: a NUL-terminated string; the descriptor is kept in `Sd`.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut())
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Sd(sd))
    }
}

impl Drop for Sd {
    fn drop(&mut self) {
        // SAFETY: from ConvertStringSecurityDescriptorToSecurityDescriptorW,
        // freed once.
        unsafe { LocalFree(self.0) };
    }
}

/// The service's DACL in SDDL (`D:(A;;...;;;SY)...`).
fn dacl_of(s: &Sc) -> io::Result<String> {
    let mut needed = 0u32;
    // SAFETY: no buffer: asks for the size it needs.
    unsafe { QueryServiceObjectSecurity(s.0, DACL_SECURITY_INFORMATION, null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    // A security descriptor: an 8-byte aligned buffer.
    let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: the buffer holds `needed` bytes.
    if unsafe {
        QueryServiceObjectSecurity(s.0, DACL_SECURITY_INFORMATION, buf.as_mut_ptr().cast(), needed, &mut needed)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    dacl_text(buf.as_ptr().cast())
}

/// A security descriptor's DACL in SDDL.
fn dacl_text(sd: *const c_void) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: `sd` is a valid security descriptor; the string is freed
    // below with LocalFree, as the call requires.
    if unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a NUL-terminated string from the call above, freed once.
    let sddl = unsafe { from_wide(text) };
    unsafe { LocalFree(text.cast()) };
    Ok(sddl)
}

/// Sends a control to a service handle opened with
/// `SERVICE_USER_DEFINED_CONTROL`.
fn send(s: &Sc, code: u32) -> io::Result<()> {
    let mut st = ServiceStatus::default();
    // SAFETY: a valid handle and status buffer.
    if unsafe { ControlService(s.0, code, &mut st) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Sends one of our controls to the running service.
fn control(cfg: &Config, code: u32) -> Result<(), String> {
    let name = service_name(cfg);
    let s = open_service(cfg, SERVICE_USER_DEFINED_CONTROL | SERVICE_QUERY_STATUS)?
        .ok_or_else(|| format!("{name} is not installed"))?;
    send(&s, code).map_err(|e| match e.raw_os_error() {
        Some(ERROR_SERVICE_NOT_ACTIVE) => format!("{name} is not running"),
        Some(ERROR_SERVICE_CANNOT_ACCEPT_CTRL) => format!("{name} is starting or stopping; try again"),
        _ => format!("cannot send the request to {name}: {e}"),
    })
}

/// What the status file says about a refused stop or detach asked at
/// `asked` (Unix milliseconds) or later.
fn refusal(cfg: &Config, asked: u64) -> Option<String> {
    let st = read_status(&cfg.status_path).ok()?;
    let at: u64 = st.get("stop_refused_unix_ms")?.parse().ok()?;
    (at >= asked).then(|| st.get("stop_refused").cloned().unwrap_or_default())
}

/// Stops the service, if it is installed and running: `None` if it is not
/// (a console serve may be running instead). The service stops only once
/// it has logged the drive out; while a program holds the drive it refuses,
/// stays running, and this returns what holds it.
pub(crate) fn stop_service(cfg: &Config) -> Result<Option<Result<(), String>>, String> {
    let name = service_name(cfg);
    let Some(s) = open_service(cfg, SERVICE_USER_DEFINED_CONTROL | SERVICE_QUERY_STATUS)? else { return Ok(None) };
    let (state, _) = query(&s)?;
    if state == SERVICE_STOPPED {
        return Ok(None);
    }
    let asked = unix_ms(SystemTime::now());
    let t = Instant::now();
    let mut sent = false;
    loop {
        let (state, _) = query(&s)?;
        if state == SERVICE_STOPPED {
            println!("Stopped {name}.");
            return Ok(Some(Ok(())));
        }
        if !sent {
            match send(&s, CONTROL_STOP) {
                Ok(()) => sent = true,
                // Starting (ask again once it runs), or stopping already
                // (wait), or it stopped meanwhile (the next query says so).
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(ERROR_SERVICE_CANNOT_ACCEPT_CTRL | ERROR_SERVICE_NOT_ACTIVE)
                    ) => {}
                Err(e) => return Ok(Some(Err(format!("cannot ask {name} to stop: {e}")))),
            }
        }
        if sent && state == SERVICE_RUNNING {
            if let Some(why) = refusal(cfg, asked) {
                return Ok(Some(Err(format!("{name} refused to stop: {why}. Close it and stop again."))));
            }
        }
        if t.elapsed() > Duration::from_secs(180) {
            return Ok(Some(Err(format!("{name} is still {} after 3 minutes", state_name(state)))));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `nasdisk detach`: the service logs the drive out, writes everything
/// back, releases the volume and stops.
pub fn detach(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    let name = service_name(&cfg);
    let s = open_service(&cfg, SERVICE_QUERY_STATUS)?.ok_or_else(|| format!("{name} is not installed"))?;
    let asked = unix_ms(SystemTime::now());
    control(&cfg, CONTROL_DETACH)?;
    println!("Asked {name} to detach...");
    let t = Instant::now();
    let mut last_print = Instant::now() - Duration::from_secs(10);
    loop {
        let (state, _) = query(&s)?;
        let st = read_status(&cfg.status_path).unwrap_or_default();
        if state == SERVICE_STOPPED {
            let detached = st.get("detached_unix_ms").and_then(|v| v.parse::<u64>().ok()).is_some_and(|at| at >= asked);
            return match st.get("error") {
                Some(e) => Err(format!("{name} stopped with an error: {e}")),
                None if !detached => Err(format!(
                    "{name} stopped before everything was written back (another stop came first?); the rest is \
                     written back when it starts again"
                )),
                None => {
                    println!("Detached: everything is on the NAS, and the volume is released.");
                    Ok(())
                }
            };
        }
        if let Some(why) = refusal(&cfg, asked) {
            return Err(format!("{name} refused to detach: {why}. Close it and try again."));
        }
        if st.get("state").map(String::as_str) == Some("detaching") && last_print.elapsed() >= Duration::from_secs(5) {
            println!(
                "  {} left to write back; NAS {}",
                st.get("detach_left").map_or("?", |s| s),
                st.get("nas").map_or("?", |s| s)
            );
            last_print = Instant::now();
        }
        if t.elapsed() > Duration::from_secs(3600) {
            return Err(format!("{name} has been detaching for an hour; see nasdisk status"));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

// ------------------------------------------------------------- running --

static CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
static CHECKPOINT: AtomicU32 = AtomicU32::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);
static TEST_ALERT: AtomicBool = AtomicBool::new(false);
/// Held while reporting; true once stopped was reported, after which
/// nothing more is (the process may end at any moment then).
static REPORTED_STOPPED: Mutex<bool> = Mutex::new(false);

/// Tells the Service Control Manager the service's state.
fn report(state: u32, exit: u32) {
    let h = STATUS_HANDLE.load(Ordering::SeqCst);
    if h == 0 {
        return;
    }
    let mut stopped = REPORTED_STOPPED.lock().unwrap_or_else(|e| e.into_inner());
    if *stopped {
        return;
    }
    let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
    let st = ServiceStatus {
        service_type: SERVICE_WIN32_OWN_PROCESS,
        current_state: state,
        // Never SERVICE_ACCEPT_STOP: see CONTROL_STOP.
        controls_accepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_PRESHUTDOWN } else { 0 },
        win32_exit_code: if exit == 0 { NO_ERROR } else { ERROR_SERVICE_SPECIFIC_ERROR },
        service_specific_exit_code: exit,
        check_point: if pending { CHECKPOINT.fetch_add(1, Ordering::SeqCst) + 1 } else { 0 },
        wait_hint: if pending { 10_000 } else { 0 },
    };
    // SAFETY: a handle from RegisterServiceCtrlHandlerExW.
    unsafe { SetServiceStatus(h as Handle, &st) };
    *stopped = state == SERVICE_STOPPED;
}

/// Reports stop pending now and every second after, until the service
/// has stopped, so that a long close is not taken for a hang.
fn report_stopping() {
    if STOPPING.swap(true, Ordering::SeqCst) {
        return;
    }
    report(SERVICE_STOP_PENDING, 0);
    let _ = std::thread::Builder::new().name("stop-pending".into()).spawn(|| loop {
        std::thread::sleep(Duration::from_secs(1));
        if !STOPPING.load(Ordering::SeqCst) {
            return;
        }
        report(SERVICE_STOP_PENDING, 0);
    });
}

extern "system" fn handler(control: u32, _kind: u32, _data: *mut c_void, _context: *mut c_void) -> u32 {
    // Never blocks: the Service Control Manager waits for this before it
    // sends controls to any other service.
    match control {
        CONTROL_STOP => shutdown::request(Reason::Stop),
        SERVICE_CONTROL_PRESHUTDOWN => {
            shutdown::request(Reason::Shutdown);
            // Stop pending at once, before the main loop picks it up.
            report_stopping();
        }
        CONTROL_DETACH => shutdown::request(Reason::Detach),
        CONTROL_TEST_ALERT => TEST_ALERT.store(true, Ordering::SeqCst),
        SERVICE_CONTROL_INTERROGATE => {}
        _ => return ERROR_CALL_NOT_IMPLEMENTED,
    }
    NO_ERROR
}

/// `nasdisk service-run -c CONFIG`: what the Service Control Manager starts.
pub fn run(args: &[String]) -> Result<(), String> {
    let mut it = args.iter();
    let mut config = None;
    while let Some(a) = it.next() {
        match a.as_str() {
            "-c" | "--config" => config = Some(PathBuf::from(value(&mut it, a)?)),
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    let _ = CONFIG_PATH.set(config.ok_or("--config FILE is required")?);
    let mut empty = [0u16; 1];
    let table = [
        ServiceTableEntry { name: empty.as_mut_ptr(), proc_: Some(service_main) },
        ServiceTableEntry { name: null_mut(), proc_: None },
    ];
    // SAFETY: a table ending with a null entry; this blocks until the
    // service has stopped.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) {
            return Err("service-run is for the Service Control Manager; to serve in a console, use serve".into());
        }
        return Err(format!("cannot start the service dispatcher: {e}"));
    }
    Ok(())
}

extern "system" fn service_main(_argc: u32, argv: *mut *mut u16) {
    // argv[0] is the service's name; an own-process service may pass any.
    let name = if argv.is_null() {
        null()
    } else {
        // SAFETY: the Service Control Manager passes at least the name.
        unsafe { *argv as *const u16 }
    };
    let mut empty = [0u16; 1];
    // SAFETY: a valid name (or an empty one) and handler.
    let h = unsafe {
        RegisterServiceCtrlHandlerExW(if name.is_null() { empty.as_mut_ptr() } else { name }, handler, null_mut())
    };
    if h.is_null() {
        return;
    }
    STATUS_HANDLE.store(h as usize, Ordering::SeqCst);
    report(SERVICE_START_PENDING, 0);
    let code = match service_body() {
        Ok(()) => 0,
        Err(_) => 1,
    };
    STOPPING.store(false, Ordering::SeqCst);
    report(SERVICE_STOPPED, code);
}

/// The service's log file, started afresh when it passes 64 MiB.
struct LogFile {
    path: PathBuf,
    file: Option<File>,
    written: u64,
}

const LOG_LIMIT: u64 = 64 << 20;

impl LogFile {
    fn open(path: &Path) -> LogFile {
        let mut l = LogFile { path: path.to_path_buf(), file: None, written: 0 };
        if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT / 2) {
            l.rotate();
        } else {
            l.file = OpenOptions::new().create(true).append(true).open(path).ok();
            l.written = std::fs::metadata(path).map_or(0, |m| m.len());
        }
        l
    }

    fn rotate(&mut self) {
        self.file = None;
        let mut old = self.path.as_os_str().to_owned();
        old.push(".old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&self.path, &old);
        self.file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
        self.written = 0;
    }

    fn line(&mut self, text: &str) {
        let line = format!("{} {text}\r\n", fmt_log_time(SystemTime::now()));
        if let Some(f) = &mut self.file {
            let _ = f.write_all(line.as_bytes());
        }
        self.written += line.len() as u64;
        if self.written > LOG_LIMIT {
            self.rotate();
        }
    }
}

static LOG: Mutex<Option<LogFile>> = Mutex::new(None);

thread_local! {
    /// Set while a line is logged that gets an event of its own, so that
    /// the log sink does not copy it to the event log as a second event.
    static OWN_EVENT: Cell<bool> = const { Cell::new(false) };
}

/// Logs `text` and writes it to the event log as event `id`: one event,
/// where the log sink alone would add a second one (200 or 300) for a
/// warning or an error.
fn log_event(level: Level, id: u32, text: &str) {
    OWN_EVENT.with(|o| o.set(true));
    match level {
        Level::Info => info!("{text}"),
        Level::Warning => warn!("{text}"),
        Level::Error => error!("{text}"),
    }
    OWN_EVENT.with(|o| o.set(false));
    events::report(level, id, text);
}

fn service_body() -> Result<(), String> {
    events::open_event_log();
    let path = CONFIG_PATH.get().cloned().unwrap_or_default();
    let cfg = match Config::load(&path) {
        Ok(c) => c,
        Err(e) => {
            events::report(Level::Error, events::START_REFUSED, &format!("nasdisk cannot start: {e}"));
            return Err(e);
        }
    };
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(LogFile::open(&cfg.log_path));
    logging::set_level(logging::INFO);
    logging::set_sink(Box::new(|level, line| {
        if let Some(l) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            l.line(line);
        }
        if level <= logging::WARN {
            status::note_problem(line);
            if !OWN_EVENT.with(Cell::get) {
                let text = line.trim_start().split_once(' ').map_or(line, |(_, r)| r).trim();
                events::report_log_line(if level == logging::ERROR { Level::Error } else { Level::Warning }, text);
            }
        }
    }));
    nasdisk_engine::set_warning_sink(|m| warn!("{}", m));
    // A panic on any thread ends the process, so that the Service Control
    // Manager restarts it and the log is replayed, rather than leaving a
    // thread of the engine or the target missing: say where first.
    std::panic::set_hook(Box::new(|p| {
        let text = format!("nasdisk stopped on an internal error and will be restarted: {p}");
        log_event(Level::Error, events::ERROR, &text);
        std::process::abort();
    }));
    info!("the {} service is starting (process {})", service_name(&cfg), std::process::id());
    if let Err(e) = shutdown::listen_for_stop(&cfg.name) {
        log_event(Level::Error, events::START_REFUSED, &format!("nasdisk cannot start: {e}"));
        return Err(e);
    }
    report(SERVICE_RUNNING, 0);
    let mut host = match ServiceHost::new(&cfg) {
        Ok(h) => h,
        Err(e) => {
            log_event(Level::Error, events::START_REFUSED, &format!("nasdisk cannot start: {e}"));
            return Err(e);
        }
    };
    let result = serve::run(&cfg, &mut host);
    match &result {
        Ok(()) => events::report(Level::Info, events::STOPPED, &format!("nasdisk stopped serving {}", cfg.iqn)),
        Err(e) if host.served && !shutdown::requested() => {
            // Serving ended by itself, with nothing asked for: end the
            // process as a crash would, so that the Service Control Manager
            // starts the service again (a failed start is not retried).
            let text = format!("nasdisk stopped serving unexpectedly and will be restarted: {e}");
            log_event(Level::Error, events::ERROR, &text);
            std::process::exit(2);
        }
        Err(e) => {
            let (id, what) = if host.served {
                (events::ERROR, "nasdisk stopped")
            } else {
                (events::START_REFUSED, "nasdisk cannot start")
            };
            let text = format!("{what}: {e}");
            log_event(Level::Error, id, &text);
            events::alert(Level::Error, &text);
        }
    }
    result
}

/// The service around the served disk.
struct ServiceHost {
    drive: Drive,
    nas_login: NasLoginState,
    alerts: Alerts,
    served: bool,
}

impl ServiceHost {
    fn new(cfg: &Config) -> Result<ServiceHost, String> {
        Ok(ServiceHost {
            drive: Drive::new(cfg)?,
            nas_login: NasLoginState::new(),
            alerts: Alerts::new(),
            served: false,
        })
    }
}

impl Host for ServiceHost {
    fn waits_for_nas(&self) -> bool {
        true
    }

    fn waiting_for_nas(&mut self, cfg: &Config, _why: &str, normal: bool) -> Option<String> {
        cfg.nas_login.as_ref().and_then(|login| self.nas_login.tick(login, normal))
    }

    fn state(&mut self, state: State) {
        if state == State::Stopping {
            report_stopping();
        }
    }

    fn serving(&mut self, cx: &Cx) {
        self.served = true;
        events::report(
            Level::Info,
            events::STARTED,
            &format!("nasdisk serves {} (serial {}) on {}", cx.cfg.iqn, cx.serial, cx.cfg.listen),
        );
        self.drive.log_in(cx);
    }

    fn tick(&mut self, cx: &Cx) {
        self.drive.tick(cx);
        let (s, l) = (cx.engine.stats(), cx.engine.link_status());
        for (kind, text) in self.alerts.check(&s, &l, Instant::now()) {
            log_event(kind.level(), kind.event_id(), &text);
            if kind.shows_box() {
                events::alert(kind.level(), &text);
            }
        }
        if TEST_ALERT.swap(false, Ordering::SeqCst) {
            let text = "nasdisk test alert: alerts reach this session.";
            log_event(Level::Info, events::TEST_ALERT, text);
            if !events::alert(Level::Info, text) {
                warn!("no one is signed in at the console to see the test alert");
            }
        }
    }

    fn drive(&self) -> String {
        self.drive.describe()
    }

    fn release_drive(&mut self, cx: &Cx) -> Result<(), String> {
        self.drive.log_out(cx)
    }

    fn shutdown_drive(&mut self, cx: &Cx) {
        report_stopping();
        self.drive.shut_down(cx);
    }

    fn refused(&mut self, reason: Reason, why: &str) {
        let what = if reason == Reason::Detach { "detach" } else { "stop" };
        log_event(Level::Warning, events::STOP_REFUSED, &format!("nasdisk refused to {what}: {why}"));
    }

    fn detached(&mut self) {
        events::report(
            Level::Info,
            events::DETACHED,
            "nasdisk detached: everything is on the NAS, and the volume is released",
        );
    }
}
