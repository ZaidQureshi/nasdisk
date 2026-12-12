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

/// Runs `program command --pipe NAME` as an administrator, as `nasdisk
/// setup` and `nasdisk remove` take a request: sends it the request, passes
/// each step it starts on to `progress`, and returns what its `done:` line
/// says, or its `error:` line as the error.
pub fn run_with_request(
    program: &Path,
    command: &str,
    request: &str,
    progress: &dyn Fn(&str),
) -> Result<String, String> {
    let program = absolute(program)?;
    imp::run_with_request(&program, command, request, progress)
}

/// Reads the lines a `setup` or `remove` run sends back: `step: ...` as
/// each step starts, then `done: ...` or `error: ...`; other lines are
/// details.
#[derive(Default)]
pub struct Outcome {
    partial: Vec<u8>,
    result: Option<Result<String, String>>,
    /// The last detail lines, for an error that says too little.
    details: Vec<String>,
}

impl Outcome {
    /// Takes what arrived, which may end in the middle of a line.
    pub fn take(&mut self, bytes: &[u8], progress: &dyn Fn(&str)) {
        self.partial.extend_from_slice(bytes);
        while let Some(end) = self.partial.iter().position(|&b| b == b'\n' || b == b'\r') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            self.line(String::from_utf8_lossy(&line).trim(), progress);
        }
    }

    fn line(&mut self, line: &str, progress: &dyn Fn(&str)) {
        if self.result.is_some() || line.is_empty() {
            return;
        }
        if let Some(step) = line.strip_prefix("step: ") {
            progress(step.trim());
        } else if let Some(done) = line.strip_prefix("done: ") {
            self.result = Some(Ok(done.trim().to_string()));
        } else if let Some(error) = line.strip_prefix("error: ") {
            self.result = Some(Err(error.trim().to_string()));
        } else {
            if self.details.len() == 3 {
                self.details.remove(0);
            }
            self.details.push(line.to_string());
        }
    }

    /// How the run ended, once its output has ended and it exited with
    /// `code`.
    pub fn finish(mut self, code: u32, progress: &dyn Fn(&str)) -> Result<String, String> {
        let rest = std::mem::take(&mut self.partial);
        self.line(String::from_utf8_lossy(&rest).trim(), progress);
        match self.result {
            Some(r) => r,
            None if self.details.iter().any(|d| d.contains("unknown command")) => {
                Err("the nasdisk program on this computer is older than the app: install the new one".into())
            }
            None => {
                let said = self.details.join(" ");
                let said = said.trim_start_matches("nasdisk: ");
                Err(format!(
                    "nasdisk stopped (exit code {code}) without saying how it went{}",
                    if said.is_empty() { String::new() } else { format!(": {said}") }
                ))
            }
        }
    }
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

/// Setting drives up and removing them from the app: Windows first.
#[cfg_attr(windows, allow(dead_code))]
pub const LATER: &str = "setting drives up and removing them from the app comes to Linux and macOS later: for now, \
                         docs/linux.md and docs/macos.md show the commands";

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
    use super::{quote_windows, Outcome};
    use std::ffi::{c_void, OsStr};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    type Handle = *mut c_void;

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

    /// OVERLAPPED.
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: Handle,
    }

    /// SECURITY_ATTRIBUTES.
    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }

    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x40;
    const SEE_MASK_NOASYNC: u32 = 0x100;
    const SW_HIDE: i32 = 0;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const ERROR_CANCELLED: i32 = 1223;
    const PIPE_ACCESS_DUPLEX: u32 = 0x3;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x8;
    const ERROR_BROKEN_PIPE: i32 = 109;
    const ERROR_PIPE_CONNECTED: i32 = 535;
    const ERROR_IO_PENDING: i32 = 997;
    const WAIT_OBJECT_0: u32 = 0;
    const SDDL_REVISION_1: u32 = 1;
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;
    /// How long nasdisk may take to connect once it runs.
    const CONNECT_MS: u32 = 120_000;
    /// Only SYSTEM and administrators (nasdisk with the rights the person
    /// gave it) may open the pipe: not the person's other programs, which
    /// run without them.
    const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteExW(info: *mut ShellExecuteInfo) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
        fn WaitForMultipleObjects(count: u32, handles: *const Handle, all: i32, ms: u32) -> u32;
        fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
        fn GetProcessId(process: Handle) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            instances: u32,
            out_size: u32,
            in_size: u32,
            timeout: u32,
            security: *const SecurityAttributes,
        ) -> Handle;
        fn ConnectNamedPipe(pipe: Handle, overlapped: *mut Overlapped) -> i32;
        fn GetNamedPipeClientProcessId(pipe: Handle, id: *mut u32) -> i32;
        fn CreateEventW(security: *const c_void, manual: i32, initial: i32, name: *const u16) -> Handle;
        fn ReadFile(file: Handle, buf: *mut u8, len: u32, read: *mut u32, overlapped: *mut Overlapped) -> i32;
        fn WriteFile(file: Handle, buf: *const u8, len: u32, written: *mut u32, overlapped: *mut Overlapped) -> i32;
        fn GetOverlappedResult(file: Handle, overlapped: *mut Overlapped, done: *mut u32, wait: i32) -> i32;
        fn CancelIoEx(file: Handle, overlapped: *mut Overlapped) -> i32;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(algorithm: *mut c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
    }

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    /// A handle closed when dropped.
    struct Owned(Handle);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: a handle this module opened, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Starts `program parameters` as an administrator: the system asks the
    /// person first. Returns the process.
    fn launch(program: &Path, parameters: &str) -> Result<Owned, String> {
        let verb = wide(OsStr::new("runas"));
        let file = wide(program.as_os_str());
        let params = wide(OsStr::new(parameters));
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
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_CANCELLED) {
                return Err("Windows did not get permission (the prompt was cancelled)".into());
            }
            return Err(format!("cannot run {}: {e}", program.display()));
        }
        if info.process.is_null() {
            return Err(format!("{} did not start", program.display()));
        }
        Ok(Owned(info.process))
    }

    fn exit_code(process: &Owned) -> u32 {
        let mut code = 1u32;
        // SAFETY: a process handle with the rights ShellExecuteExW gave.
        unsafe {
            WaitForSingleObject(process.0, INFINITE);
            GetExitCodeProcess(process.0, &mut code);
        }
        code
    }

    pub fn run(program: &Path, args: &[&str]) -> Result<(), String> {
        let process = launch(program, &args.iter().map(|a| quote_windows(a)).collect::<Vec<_>>().join(" "))?;
        match exit_code(&process) {
            0 => Ok(()),
            code => Err(format!("nasdisk {} failed (exit code {code})", args.first().copied().unwrap_or(""))),
        }
    }

    /// `nasdisk-` and 32 random hexadecimal digits.
    fn pipe_name() -> Result<String, String> {
        let mut b = [0u8; 16];
        // SAFETY: the buffer's length is passed; no algorithm handle with
        // the system's preferred generator.
        let status =
            unsafe { BCryptGenRandom(null_mut(), b.as_mut_ptr(), b.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
        if status != 0 {
            return Err(format!("cannot get random bytes (status {status:#x})"));
        }
        Ok(format!("nasdisk-{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>()))
    }

    /// The pipe: one instance, local clients only, overlapped.
    fn create_pipe(name: &str) -> Result<Owned, String> {
        let sddl = wide(OsStr::new(PIPE_SDDL));
        let mut descriptor = null_mut();
        // SAFETY: a NUL-terminated SDDL string; the descriptor is freed
        // below with LocalFree, as the call requires.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(format!("cannot make the pipe's permissions: {}", io::Error::last_os_error()));
        }
        let sa = SecurityAttributes { length: size_of::<SecurityAttributes>() as u32, descriptor, inherit: 0 };
        let path = wide(OsStr::new(&format!(r"\\.\pipe\{name}")));
        // SAFETY: valid name and security attributes, alive for the call.
        let h = unsafe {
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64 << 10,
                64 << 10,
                0,
                &sa,
            )
        };
        let e = io::Error::last_os_error();
        // SAFETY: the descriptor ConvertStringSecurityDescriptor... made.
        unsafe { LocalFree(descriptor) };
        if h.is_null() || h as isize == -1 {
            return Err(format!("cannot make a pipe for nasdisk: {e}"));
        }
        Ok(Owned(h))
    }

    /// An event for overlapped I/O, set when an operation completes.
    fn event() -> Result<Owned, String> {
        // SAFETY: no name or security attributes; manual reset, as
        // overlapped I/O needs.
        let h = unsafe { CreateEventW(null(), 1, 0, null()) };
        if h.is_null() {
            return Err(format!("cannot make an event: {}", io::Error::last_os_error()));
        }
        Ok(Owned(h))
    }

    fn overlapped(ev: &Owned) -> Overlapped {
        Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, event: ev.0 }
    }

    /// Waits for nasdisk to connect, or to end first.
    fn connect(pipe: &Owned, process: &Owned, ev: &Owned) -> Result<(), String> {
        let mut ov = overlapped(ev);
        // SAFETY: an overlapped pipe handle; `ov` lives until the operation
        // has completed or been cancelled and waited for.
        if unsafe { ConnectNamedPipe(pipe.0, &mut ov) } != 0 {
            return Ok(());
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(ERROR_PIPE_CONNECTED) => return Ok(()),
            Some(ERROR_IO_PENDING) => {}
            _ => return Err(format!("cannot wait for nasdisk: {}", io::Error::last_os_error())),
        }
        let handles = [ev.0, process.0];
        // SAFETY: two valid handles.
        let r = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, CONNECT_MS) };
        let mut n = 0u32;
        if r == WAIT_OBJECT_0 {
            // SAFETY: the operation has completed.
            if unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut n, 0) } != 0 {
                return Ok(());
            }
            return Err(format!("nasdisk could not connect: {}", io::Error::last_os_error()));
        }
        // SAFETY: cancels the connect and waits until Windows is done with
        // `ov`.
        unsafe {
            CancelIoEx(pipe.0, &mut ov);
            GetOverlappedResult(pipe.0, &mut ov, &mut n, 1);
        }
        if r == WAIT_OBJECT_0 + 1 {
            Err(format!("nasdisk stopped before it read the request (exit code {})", exit_code(process)))
        } else {
            Err("nasdisk did not connect within 2 minutes".into())
        }
    }

    /// Reads what arrived; 0 once nasdisk has closed its end.
    fn read(pipe: &Owned, ev: &Owned, buf: &mut [u8]) -> Result<usize, String> {
        let mut ov = overlapped(ev);
        let mut n = 0u32;
        // SAFETY: the buffer outlives the operation, which is waited for.
        let ok = unsafe { ReadFile(pipe.0, buf.as_mut_ptr(), buf.len() as u32, null_mut(), &mut ov) } != 0
            || io::Error::last_os_error().raw_os_error() == Some(ERROR_IO_PENDING);
        // SAFETY: waits for the operation started above.
        if ok && unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut n, 1) } != 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(ERROR_BROKEN_PIPE) {
            return Ok(0);
        }
        Err(format!("cannot read from nasdisk: {e}"))
    }

    fn write_all(pipe: &Owned, ev: &Owned, mut data: &[u8]) -> Result<(), String> {
        while !data.is_empty() {
            let mut ov = overlapped(ev);
            let mut n = 0u32;
            // SAFETY: the data outlives the operation, which is waited for.
            let ok = unsafe { WriteFile(pipe.0, data.as_ptr(), data.len() as u32, null_mut(), &mut ov) } != 0
                || io::Error::last_os_error().raw_os_error() == Some(ERROR_IO_PENDING);
            // SAFETY: waits for the operation started above.
            if !ok || unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut n, 1) } == 0 {
                return Err(format!("cannot send nasdisk the request: {}", io::Error::last_os_error()));
            }
            data = &data[n as usize..];
        }
        Ok(())
    }

    pub fn run_with_request(
        program: &Path,
        command: &str,
        request: &str,
        progress: &dyn Fn(&str),
    ) -> Result<String, String> {
        let name = pipe_name()?;
        let pipe = create_pipe(&name)?;
        let ev = event()?;
        let process = launch(program, &format!("{command} --pipe {name}"))?;
        connect(&pipe, &process, &ev)?;
        // Only the nasdisk just started may be at the other end.
        let mut client = 0u32;
        // SAFETY: a connected pipe and a process handle.
        let ok = unsafe { GetNamedPipeClientProcessId(pipe.0, &mut client) } != 0;
        // SAFETY: as above.
        if !ok || client != unsafe { GetProcessId(process.0) } {
            return Err("another program connected to the app's pipe; nothing was sent".into());
        }
        write_all(&pipe, &ev, format!("{}\nend\n", request.trim_end()).as_bytes())?;
        let mut out = Outcome::default();
        let mut buf = [0u8; 4096];
        loop {
            let n = read(&pipe, &ev, &mut buf)?;
            if n == 0 {
                break;
            }
            out.take(&buf[..n], progress);
        }
        out.finish(exit_code(&process), progress)
    }

    const _: () = assert!(size_of::<ShellExecuteInfo>() == if cfg!(target_pointer_width = "64") { 112 } else { 60 });
    const _: () = assert!(size_of::<Overlapped>() == if cfg!(target_pointer_width = "64") { 32 } else { 20 });
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::Path;
    use std::process::Command;

    pub fn run_with_request(_: &Path, _: &str, _: &str, _: &dyn Fn(&str)) -> Result<String, String> {
        Err(super::LATER.into())
    }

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

    pub fn run_with_request(_: &Path, _: &str, _: &str, _: &dyn Fn(&str)) -> Result<String, String> {
        Err(super::LATER.into())
    }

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

    pub fn run_with_request(_: &Path, _: &str, _: &str, _: &dyn Fn(&str)) -> Result<String, String> {
        Err(super::LATER.into())
    }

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
    fn outcomes() {
        let steps = std::cell::RefCell::new(Vec::new());
        let say = |s: &str| steps.borrow_mut().push(s.to_string());
        let mut o = Outcome::default();
        // Lines arrive in pieces, with Windows line ends and progress
        // that rewrites its line.
        o.take(b"step: Checking the request\r\nWrote C:\\ProgramData\\nasdisk\\m.conf.\r\nstep: Creat", &say);
        o.take(b"ing the cache\r\nzero-filling: 5%\rzero-filling: 10%\r\n", &say);
        o.take(b"done: the drive m is set up", &say);
        assert_eq!(o.finish(0, &say).unwrap(), "the drive m is set up");
        assert_eq!(steps.borrow().as_slice(), ["Checking the request", "Creating the cache"]);

        let mut o = Outcome::default();
        o.take(
            b"step: Finding the drive\nerror: there is no drive called x\nnasdisk: there is no drive called x\n",
            &say,
        );
        assert_eq!(o.finish(1, &say).unwrap_err(), "there is no drive called x");

        let mut o = Outcome::default();
        o.take(b"nasdisk: unknown command \"setup\"\n\nUsage: nasdisk <command> [options]\n", &say);
        assert!(o.finish(1, &say).unwrap_err().contains("older than the app"));

        let o = Outcome::default();
        assert_eq!(o.finish(3, &say).unwrap_err(), "nasdisk stopped (exit code 3) without saying how it went");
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
