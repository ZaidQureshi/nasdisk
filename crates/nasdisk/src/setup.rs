//! `setup` and `remove`: a drive made, or taken away, in one run of nasdisk
//! with administrator rights; `resize-cache`, which gives a drive a new
//! cache of another size or on another disk; `mount` and `unmount`, which
//! need none for the account that set the drive up; and `allow-mount`,
//! which lets the account that asks mount and unmount a drive without
//! them. The nasdisk
//! app runs them through User Account Control with `--pipe NAME` (the
//! request in, progress out, over a pipe the app made), or, where no
//! administrator rights are needed, with the request on standard input, as
//! from a console.
//!
//! The request is `key = value` lines, up to a line `end` or the end of the
//! input. Nothing in it is trusted: every value is checked, the volume is
//! looked at again, and every path is chosen here. Progress goes out as
//! lines: `step: ...` as each step starts, then `done: ...` or `error: ...`;
//! other lines are details from the steps. A setup that fails undoes what
//! it did, except erasing the volume.
//!
//! Windows only for now: on Linux and macOS, docs/linux.md and docs/macos.md
//! set drives up.

use crate::parse_size;
use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::PathBuf;

/// The smallest cache setup makes.
const MIN_CACHE: u64 = 1 << 30;
/// The smallest write log cache-create takes (0 is write-through).
const MIN_LOG: u64 = 64 << 20;

/// What `setup` is asked to make.
#[derive(Debug, PartialEq)]
pub(crate) struct SetupRequest {
    pub name: String,
    /// `host:port`, an IPv6 address in brackets.
    pub portal: String,
    pub target: String,
    /// The volume's SCSI serial number, as nas-find showed it: setup checks
    /// that the target's disk has it.
    pub serial: String,
    /// One-way CHAP: our CHAP name and the target's secret.
    pub chap: Option<(String, String)>,
    /// The local file system the cache goes on: `D:\`.
    pub cache_dir: PathBuf,
    pub cache_size: u64,
    /// 0: write-through.
    pub log_size: u64,
    /// Make a new nasdisk volume (erasing the volume).
    pub format: bool,
    /// Needed to erase a volume that holds data other than a nasdisk
    /// volume.
    pub erase_other_data: bool,
    /// Windows: the drive letter (`M:`).
    pub mount_at: String,
    /// The new file system's label.
    pub label: String,
    pub at_startup: bool,
}

/// What `remove` is asked to take away.
#[derive(Debug, PartialEq)]
pub(crate) struct RemoveRequest {
    pub name: String,
    /// Delete the cache file too (after everything is written back).
    pub delete_cache: bool,
}

/// The drive a `mount`, `unmount` or `allow-mount` request names.
#[derive(Debug, PartialEq)]
pub(crate) struct NameRequest {
    pub name: String,
}

/// What `resize-cache` is asked to do: a new, empty cache of this size.
#[derive(Debug, PartialEq)]
pub(crate) struct ResizeRequest {
    pub name: String,
    pub cache_size: u64,
    /// The new write log's size; `None` keeps the one it has.
    pub log_size: Option<u64>,
    /// The local file system the new cache goes on; `None` keeps it where
    /// it is.
    pub cache_dir: Option<PathBuf>,
}

/// A write log size `cache-create` takes for a cache of `cache_size`.
fn check_log(log_size: u64, cache_size: u64) -> Result<(), String> {
    if log_size != 0 && (log_size < MIN_LOG || log_size > cache_size / 2 || log_size % (1 << 20) != 0) {
        return Err("log_size must be 0 (write-through), or whole MiB from 64M to half of cache_size".into());
    }
    Ok(())
}

/// A settings file's text with `changes` made: each key's first line
/// becomes `key = value` and its later lines go; a key it lacks is added at
/// the end. Every other line stays as it is.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn set_settings(text: &str, changes: &[(&str, String)]) -> String {
    let mut out = String::new();
    let mut done = vec![false; changes.len()];
    for line in text.lines() {
        let setting = line.split('#').next().unwrap_or("");
        let key = setting.split_once('=').map(|(k, _)| k.trim());
        if let Some(i) = key.and_then(|k| changes.iter().position(|(c, _)| *c == k)) {
            if !done[i] {
                done[i] = true;
                out += &format!("{} = {}\n", changes[i].0, changes[i].1);
            }
            continue;
        }
        out += line;
        out.push('\n');
    }
    for ((k, v), done) in changes.iter().zip(done) {
        if !done {
            out += &format!("{k} = {v}\n");
        }
    }
    out
}

/// What an account gets on a drive's service to mount and unmount the
/// drive without administrator rights: start the service, send it
/// nasdisk's own stop and detach requests, and look at it (SDDL rights:
/// query config and status, enumerate dependents, start, interrogate, user
/// controls, read permissions).
const MOUNT_RIGHTS: &str = "CCLCSWRPLOCRRC";

/// A service's permissions (its DACL, in SDDL) with an entry that lets the
/// account `sid` mount and unmount the drive added at the end; `None` if
/// they have that entry already. Windows writes some accounts back by a
/// short name (`LA` for the computer's own Administrator account):
/// `written` is how it writes `sid`. Every entry already there is kept.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn dacl_with_user(dacl: &str, sid: &str, written: &str) -> Result<Option<String>, String> {
    if !is_sid(sid) {
        return Err(format!("{sid:?} is not an account's SID"));
    }
    if !dacl.starts_with("D:") || dacl.contains("NO_ACCESS_CONTROL") {
        return Err(format!("the service's permissions are not what nasdisk expects: {dacl:?}"));
    }
    if [sid, written].iter().any(|s| dacl.contains(&format!("(A;;{MOUNT_RIGHTS};;;{s})"))) {
        return Ok(None);
    }
    Ok(Some(format!("{dacl}(A;;{MOUNT_RIGHTS};;;{sid})")))
}

/// A SID in its string form: `S-1-` and numbers between dashes.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_sid(s: &str) -> bool {
    s.strip_prefix("S-1-").is_some_and(|rest| {
        rest.split('-').all(|n| !n.is_empty() && n.len() <= 10 && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// The request's `key = value` lines, up to a line `end`. A line that
/// starts with `#` is a comment; elsewhere `#` is part of the value (a CHAP
/// secret may hold one).
fn pairs(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut m = BTreeMap::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line == "end" {
            break;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = line.split_once('=').ok_or_else(|| format!("request line {}: expected key = value", n + 1))?;
        let (k, v) = (k.trim(), v.trim());
        if m.insert(k.to_string(), v.to_string()).is_some() {
            return Err(format!("request line {}: {k} is given twice", n + 1));
        }
    }
    Ok(m)
}

/// A request that takes no keys (an empty one, or just `end`).
pub(crate) fn no_keys(text: &str) -> Result<(), String> {
    match pairs(text)?.keys().next() {
        Some(k) => Err(format!("the request has an unknown key {k:?}")),
        None => Ok(()),
    }
}

fn yes_no(k: &str, v: &str) -> Result<bool, String> {
    match v.to_ascii_lowercase().as_str() {
        "yes" | "true" | "1" => Ok(true),
        "no" | "false" | "0" => Ok(false),
        _ => Err(format!("{k} must be yes or no")),
    }
}

/// A drive's name: letters, digits and dashes, 1 to 32 of them; kept in
/// lower case, as the configuration keeps it.
pub(crate) fn drive_name(v: &str) -> Result<String, String> {
    let ok = !v.is_empty()
        && v.len() <= 32
        && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !v.starts_with('-')
        && !v.ends_with('-');
    if ok {
        Ok(v.to_ascii_lowercase())
    } else {
        Err(format!("{v:?} is not a drive name (1 to 32 letters, digits and dashes)"))
    }
}

/// Printable ASCII without spaces or `#` (the configuration file takes `#`
/// for a comment): what a serial number, a CHAP name or a portal may hold.
fn plain(k: &str, v: &str, max: usize) -> Result<String, String> {
    if v.is_empty() || v.len() > max || !v.chars().all(|c| c.is_ascii_graphic() && c != '#') {
        return Err(format!("{k} must be 1 to {max} printable characters, without spaces or #"));
    }
    Ok(v.to_string())
}

impl SetupRequest {
    pub(crate) fn parse(text: &str) -> Result<SetupRequest, String> {
        let mut m = pairs(text)?;
        let mut need = |k: &str| m.remove(k).ok_or_else(|| format!("the request has no {k}"));
        let name = drive_name(&need("name")?)?;
        let portal = plain("nas_portal", &need("nas_portal")?, 255)?;
        let target = crate::config::iscsi_name(&need("nas_target")?)?;
        let serial = plain("nas_serial", &need("nas_serial")?, 64)?;
        let cache_dir = PathBuf::from(need("cache_dir")?);
        let cache_size = parse_size(&need("cache_size")?)?;
        let mount_at = need("mount_at")?;
        let chap = match (m.remove("nas_chap_user"), m.remove("nas_chap_secret")) {
            (Some(u), Some(s)) => {
                let u = plain("nas_chap_user", &u, 223)?;
                // What the Windows initiator and TrueNAS take.
                if !(12..=16).contains(&s.len()) || !s.chars().all(|c| c.is_ascii_graphic()) {
                    return Err("nas_chap_secret must be 12 to 16 printable characters without spaces".into());
                }
                Some((u, s))
            }
            (None, None) => None,
            _ => return Err("give both nas_chap_user and nas_chap_secret, or neither".into()),
        };
        let log_size = m.remove("log_size").map(|v| parse_size(&v)).transpose()?.unwrap_or(0);
        let flag = |m: &mut BTreeMap<String, String>, k: &str, default: bool| {
            m.remove(k).map(|v| yes_no(k, &v)).transpose().map(|v| v.unwrap_or(default))
        };
        let format = flag(&mut m, "format", false)?;
        let erase_other_data = flag(&mut m, "erase_other_data", false)?;
        let at_startup = flag(&mut m, "at_startup", true)?;
        let label = m.remove("label").unwrap_or_else(|| name.clone());
        if let Some(k) = m.keys().next() {
            return Err(format!("the request has an unknown key {k:?}"));
        }

        if !cache_dir.is_absolute() {
            return Err(format!("cache_dir must be a full path, not {:?}", cache_dir.display()));
        }
        if cache_size < MIN_CACHE {
            return Err("cache_size must be at least 1G".into());
        }
        check_log(log_size, cache_size)?;
        if label.chars().count() > 32 || label.chars().any(|c| c.is_control() || "\"\\/*?<>|".contains(c)) {
            return Err("label must be at most 32 characters, without \" \\ / * ? < > |".into());
        }
        let mount_at = if cfg!(windows) {
            let l = mount_at.trim_end_matches('\\').to_ascii_uppercase();
            let b = l.as_bytes();
            if b.len() != 2 || b[1] != b':' || !(b'D'..=b'Z').contains(&b[0]) {
                return Err(format!("mount_at must be a drive letter from D: to Z:, not {mount_at:?}"));
            }
            l
        } else {
            if !mount_at.starts_with('/') {
                return Err(format!("mount_at must be a full path, not {mount_at:?}"));
            }
            mount_at
        };
        Ok(SetupRequest {
            name,
            portal,
            target,
            serial,
            chap,
            cache_dir,
            cache_size,
            log_size,
            format,
            erase_other_data,
            mount_at,
            label,
            at_startup,
        })
    }
}

impl RemoveRequest {
    pub(crate) fn parse(text: &str) -> Result<RemoveRequest, String> {
        let mut m = pairs(text)?;
        let name = drive_name(&m.remove("name").ok_or("the request has no name")?)?;
        let delete_cache = m.remove("delete_cache").map(|v| yes_no("delete_cache", &v)).transpose()?.unwrap_or(true);
        if let Some(k) = m.keys().next() {
            return Err(format!("the request has an unknown key {k:?}"));
        }
        Ok(RemoveRequest { name, delete_cache })
    }
}

impl NameRequest {
    pub(crate) fn parse(text: &str) -> Result<NameRequest, String> {
        let mut m = pairs(text)?;
        let name = drive_name(&m.remove("name").ok_or("the request has no name")?)?;
        if let Some(k) = m.keys().next() {
            return Err(format!("the request has an unknown key {k:?}"));
        }
        Ok(NameRequest { name })
    }
}

impl ResizeRequest {
    pub(crate) fn parse(text: &str) -> Result<ResizeRequest, String> {
        let mut m = pairs(text)?;
        let name = drive_name(&m.remove("name").ok_or("the request has no name")?)?;
        let cache_size = parse_size(&m.remove("cache_size").ok_or("the request has no cache_size")?)?;
        let log_size = m.remove("log_size").map(|v| parse_size(&v)).transpose()?;
        let cache_dir = m.remove("cache_dir").map(PathBuf::from);
        if let Some(k) = m.keys().next() {
            return Err(format!("the request has an unknown key {k:?}"));
        }
        if cache_size < MIN_CACHE {
            return Err("cache_size must be at least 1G".into());
        }
        if let Some(l) = log_size {
            check_log(l, cache_size)?;
        }
        if cache_dir.as_ref().is_some_and(|d| !d.is_absolute()) {
            return Err("cache_dir must be a full path".into());
        }
        Ok(ResizeRequest { name, cache_size, log_size, cache_dir })
    }
}

/// Says that a step starts.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn step(text: &str) {
    println!("step: {text}");
}

/// Where the request comes from: `--pipe NAME` (the app), else standard
/// input. With a pipe, everything this run prints goes into it.
pub(crate) fn read_request(args: &[String]) -> Result<String, String> {
    let mut it = args.iter();
    let mut pipe = None;
    while let Some(a) = it.next() {
        match a.as_str() {
            "--pipe" => pipe = Some(crate::value(&mut it, a)?.to_string()),
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    let mut text = String::new();
    let mut read = |r: &mut dyn BufRead| -> Result<(), String> {
        let mut line = String::new();
        loop {
            line.clear();
            if r.read_line(&mut line).map_err(|e| format!("cannot read the request: {e}"))? == 0 {
                return Ok(());
            }
            if line.trim() == "end" {
                return Ok(());
            }
            if text.len() > 64 << 10 {
                return Err("the request is too long".into());
            }
            text.push_str(&line);
        }
    };
    match pipe {
        #[cfg(windows)]
        Some(name) => read(&mut std::io::BufReader::new(imp::connect_pipe(&name)?))?,
        #[cfg(not(windows))]
        Some(_) => return Err("--pipe is for Windows".into()),
        None => read(&mut std::io::stdin().lock())?,
    }
    Ok(text)
}

/// Runs a request and reports how it ended.
pub(crate) fn finish(r: Result<String, String>) -> Result<(), String> {
    match r {
        Ok(text) => {
            println!("done: {text}");
            Ok(())
        }
        Err(e) => {
            println!("error: {e}");
            Err(e)
        }
    }
}

pub fn setup(args: &[String]) -> Result<(), String> {
    let text = read_request(args)?;
    finish(SetupRequest::parse(&text).and_then(|r| imp::setup(&r)))
}

pub fn remove(args: &[String]) -> Result<(), String> {
    let text = read_request(args)?;
    finish(RemoveRequest::parse(&text).and_then(|r| imp::remove(&r)))
}

/// `nasdisk resize-cache`: writes everything back, then gives the drive a
/// new, empty cache of the size asked, where asked.
pub fn resize_cache(args: &[String]) -> Result<(), String> {
    let text = read_request(args)?;
    finish(ResizeRequest::parse(&text).and_then(|r| imp::resize_cache(&r)))
}

/// `nasdisk mount`: starts the drive's service, which mounts it.
pub fn mount(args: &[String]) -> Result<(), String> {
    let text = read_request(args)?;
    finish(NameRequest::parse(&text).and_then(|r| imp::mount(&r)))
}

/// `nasdisk unmount`: stops the drive's service, which unmounts it first
/// (refused while a program uses the drive).
pub fn unmount(args: &[String]) -> Result<(), String> {
    let text = read_request(args)?;
    finish(NameRequest::parse(&text).and_then(|r| imp::unmount(&r)))
}

/// `nasdisk allow-mount`: lets the account that asks mount and unmount the
/// drive without administrator rights.
pub fn allow_mount(args: &[String]) -> Result<(), String> {
    let text = read_request(args)?;
    finish(NameRequest::parse(&text).and_then(|r| imp::allow_mount(&r)))
}

/// `nasdisk grow`: once the drive's volume is bigger on the NAS, makes the
/// drive and its file system fill it.
pub fn grow(args: &[String]) -> Result<(), String> {
    let text = read_request(args)?;
    finish(NameRequest::parse(&text).and_then(|r| imp::grow(&r)))
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    const LATER: &str = "setting drives up and removing them this way comes to Linux and macOS later; see \
                         docs/linux.md or docs/macos.md";

    pub(super) fn setup(_: &SetupRequest) -> Result<String, String> {
        Err(LATER.into())
    }

    pub(super) fn remove(_: &RemoveRequest) -> Result<String, String> {
        Err(LATER.into())
    }

    pub(super) fn mount(_: &NameRequest) -> Result<String, String> {
        Err("nasdisk mount is for Windows for now; use nasdisk service start".into())
    }

    pub(super) fn unmount(_: &NameRequest) -> Result<String, String> {
        Err("nasdisk unmount is for Windows for now; use nasdisk stop".into())
    }

    pub(super) fn allow_mount(_: &NameRequest) -> Result<String, String> {
        Err(LATER.into())
    }

    pub(super) fn resize_cache(_: &ResizeRequest) -> Result<String, String> {
        Err(LATER.into())
    }

    pub(super) fn grow(_: &NameRequest) -> Result<String, String> {
        Err("growing a drive this way comes to Linux and macOS later; nasdisk image-grow grows the drive, then \
             grow its file system by hand"
            .into())
    }
}

#[cfg(windows)]
pub(crate) mod imp {
    use super::*;
    use crate::config::{Config, NasSource};
    use crate::drives::Installed;
    use crate::status::read_status;
    use nasdisk_engine::format::{self, ImageState};
    use nasdisk_engine::win;
    use std::ffi::{c_void, OsStr};
    use std::fs::File;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, IntoRawHandle};
    use std::path::Path;
    use std::process::Command;
    use std::ptr::null_mut;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    #[link(name = "kernel32")]
    extern "system" {
        fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
        fn GetNamedPipeServerProcessId(pipe: *mut c_void, pid: *mut u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn GetTokenInformation(token: *mut c_void, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    /// SecurityIdentification << 16: the app's end of the pipe may learn
    /// who we are, but not act as us.
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const TOKEN_QUERY: u32 = 0x8;
    /// TOKEN_INFORMATION_CLASS TokenUser.
    const TOKEN_USER: u32 = 1;

    /// A size as the app shows sizes: `300 GiB`, `1.5 TiB`.
    fn fmt_size(b: u64) -> String {
        crate::admin::fmt_size(b).replacen(".0 ", " ", 1)
    }

    /// The process of the app that made the pipe.
    static APP_PROCESS: OnceLock<u32> = OnceLock::new();

    /// Connects to the app's pipe, and sends everything this run prints
    /// into it. Returns the pipe to read the request from.
    pub(super) fn connect_pipe(name: &str) -> Result<File, String> {
        // Only the app's own pipes: nasdisk- and 32 hex digits.
        let hex = name.strip_prefix("nasdisk-").unwrap_or("");
        if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{name:?} is not a nasdisk pipe"));
        }
        let path = format!(r"\\.\pipe\{name}");
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&path)
            .map_err(|e| format!("cannot open {path}: {e}"))?;
        let mut pid = 0u32;
        // SAFETY: a valid pipe handle and out pointer.
        if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } != 0 {
            let _ = APP_PROCESS.set(pid);
        }
        let out = pipe.try_clone().map_err(|e| format!("cannot use {path}: {e}"))?.into_raw_handle();
        // SAFETY: a valid handle, kept open for the life of the process.
        unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, out);
            SetStdHandle(STD_ERROR_HANDLE, out);
        }
        Ok(pipe)
    }

    /// The account a process runs as, as a SID string.
    fn user_of(process: *mut c_void) -> Result<String, String> {
        let mut token = null_mut();
        // SAFETY: a process handle with query access, and an out pointer.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // TOKEN_USER and the SID it points into: 8-byte aligned, and far
        // larger than the largest SID.
        let mut buf = [0u64; 64];
        let mut len = 0u32;
        // SAFETY: the buffer's size is passed.
        let ok = unsafe { GetTokenInformation(token, TOKEN_USER, buf.as_mut_ptr().cast(), 512, &mut len) };
        let err = std::io::Error::last_os_error();
        // SAFETY: the token handle opened above, closed once.
        unsafe { CloseHandle(token) };
        if ok == 0 {
            return Err(err.to_string());
        }
        // SAFETY: TOKEN_USER starts with the pointer to the SID, which
        // points into the buffer.
        let sid = unsafe { *buf.as_ptr().cast::<*mut c_void>() };
        let mut text = null_mut();
        // SAFETY: a valid SID; the string is freed with LocalFree.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut n = 0;
        // SAFETY: a NUL-terminated string from ConvertSidToStringSidW.
        let s = unsafe {
            while *text.add(n) != 0 {
                n += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(text, n))
        };
        // SAFETY: from ConvertSidToStringSidW, freed once.
        unsafe { LocalFree(text.cast()) };
        if !super::is_sid(&s) {
            return Err(format!("Windows gave the SID {s:?}"));
        }
        Ok(s)
    }

    /// The account that asked: the one that runs the app that made the
    /// pipe (with an administrator's sign-in on a standard account's
    /// screen, that account, not the administrator's), else the one that
    /// runs this.
    fn requester() -> Result<String, String> {
        if let Some(&pid) = APP_PROCESS.get() {
            // SAFETY: plain call; the handle is closed below.
            let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if process.is_null() {
                println!("Cannot open the app's process: {}.", std::io::Error::last_os_error());
            } else {
                let user = user_of(process);
                // SAFETY: the handle opened above, closed once.
                unsafe { CloseHandle(process) };
                match user {
                    Ok(sid) => return Ok(sid),
                    Err(e) => println!("Cannot tell which account runs the app: {e}."),
                }
            }
        }
        // SAFETY: a pseudo handle that needs no closing.
        user_of(unsafe { GetCurrentProcess() }).map_err(|e| format!("cannot tell which account this is: {e}"))
    }

    /// Lets the account `sid` mount and unmount the drive without
    /// administrator rights: start and stop its service, and read its
    /// settings (`nasdisk mount` and `unmount` need both).
    fn allow(service: &str, conf: &Path, sid: &str) -> Result<(), String> {
        crate::service::allow_start_and_stop(service, sid)?;
        let grant = format!("*{sid}:(R)");
        run(&system_program("icacls.exe"), &[conf.as_os_str(), OsStr::new("/grant"), OsStr::new(&grant)], &[])?;
        println!("The account {sid} may start and stop {service}, and read {}.", conf.display());
        Ok(())
    }

    /// A program in the system folder, by its full path: never one that the
    /// PATH of whoever started this finds first.
    fn system_program(exe: &str) -> PathBuf {
        let mut buf = [0u16; 260];
        // SAFETY: the buffer's length is passed.
        let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        let dir = if n > 0 && n < buf.len() {
            PathBuf::from(String::from_utf16_lossy(&buf[..n]))
        } else {
            PathBuf::from(r"C:\Windows\System32")
        };
        dir.join(exe)
    }

    /// Runs a system program and returns what it printed.
    fn run(program: &Path, args: &[&OsStr], env: &[(&str, &str)]) -> Result<String, String> {
        let mut c = Command::new(program);
        c.args(args);
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output().map_err(|e| format!("cannot run {}: {e}", program.display()))?;
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if out.status.success() {
            Ok(text)
        } else {
            Err(format!("{} failed: {}", program.display(), text.trim()))
        }
    }

    /// Runs a PowerShell script; values go in through the environment, so
    /// that none of them can change the script.
    pub(crate) fn powershell(script: &str, env: &[(&str, &str)]) -> Result<String, String> {
        let ps = system_program(r"WindowsPowerShell\v1.0\powershell.exe");
        let args = ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script].map(OsStr::new);
        run(&ps, &args, env)
    }

    /// Makes a folder that only SYSTEM and administrators can use, as
    /// docs/install.md has it. A folder that is there already keeps its
    /// permissions: it may hold drives set up before, whose status files an
    /// older nasdisk writes with the folder's permissions, for everyone to
    /// read. What needs protecting has permissions of its own: secrets and
    /// caches are for administrators only whatever their folder allows.
    fn private_dir(dir: &Path) -> Result<(), String> {
        if dir.is_dir() {
            return Ok(());
        }
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let icacls = system_program("icacls.exe");
        let rules = ["/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F"].map(OsStr::new);
        let args: Vec<&OsStr> = [dir.as_os_str()].into_iter().chain(rules).collect();
        run(&icacls, &args, &[]).map(|_| ())
    }

    pub(crate) fn program_data() -> PathBuf {
        PathBuf::from(std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into())).join("nasdisk")
    }

    /// The folder for a cache on the file system at `root`: beside the
    /// settings on the system drive, else `X:\nasdisk`.
    fn cache_folder(root: &str) -> PathBuf {
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        if root.trim_end_matches('\\').eq_ignore_ascii_case(system.trim_end_matches('\\')) {
            program_data()
        } else {
            Path::new(root).join("nasdisk")
        }
    }

    /// The settings of the installed drives (those that can be read).
    fn configs_of(installed: &[Installed]) -> Vec<Config> {
        installed.iter().filter_map(|i| i.config.as_deref()).filter_map(|c| Config::load(c).ok()).collect()
    }

    /// The first loopback port from 3260 that no drive's settings name and
    /// nothing listens on.
    fn free_port(configs: &[Config]) -> Result<u16, String> {
        (3260..3360)
            .find(|&p| {
                let at = std::net::SocketAddr::from(([127, 0, 0, 1], p));
                !configs.iter().any(|c| c.listen.port() == p)
                    && std::net::TcpListener::bind(at).is_ok()
                    && std::net::TcpStream::connect_timeout(&at, Duration::from_millis(200)).is_err()
            })
            .ok_or_else(|| "no loopback port from 3260 to 3359 is free".into())
    }

    fn same_path(a: &Path, b: &Path) -> bool {
        a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
    }

    /// Things done so far, undone in reverse if a later step fails.
    enum Undo {
        File(PathBuf),
        Logout(win::SessionId),
        Service(PathBuf),
    }

    fn undo(done: Vec<Undo>) {
        for u in done.into_iter().rev() {
            match u {
                Undo::File(p) => {
                    if std::fs::remove_file(&p).is_ok() {
                        println!("Deleted {}.", p.display());
                    }
                }
                Undo::Logout(id) => match win::logout_session(&id) {
                    Ok(()) => println!("Logged out of the NAS volume."),
                    Err(e) => println!("Could not log out of the NAS volume: {e}"),
                },
                Undo::Service(conf) => {
                    let args = ["uninstall".to_string(), "-c".into(), conf.display().to_string()];
                    if let Err(e) = crate::service::command(&args) {
                        println!("Could not remove the service: {e}");
                    }
                }
            }
        }
    }

    pub(super) fn setup(r: &SetupRequest) -> Result<String, String> {
        let mut done = Vec::new();
        let result = setup_steps(r, &mut done);
        if result.is_err() && !done.is_empty() {
            step("Undoing what was done");
            undo(done);
        }
        result
    }

    fn setup_steps(r: &SetupRequest, done: &mut Vec<Undo>) -> Result<String, String> {
        step("Checking the request");
        let dir = program_data();
        let conf = dir.join(format!("{}.conf", r.name));
        let installed = crate::service::installed()?;
        if installed.iter().any(|i| i.name.eq_ignore_ascii_case(&r.name)) || conf.exists() {
            return Err(format!("there is a drive called {} already", r.name));
        }
        let configs = configs_of(&installed);
        let uses = |c: &&Config| matches!(&c.nas, NasSource::Serial(s) if s.eq_ignore_ascii_case(&r.serial));
        if let Some(c) = configs.iter().find(uses) {
            return Err(format!("the drive {} uses this volume already", c.name));
        }
        // The cache goes on one of the file systems local-disks lists.
        let want = r.cache_dir.to_string_lossy();
        let disks = crate::localdisks::list();
        let disk = disks
            .iter()
            .find(|d| d.root.trim_end_matches('\\').eq_ignore_ascii_case(want.trim_end_matches('\\')))
            .ok_or_else(|| format!("{want} is not one of this computer's own disks"))?;
        if let Some(why) = disk.unsuitable() {
            return Err(format!("{} cannot hold the cache: {why}", disk.root));
        }
        if disk.free < r.cache_size + (1 << 30) {
            return Err(format!(
                "{} has {} free: too little for a cache of {}",
                disk.root,
                fmt_size(disk.free),
                fmt_size(r.cache_size)
            ));
        }
        if Path::new(&format!("{}\\", r.mount_at)).exists() {
            return Err(format!("{} is in use", r.mount_at));
        }
        let cache_dir = cache_folder(&disk.root);
        let cache_path = cache_dir.join(format!("{}-cache.bin", r.name));
        let nas_secret = dir.join(format!("{}-nas-chap.txt", r.name));
        let loop_secret = dir.join(format!("{}-chap.txt", r.name));
        if let Some(f) = [&cache_path, &nas_secret, &loop_secret].into_iter().find(|f| f.exists()) {
            return Err(format!("{} exists already", f.display()));
        }
        let port = free_port(&configs)?;
        let mut text = format!(
            "# Written by nasdisk setup. nasdisk --help lists every setting.\nname = {}\nnas_serial = {}\n\
             nas_target = {}\nnas_portal = {}\n",
            r.name, r.serial, r.target, r.portal
        );
        if let Some((user, _)) = &r.chap {
            text += &format!("nas_chap_user = {user}\nnas_chap_secret_file = {}\n", nas_secret.display());
        }
        text += &format!(
            "cache_path = {}\ncache_size = {}\nlog_size = {}\nlisten = 127.0.0.1:{port}\nchap_secret_file = {}\n",
            cache_path.display(),
            r.cache_size,
            r.log_size,
            loop_secret.display()
        );
        let cfg = Config::parse(&text, &conf).map_err(|e| format!("the request makes no valid settings: {e}"))?;
        if cfg.cache_path != cache_path || cfg.chap_secret_file.as_deref() != Some(&*loop_secret) {
            return Err("the drive's files cannot be named in its settings (a # in a folder's name?)".into());
        }
        let login = cfg.nas_login.clone().ok_or("the settings have no NAS login")?;

        step("Starting the Microsoft iSCSI Initiator service");
        crate::service::set_start_at_boot("MSiSCSI", true)?;
        crate::service::start_by_name("MSiSCSI", Duration::from_secs(60))?;

        step("Writing the drive's settings");
        private_dir(&dir)?;
        if cache_dir != dir {
            private_dir(&cache_dir)?;
        }
        if let Some((_, secret)) = &r.chap {
            write_new_private(&nas_secret, secret.as_bytes())?;
            done.push(Undo::File(nas_secret.clone()));
        }
        write_new(&conf, text.as_bytes())?;
        done.push(Undo::File(conf.clone()));
        println!("Wrote {}.", conf.display());
        let c = |extra: &[&str]| -> Vec<String> {
            ["-c", &conf.display().to_string()].iter().chain(extra).map(|s| s.to_string()).collect()
        };

        step(&format!("Logging in to {} on the NAS", login.target));
        win::add_static_target(&login.target, &login.address, login.port)
            .map_err(|e| format!("cannot add the NAS target: {e}"))?;
        let chap = r.chap.as_ref().map(|(u, s)| (u.as_str(), s.as_bytes()));
        match win::login_target(&login.target, &login.address, login.port, chap) {
            Ok(id) => done.push(Undo::Logout(id)),
            Err(e) if win::iscsi_code(&e) == Some(win::ISDSC_TARGET_ALREADY_LOGGED_IN) => {
                println!("Windows is logged in to it already.")
            }
            Err(e) => return Err(format!("cannot log in to the NAS volume: {e}")),
        }
        let t = Instant::now();
        let nas_disk = loop {
            match win::find_disk_by_serial(&r.serial) {
                Ok(d) => break d,
                Err(_) if t.elapsed() < Duration::from_secs(30) => std::thread::sleep(Duration::from_millis(500)),
                Err(e) => return Err(format!("the NAS volume's disk (serial {}) did not appear: {e}", r.serial)),
            }
        };
        println!("The NAS volume is disk {} ({}).", nas_disk.number, fmt_size(nas_disk.size));

        // What the volume holds, looked at here (not as the request says).
        let (nas, _) = crate::admin::open_nas(&cfg, false)?;
        let state = format::read_image(&*nas);
        drop(nas);
        let new_volume = match state {
            Ok(ImageState::Formatted { header, .. }) if !r.format => {
                if header.flags & format::IMAGE_DIRTY != 0 {
                    return Err(format!(
                        "the nasdisk volume {:?} is tied to the write log of a cache elsewhere, which may hold \
                         writes the volume lacks; remove that drive where it is set up first",
                        header.label
                    ));
                }
                println!("It is the nasdisk volume {:?}: keeping what it holds.", header.label);
                false
            }
            Ok(ImageState::Formatted { .. }) => true,
            Ok(ImageState::Blank) if r.format => true,
            Ok(ImageState::Blank) => return Err("the volume is blank: making a drive of it needs format = yes".into()),
            Err(_) if r.format && r.erase_other_data => true,
            Err(_) => {
                return Err("the volume holds data that is not a nasdisk volume; erasing it needs format = yes and \
                            erase_other_data = yes"
                    .into())
            }
        };
        if new_volume {
            step("Erasing the volume and making a new nasdisk volume");
            crate::admin::image_format(&c(&["--yes-destroy-data", "--label", &r.label]))?;
        }

        step(&format!("Creating the cache: {} on {}", fmt_size(r.cache_size), disk.root));
        done.push(Undo::File(cache_path.clone()));
        crate::admin::cache_create(&c(&[]))?;
        done.push(Undo::File(loop_secret.clone()));
        crate::admin::chap_create(&c(&[]))?;

        step("Installing and starting the drive's service");
        done.push(Undo::Service(conf.clone()));
        crate::service::command(&[&["install".to_string()][..], &c(&["--start"])].concat())?;
        // The service uses the NAS login from now on, and makes its own.
        done.retain(|u| !matches!(u, Undo::Logout(_)));

        step("Letting this account mount and unmount the drive");
        // A convenience: without it, mounting asks for administrator rights.
        if let Err(e) = requester().and_then(|sid| allow(&crate::service::service_name(&cfg), &conf, &sid)) {
            println!("Mounting and unmounting the drive will ask for administrator rights: {e}");
        }

        let number = read_status(&cfg.status_path)?
            .get("drive")
            .and_then(|d| d.strip_prefix("logged in, disk "))
            .and_then(|n| n.trim().parse::<u32>().ok())
            .ok_or("the service does not say which disk the drive is")?;
        let letter = r.mount_at.trim_end_matches(':');
        let number = number.to_string();
        let env = [("NASDISK_DISK", number.as_str()), ("NASDISK_LETTER", letter), ("NASDISK_LABEL", r.label.as_str())];
        if new_volume {
            step(&format!("Making an NTFS file system on the drive, at {}", r.mount_at));
            powershell(NEW_FILE_SYSTEM, &env)?;
        } else {
            step(&format!("Mounting the drive at {}", r.mount_at));
            // Windows mounts the volume a moment after the disk appears.
            let t = Instant::now();
            while let Err(e) = powershell(SET_LETTER, &env) {
                if t.elapsed() > Duration::from_secs(60) {
                    return Err(format!("cannot give the drive the letter {}: {e}", r.mount_at));
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        if !r.at_startup {
            crate::service::set_start_at_boot(&crate::service::service_name(&cfg), false)?;
            println!("It mounts when asked, not at startup.");
        }
        done.clear();
        Ok(format!("the drive {} is set up and mounted at {}", r.name, r.mount_at))
    }

    /// Finds the disk in Windows' storage view, which can lag behind the
    /// disk's arrival. Only our own disks (nasdisk's vendor) are touched.
    macro_rules! find_disk {
        () => {
            "$ErrorActionPreference = 'Stop'
$n = [int]$env:NASDISK_DISK
$d = $null
for ($i = 0; $i -lt 30 -and -not $d; $i++) {
  $d = Get-Disk -Number $n -ErrorAction SilentlyContinue
  if (-not $d) { Start-Sleep -Seconds 1; Update-HostStorageCache }
}
if (-not $d) { throw \"Windows does not show disk $n\" }
if ($d.Manufacturer -notmatch 'NASDISK') { throw \"disk $n is not a nasdisk drive ($($d.Manufacturer))\" }
"
        };
    }

    /// Makes one NTFS volume on all of a blank drive, with 16 KiB clusters
    /// as docs/install.md has it, and only then gives it its letter (so
    /// that Explorer never offers to format it).
    const NEW_FILE_SYSTEM: &str = concat!(
        find_disk!(),
        "if ($d.PartitionStyle -ne 'RAW') { throw \"disk $n is not blank ($($d.PartitionStyle)); nothing was changed\" }
if ($d.IsOffline) { Set-Disk -Number $n -IsOffline $false }
if ($d.IsReadOnly) { Set-Disk -Number $n -IsReadOnly $false }
Initialize-Disk -Number $n -PartitionStyle GPT
$p = New-Partition -DiskNumber $n -UseMaximumSize
Format-Volume -Partition $p -FileSystem NTFS -AllocationUnitSize 16384 -NewFileSystemLabel $env:NASDISK_LABEL -Confirm:$false | Out-Null
$p = Get-Partition -DiskNumber $n -PartitionNumber $p.PartitionNumber
if ([string]$p.DriveLetter -ne $env:NASDISK_LETTER) { Set-Partition -InputObject $p -NewDriveLetter $env:NASDISK_LETTER }
"
    );

    /// Gives the drive's largest partition with a file system the letter.
    const SET_LETTER: &str = concat!(
        find_disk!(),
        "$p = Get-Partition -DiskNumber $n | Where-Object { $_.Type -eq 'Basic' -or $_.Type -eq 'IFS' } | Sort-Object Size -Descending | Select-Object -First 1
if (-not $p) { throw \"disk $n has no partition with a file system yet\" }
if ([string]$p.DriveLetter -ne $env:NASDISK_LETTER) { Set-Partition -InputObject $p -NewDriveLetter $env:NASDISK_LETTER }
"
    );

    /// Writes a new file (failing if it exists).
    fn write_new(path: &Path, data: &[u8]) -> Result<(), String> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        f.write_all(data).and_then(|_| f.sync_all()).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    /// Writes a new file that only SYSTEM and administrators can read.
    fn write_new_private(path: &Path, data: &[u8]) -> Result<(), String> {
        use std::io::Write;
        if path.exists() {
            return Err(format!("{} exists already", path.display()));
        }
        let mut f = win::create_private_file(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        f.write_all(data).and_then(|_| f.sync_all()).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    /// The files a drive's settings name, and the settings file.
    fn files_of(c: &Config) -> Vec<PathBuf> {
        let mut v = vec![c.cache_path.clone(), c.status_path.clone(), c.log_path.clone(), c.file.clone()];
        v.extend(c.chap_secret_file.clone());
        v.extend(c.nas_login.as_ref().and_then(|l| l.chap.as_ref()).map(|(_, f)| f.clone()));
        v
    }

    pub(super) fn remove(r: &RemoveRequest) -> Result<String, String> {
        step("Finding the drive");
        let installed = crate::service::installed()?;
        let i = installed
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(&r.name))
            .ok_or_else(|| format!("there is no drive called {}", r.name))?;
        let conf = i.config.clone().ok_or_else(|| format!("the service {} names no settings file", i.service))?;
        let cfg = Config::load(&conf)?;
        // Files that another drive's settings name too are kept.
        let shared: Vec<PathBuf> = configs_of(&installed)
            .iter()
            .filter(|c| !c.name.eq_ignore_ascii_case(&cfg.name))
            .flat_map(files_of)
            .collect();
        let args = |cmd: &[&str]| -> Vec<String> {
            cmd.iter().map(|s| s.to_string()).chain(["-c".to_string(), conf.display().to_string()]).collect()
        };
        if i.state != "running" {
            step("Starting the drive, to write everything back");
            crate::service::command(&args(&["start"]))?;
        }
        step("Writing everything back to the NAS and releasing the volume");
        crate::service::detach(&args(&[]))?;
        step("Removing the drive's service");
        crate::service::command(&args(&["uninstall"]))?;
        // The login to the NAS volume ends too, unless another drive uses
        // the same NAS target.
        if let Some(l) = &cfg.nas_login {
            let others = configs_of(&installed);
            let same_target =
                |c: &Config| c.nas_login.as_ref().is_some_and(|o| o.target.eq_ignore_ascii_case(&l.target));
            if !others.iter().any(|c| !c.name.eq_ignore_ascii_case(&cfg.name) && same_target(c)) {
                for s in win::iscsi_sessions().unwrap_or_default() {
                    if s.target.eq_ignore_ascii_case(&l.target) {
                        match win::logout_session(&s.id) {
                            Ok(()) => println!("Logged out of {} on the NAS.", l.target),
                            Err(e) => println!("Could not log out of {} on the NAS: {e}", l.target),
                        }
                    }
                }
            }
        }
        step(if r.delete_cache { "Deleting the drive's cache and settings" } else { "Deleting the drive's settings" });
        for f in files_of(&cfg) {
            if !r.delete_cache && same_path(&f, &cfg.cache_path) {
                println!("Kept the cache {}.", f.display());
            } else if shared.iter().any(|s| same_path(s, &f)) {
                println!("Kept {}: another drive uses it.", f.display());
            } else {
                match std::fs::remove_file(&f) {
                    Ok(()) => println!("Deleted {}.", f.display()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => println!("Could not delete {}: {e}", f.display()),
                }
            }
        }
        Ok(format!("the drive {} is removed; its volume on the NAS keeps everything it holds", r.name))
    }

    /// An installed drive by its name, and its settings file.
    fn find(name: &str) -> Result<(Installed, PathBuf), String> {
        let i = crate::service::installed()?
            .into_iter()
            .find(|i| i.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("there is no drive called {name}"))?;
        let conf = i.config.clone().ok_or_else(|| format!("the service {} names no settings file", i.service))?;
        Ok((i, conf))
    }

    pub(super) fn mount(r: &NameRequest) -> Result<String, String> {
        step("Finding the drive");
        let (_, conf) = find(&r.name)?;
        step("Starting the drive's service");
        crate::service::command(&["start".to_string(), "-c".into(), conf.display().to_string()])?;
        Ok(format!("the drive {} is mounted", r.name))
    }

    pub(super) fn unmount(r: &NameRequest) -> Result<String, String> {
        step("Finding the drive");
        let (_, conf) = find(&r.name)?;
        let cfg = Config::load(&conf)?;
        step("Stopping the drive's service");
        match crate::service::stop_service(&cfg)? {
            Some(stopped) => stopped?,
            None => println!("It is not running."),
        }
        Ok(format!("the drive {} is unmounted", r.name))
    }

    pub(super) fn allow_mount(r: &NameRequest) -> Result<String, String> {
        step("Finding the drive");
        let (i, conf) = find(&r.name)?;
        let sid = requester()?;
        step("Letting this account mount and unmount the drive");
        allow(&i.service, &conf, &sid)?;
        Ok(format!("this account can mount and unmount the drive {} without administrator rights", r.name))
    }

    fn same_root(a: &str, b: &str) -> bool {
        a.trim_end_matches('\\').eq_ignore_ascii_case(b.trim_end_matches('\\'))
    }

    /// The local file system a path is on: the one whose root is the
    /// longest start of it.
    fn disk_of<'a>(disks: &'a [crate::localdisks::LocalDisk], path: &Path) -> Option<&'a crate::localdisks::LocalDisk> {
        let p = path.to_string_lossy().to_ascii_lowercase();
        disks
            .iter()
            .filter(|d| {
                let root = d.root.trim_end_matches('\\').to_ascii_lowercase();
                p.strip_prefix(&root).is_some_and(|rest| rest.starts_with('\\'))
            })
            .max_by_key(|d| d.root.len())
    }

    pub(super) fn resize_cache(r: &ResizeRequest) -> Result<String, String> {
        step("Checking the request");
        let (i, conf) = find(&r.name)?;
        let old_text = std::fs::read_to_string(&conf).map_err(|e| format!("cannot read {}: {e}", conf.display()))?;
        let cfg = Config::parse(&old_text, &conf)?;
        let meta = std::fs::metadata(&cfg.cache_path)
            .map_err(|e| format!("cannot look at the cache {}: {e}", cfg.cache_path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "the cache {} is not a file; a cache on a partition of its own is resized by hand",
                cfg.cache_path.display()
            ));
        }
        let old_size = meta.len();
        let disks = crate::localdisks::list();
        let here = disk_of(&disks, &cfg.cache_path).ok_or_else(|| {
            format!("the cache {} is not on one of this computer's own disks", cfg.cache_path.display())
        })?;
        let disk = match &r.cache_dir {
            None => here,
            Some(dir) => {
                let want = dir.to_string_lossy();
                disks
                    .iter()
                    .find(|d| same_root(&d.root, &want))
                    .ok_or_else(|| format!("{want} is not one of this computer's own disks"))?
            }
        };
        if let Some(why) = disk.unsuitable() {
            return Err(format!("{} cannot hold the cache: {why}", disk.root));
        }
        let same_disk = same_root(&disk.root, &here.root);
        let new_path = if same_disk {
            cfg.cache_path.clone()
        } else {
            cache_folder(&disk.root).join(format!("{}-cache.bin", cfg.name))
        };
        if !same_disk && new_path.exists() {
            return Err(format!("{} exists already", new_path.display()));
        }
        let room = disk.free + if same_disk { old_size } else { 0 };
        if room < r.cache_size + (1 << 30) {
            return Err(format!(
                "{} has room for a cache of at most {}",
                disk.root,
                fmt_size(room.saturating_sub(1 << 30))
            ));
        }
        let log_size = r.log_size.unwrap_or(cfg.log_size);
        check_log(log_size, r.cache_size)?;
        if same_disk && r.cache_size == old_size && log_size == cfg.log_size {
            return Err(format!("the cache is {} with this write log already", fmt_size(old_size)));
        }
        let new_text = set_settings(
            &old_text,
            &[
                ("cache_path", new_path.display().to_string()),
                ("cache_size", r.cache_size.to_string()),
                ("log_size", log_size.to_string()),
            ],
        );
        let new_cfg = Config::parse(&new_text, &conf).map_err(|e| format!("the new settings are not valid: {e}"))?;
        if new_cfg.cache_path != new_path {
            return Err("the cache's path cannot be named in the settings (a # in a folder's name?)".into());
        }
        let args = |cmd: &[&str]| -> Vec<String> {
            cmd.iter().map(|s| s.to_string()).chain(["-c".to_string(), conf.display().to_string()]).collect()
        };

        let mounted = i.state == "running";
        if !mounted {
            step("Starting the drive, to write everything back");
            crate::service::command(&args(&["start"]))?;
        }
        step("Writing everything back to the NAS and releasing the volume");
        crate::service::detach(&args(&[]))?;

        step(&format!("Making a new {} cache on {}", fmt_size(r.cache_size), disk.root.trim_end_matches('\\')));
        if !same_disk {
            private_dir(new_path.parent().unwrap_or(Path::new(&disk.root)))?;
        }
        // Rewritten in place, so that it keeps its permissions.
        std::fs::write(&conf, &new_text).map_err(|e| format!("cannot write {}: {e}", conf.display()))?;
        if let Err(e) = crate::admin::cache_create(&args(&["--replace"])) {
            println!("Could not make the new cache: {e}");
            step("Putting the old settings back");
            if let Err(e) = std::fs::write(&conf, &old_text) {
                println!("Could not write {}: {e}", conf.display());
            }
            if !same_disk {
                let _ = std::fs::remove_file(&new_path);
            }
            // Everything is on the NAS: an empty cache of the old size
            // will do where the old one is gone.
            if !cfg.cache_path.exists() {
                if let Err(e) = crate::admin::cache_create(&args(&[])) {
                    println!("Could not make a cache of the old size either: {e}");
                }
            }
            if mounted {
                if let Err(e) = crate::service::command(&args(&["start"])) {
                    println!("Could not mount the drive again: {e}");
                }
            }
            return Err(format!("cannot make the new cache: {e}"));
        }
        if !same_disk {
            match std::fs::remove_file(&cfg.cache_path) {
                Ok(()) => println!("Deleted the old cache {}.", cfg.cache_path.display()),
                Err(e) => println!("Could not delete the old cache {}: {e}", cfg.cache_path.display()),
            }
        }
        if mounted {
            step("Mounting the drive again");
            crate::service::command(&args(&["start"]))?;
        }
        Ok(format!(
            "the cache of {} is now {} on {}, empty: it fills again as the drive is used",
            r.name,
            fmt_size(r.cache_size),
            disk.root.trim_end_matches('\\')
        ))
    }

    pub(super) fn grow(r: &NameRequest) -> Result<String, String> {
        step("Finding the drive");
        let (i, conf) = find(&r.name)?;
        let cfg = Config::load(&conf)?;
        let c = ["-c".to_string(), conf.display().to_string()];
        let start = || crate::service::command(&[&["start".to_string()][..], &c].concat());
        let mounted = i.state == "running";
        if mounted {
            step("Unmounting the drive");
            if let Some(stopped) = crate::service::stop_service(&cfg)? {
                stopped?;
            }
        }
        step("Growing the drive to fill its volume on the NAS");
        if let Err(e) = crate::admin::image_grow(&c) {
            if mounted {
                if let Err(e) = start() {
                    println!("Could not mount the drive again: {e}");
                }
            }
            return Err(e);
        }
        step("Mounting the drive");
        start()?;
        step("Growing its file system");
        let number = read_status(&cfg.status_path)?
            .get("drive")
            .and_then(|d| d.strip_prefix("logged in, disk "))
            .and_then(|n| n.trim().parse::<u32>().ok())
            .ok_or("the drive grew, but the service does not say which disk it is, to grow its file system")?
            .to_string();
        let printed = powershell(GROW_FILE_SYSTEM, &[("NASDISK_DISK", number.as_str())]).map_err(|e| {
            format!("the drive grew, but its file system did not ({e}); Disk Management's Extend Volume grows it")
        })?;
        if !mounted {
            step("Unmounting the drive again");
            if let Some(stopped) = crate::service::stop_service(&cfg)? {
                stopped?;
            }
        }
        Ok(match printed.lines().filter_map(|l| l.trim().parse::<u64>().ok()).next_back() {
            Some(size) => format!("the drive {} is now {}, and so is its file system", r.name, fmt_size(size)),
            None => format!("the drive {} and its file system now fill its volume on the NAS", r.name),
        })
    }

    /// Grows the drive's largest partition with a file system, and the file
    /// system on it, to the end of the disk, and prints its size.
    const GROW_FILE_SYSTEM: &str = concat!(
        find_disk!(),
        "Update-Disk -Number $n
$p = Get-Partition -DiskNumber $n | Where-Object { $_.Type -eq 'Basic' -or $_.Type -eq 'IFS' } | Sort-Object Size -Descending | Select-Object -First 1
if (-not $p) { throw \"disk $n has no partition with a file system\" }
$max = (Get-PartitionSupportedSize -DiskNumber $n -PartitionNumber $p.PartitionNumber).SizeMax
if ($max -gt $p.Size + 1MB) { Resize-Partition -DiskNumber $n -PartitionNumber $p.PartitionNumber -Size $max }
(Get-Partition -DiskNumber $n -PartitionNumber $p.PartitionNumber).Size
"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "# from the app
name = Media
nas_portal = 192.0.2.10:3260
nas_target = iqn.2005-10.org.freenas.ctl:media
nas_serial = 6589cfc000000a1b
nas_chap_user = mypc
nas_chap_secret = abc#def=ghi123
cache_dir = /
cache_size = 200G
log_size = 12G
format = yes
mount_at = /mnt/media
label = Media
at_startup = no
end
name = ignored after end
";

    fn windows_mount(text: &str) -> String {
        if cfg!(windows) {
            text.replace("mount_at = /mnt/media", "mount_at = m:").replace("cache_dir = /", "cache_dir = C:\\")
        } else {
            text.to_string()
        }
    }

    #[test]
    fn a_full_request() {
        let r = SetupRequest::parse(&windows_mount(FULL)).unwrap();
        assert_eq!(r.name, "media");
        assert_eq!(r.portal, "192.0.2.10:3260");
        assert_eq!(r.target, "iqn.2005-10.org.freenas.ctl:media");
        // A secret keeps its # and =.
        assert_eq!(r.chap, Some(("mypc".into(), "abc#def=ghi123".into())));
        assert_eq!(r.cache_size, 200 << 30);
        assert_eq!(r.log_size, 12 << 30);
        assert!(r.format && !r.erase_other_data && !r.at_startup);
        assert_eq!(r.mount_at, if cfg!(windows) { "M:" } else { "/mnt/media" });
    }

    #[test]
    fn bad_requests() {
        let base = windows_mount(FULL);
        let with = |from: &str, to: &str| {
            assert!(base.contains(from), "{from}");
            SetupRequest::parse(&base.replace(from, to)).unwrap_err()
        };
        assert!(with("name = Media", "name = my drive").contains("drive name"));
        assert!(with("name = Media", "name = -x").contains("drive name"));
        assert!(with("nas_target = iqn.2005-10.org.freenas.ctl:media", "nas_target = media").contains("iSCSI name"));
        assert!(with("nas_chap_secret = abc#def=ghi123", "nas_chap_secret = short").contains("12 to 16"));
        assert!(with("nas_chap_secret = abc#def=ghi123\n", "").contains("both"));
        assert!(with("cache_size = 200G", "cache_size = 100M").contains("at least 1G"));
        assert!(with("log_size = 12G", "log_size = 1M").contains("log_size"));
        assert!(with("log_size = 12G", "log_size = 150G").contains("log_size"));
        assert!(with("format = yes", "format = maybe").contains("yes or no"));
        assert!(with("label = Media", "label = a\"b").contains("label"));
        assert!(with("label = Media", "label = Media\nlabel = Again").contains("twice"));
        assert!(with("label = Media", "colour = blue").contains("unknown key"));
        assert!(with("nas_serial = 6589cfc000000a1b\n", "").contains("no nas_serial"));
        if cfg!(windows) {
            assert!(with("mount_at = m:", "mount_at = C:").contains("D: to Z:"));
            assert!(with("mount_at = m:", "mount_at = M:\\x").contains("drive letter"));
        } else {
            assert!(with("mount_at = /mnt/media", "mount_at = media").contains("full path"));
        }
        assert!(SetupRequest::parse("no equals sign").unwrap_err().contains("key = value"));
    }

    #[test]
    fn defaults() {
        let text = windows_mount(FULL)
            .replace("log_size = 12G\n", "")
            .replace("format = yes\n", "")
            .replace("label = Media\n", "")
            .replace("at_startup = no\n", "");
        let r = SetupRequest::parse(&text).unwrap();
        assert_eq!(r.log_size, 0);
        assert!(!r.format && r.at_startup);
        assert_eq!(r.label, "media");
    }

    #[test]
    fn remove_requests() {
        assert_eq!(
            RemoveRequest::parse("name = Games\n").unwrap(),
            RemoveRequest { name: "games".into(), delete_cache: true }
        );
        assert!(!RemoveRequest::parse("name = games\ndelete_cache = no").unwrap().delete_cache);
        assert!(RemoveRequest::parse("delete_cache = no").unwrap_err().contains("no name"));
        assert!(RemoveRequest::parse("name = games\nforce = yes").unwrap_err().contains("unknown key"));
    }

    #[test]
    fn requests_without_keys() {
        assert_eq!(no_keys(""), Ok(()));
        assert_eq!(no_keys("# nothing\nend\n"), Ok(()));
        assert!(no_keys("name = games\n").unwrap_err().contains("unknown key"));
    }

    #[test]
    fn name_requests() {
        assert_eq!(NameRequest::parse("name = Games\nend\n").unwrap(), NameRequest { name: "games".into() });
        assert!(NameRequest::parse("").unwrap_err().contains("no name"));
        assert!(NameRequest::parse("name = games\nletter = G:").unwrap_err().contains("unknown key"));
        assert!(NameRequest::parse("name = ../x").is_err());
    }

    #[test]
    fn resize_requests() {
        let r = ResizeRequest::parse("name = Games\ncache_size = 300G\nend\n").unwrap();
        assert_eq!(r, ResizeRequest { name: "games".into(), cache_size: 300 << 30, log_size: None, cache_dir: None });
        let r = ResizeRequest::parse(&windows_mount("name = games\ncache_size = 2G\nlog_size = 0\ncache_dir = /\n"))
            .unwrap();
        assert_eq!((r.log_size, r.cache_dir.is_some()), (Some(0), true));
        for (bad, why) in [
            ("cache_size = 2G", "no name"),
            ("name = games", "no cache_size"),
            ("name = games\ncache_size = 512M", "at least 1G"),
            ("name = games\ncache_size = 2G\nlog_size = 2G", "half of cache_size"),
            ("name = games\ncache_size = 2G\ncache_dir = nasdisk", "full path"),
            ("name = games\ncache_size = 2G\nformat = yes", "unknown key"),
        ] {
            assert!(ResizeRequest::parse(bad).unwrap_err().contains(why), "{bad:?}");
        }
    }

    #[test]
    fn settings_are_changed_in_place() {
        let text = "# games\r\nname = games\r\ncache_path = C:\\old\\games.bin   # the SSD\r\ncache_size=48G\r\n\
                    cache_size = 50G\r\nlisten = 127.0.0.1:3261\r\n";
        let changed = set_settings(
            text,
            &[
                ("cache_path", r"D:\nasdisk\games-cache.bin".into()),
                ("cache_size", "300G".into()),
                ("log_size", "8G".into()),
            ],
        );
        assert_eq!(
            changed,
            "# games\nname = games\ncache_path = D:\\nasdisk\\games-cache.bin\ncache_size = 300G\nlisten = \
             127.0.0.1:3261\nlog_size = 8G\n"
        );
        // A key in a comment is not a setting.
        assert_eq!(
            set_settings("# cache_size = 1G\n", &[("cache_size", "2G".into())]),
            "# cache_size = 1G\ncache_size = 2G\n"
        );
    }

    #[test]
    fn service_permissions_gain_an_entry_for_the_account() {
        // What sc sdshow shows for a new service on Windows 11.
        let default = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWLOCRRC;;;IU)\
                       (A;;CCLCSWLOCRRC;;;SU)";
        let sid = "S-1-5-21-1004336348-1177238915-682003330-1001";
        let with = dacl_with_user(default, sid, sid).unwrap().unwrap();
        assert_eq!(with, format!("{default}(A;;CCLCSWRPLOCRRC;;;{sid})"));
        // Once is enough; another account gets its own entry.
        assert_eq!(dacl_with_user(&with, sid, sid).unwrap(), None);
        let other = "S-1-5-21-1004336348-1177238915-682003330-1002";
        assert!(dacl_with_user(&with, other, other)
            .unwrap()
            .unwrap()
            .ends_with(&format!(";;;{sid})(A;;CCLCSWRPLOCRRC;;;{other})")));
        // Windows writes the computer's own Administrator account back as
        // LA: that entry is the same one.
        let admin = "S-1-5-21-1004336348-1177238915-682003330-500";
        let shown = format!("{default}(A;;CCLCSWRPLOCRRC;;;LA)");
        assert_eq!(dacl_with_user(&shown, admin, "LA").unwrap(), None);
        assert!(dacl_with_user(&shown, sid, sid).unwrap().is_some());
        // Nothing but a SID goes into the permissions.
        for bad in ["", "BA", "S-1-5-21-1)(A;;GA;;;WD", "S-1-", "S-1-5--1", "s-1-5-18"] {
            assert!(dacl_with_user(default, bad, bad).is_err(), "{bad:?}");
        }
        assert!(dacl_with_user("D:NO_ACCESS_CONTROL", sid, sid).is_err());
        assert!(dacl_with_user("O:BAG:SY", sid, sid).is_err());
    }
}
