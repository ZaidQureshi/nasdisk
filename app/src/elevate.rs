//! Runs nasdisk once with administrator rights, which the system asks the
//! person for: UAC on Windows, polkit (pkexec) on Linux, the password
//! dialog on macOS. The app itself never has them.

use std::path::{Path, PathBuf};

/// Runs `program args` as an administrator and waits for it. An error says
/// what went wrong, or that the person said no.
pub fn run(program: &Path, args: &[&str]) -> Result<(), String> {
    let program = absolute(program)?;
    imp::run(&program, args)
}

/// The program's full path: the system's prompt shows it, and pkexec
/// needs it.
fn absolute(program: &Path) -> Result<PathBuf, String> {
    if program.is_absolute() {
        return Ok(program.to_path_buf());
    }
    if program.components().count() > 1 {
        return std::path::absolute(program).map_err(|e| format!("{}: {e}", program.display()));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("cannot find {}: install nasdisk, or put it beside the app", program.display()))
}

/// One argument for a Windows command line, quoted as CommandLineToArgvW
/// reads it back.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn quote_windows(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// One argument for a shell command line inside AppleScript's `do shell
/// script "..."`: single-quoted for the shell, then escaped for the
/// AppleScript string.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn quote_applescript_shell(arg: &str) -> String {
    let shell = format!("'{}'", arg.replace('\'', r"'\''"));
    shell.replace('\\', r"\\").replace('"', r#"\""#)
}

#[cfg(windows)]
mod imp {
    use super::quote_windows;
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    /// SHELLEXECUTEINFOW.
    #[repr(C)]
    struct ShellExecuteInfo {
        size: u32,
        mask: u32,
        window: *mut c_void,
        verb: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show: i32,
        instance: *mut c_void,
        id_list: *mut c_void,
        class: *const u16,
        class_key: *mut c_void,
        hot_key: u32,
        icon_or_monitor: *mut c_void,
        process: *mut c_void,
    }

    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x40;
    const SEE_MASK_NOASYNC: u32 = 0x100;
    const SW_HIDE: i32 = 0;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const ERROR_CANCELLED: i32 = 1223;

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteExW(info: *mut ShellExecuteInfo) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn GetExitCodeProcess(process: *mut c_void, code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    pub fn run(program: &Path, args: &[&str]) -> Result<(), String> {
        let verb = wide(OsStr::new("runas"));
        let file = wide(program.as_os_str());
        let params = wide(OsStr::new(&args.iter().map(|a| quote_windows(a)).collect::<Vec<_>>().join(" ")));
        let mut info = ShellExecuteInfo {
            size: size_of::<ShellExecuteInfo>() as u32,
            mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            window: null_mut(),
            verb: verb.as_ptr(),
            file: file.as_ptr(),
            parameters: params.as_ptr(),
            directory: null(),
            show: SW_HIDE,
            instance: null_mut(),
            id_list: null_mut(),
            class: null(),
            class_key: null_mut(),
            hot_key: 0,
            icon_or_monitor: null_mut(),
            process: null_mut(),
        };
        // SAFETY: the structure is filled in and its strings outlive the
        // call.
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_CANCELLED) {
                return Err("Windows did not get permission (the prompt was cancelled)".into());
            }
            return Err(format!("cannot run {}: {e}", program.display()));
        }
        if info.process.is_null() {
            return Err(format!("{} did not start", program.display()));
        }
        let mut code = 1u32;
        // SAFETY: a process handle that ShellExecuteExW opened for us, waited
        // on and closed once.
        unsafe {
            WaitForSingleObject(info.process, INFINITE);
            GetExitCodeProcess(info.process, &mut code);
            CloseHandle(info.process);
        }
        if code == 0 {
            Ok(())
        } else {
            Err(format!("nasdisk {} failed (exit code {code})", args.first().copied().unwrap_or("")))
        }
    }

    const _: () = assert!(size_of::<ShellExecuteInfo>() == if cfg!(target_pointer_width = "64") { 112 } else { 60 });
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::Path;
    use std::process::Command;

    pub fn run(program: &Path, args: &[&str]) -> Result<(), String> {
        let out = Command::new("pkexec")
            .arg(program)
            .args(args)
            .output()
            .map_err(|e| format!("cannot run pkexec, which asks for administrator rights: {e}"))?;
        match out.status.code() {
            Some(0) => Ok(()),
            Some(126) => Err("the system did not give permission (the prompt was cancelled)".into()),
            _ => {
                let err = String::from_utf8_lossy(&out.stderr);
                Err(err.trim().trim_start_matches("nasdisk: ").to_string())
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::quote_applescript_shell;
    use std::path::Path;
    use std::process::Command;

    pub fn run(program: &Path, args: &[&str]) -> Result<(), String> {
        let mut line = quote_applescript_shell(&program.to_string_lossy());
        for a in args {
            line.push(' ');
            line.push_str(&quote_applescript_shell(a));
        }
        let script = format!("do shell script \"{line}\" with administrator privileges");
        let out = Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .output()
            .map_err(|e| format!("cannot run osascript, which asks for administrator rights: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("(-128)") {
            return Err("macOS did not get permission (the prompt was cancelled)".into());
        }
        Err(err.trim().trim_start_matches("nasdisk: ").to_string())
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod imp {
    use std::path::Path;

    pub fn run(_program: &Path, _args: &[&str]) -> Result<(), String> {
        Err("nasdisk runs on Windows, Linux and macOS only".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_quoting() {
        assert_eq!(quote_windows("stop"), "stop");
        assert_eq!(quote_windows(r"C:\ProgramData\nasdisk\games.conf"), r"C:\ProgramData\nasdisk\games.conf");
        assert_eq!(quote_windows(r"C:\My Drives\a.conf"), r#""C:\My Drives\a.conf""#);
        assert_eq!(quote_windows(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote_windows(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_windows(""), r#""""#);
    }

    #[test]
    fn applescript_quoting() {
        assert_eq!(quote_applescript_shell("/usr/local/bin/nasdisk"), "'/usr/local/bin/nasdisk'");
        assert_eq!(quote_applescript_shell("it's"), r"'it'\\''s'");
        assert_eq!(quote_applescript_shell(r#"a "b""#), r#"'a \"b\"'"#);
    }

    #[test]
    fn programs_are_found_by_their_full_path() {
        let sh = if cfg!(windows) { "cmd.exe" } else { "sh" };
        assert!(absolute(Path::new(sh)).unwrap().is_absolute());
        assert!(absolute(Path::new("no-such-program-nasdisk")).is_err());
    }
}
