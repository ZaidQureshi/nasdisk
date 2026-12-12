//! Where the app's facts come from and where its changes go: the real
//! `nasdisk` program, or the demo (`--demo`), which makes up drives and
//! changes nothing on the computer.
//!
//! The app never has administrator rights. It reads through commands that
//! need none (`nasdisk drives --json`, `nasdisk local-disks --json`) and
//! the drives' status files, which everyone may read. Each change runs
//! nasdisk once with administrator rights, which the system asks the person
//! for (UAC on Windows, polkit on Linux, the password dialog on macOS).

use crate::model::{DriveInfo, DriveList, FoundVolume, LocalDisk, LocalDiskList, NasFind, Status};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// The NAS to look for volumes on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NasAddress {
    /// Host name or address.
    pub host: String,
    pub port: u16,
    /// CHAP sign-in, if the NAS asks for one.
    pub chap_user: String,
    pub chap_secret: String,
}

/// What a NAS volume holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Contents {
    /// Nothing yet: zeros.
    Blank,
    /// A nasdisk drive already, with its label.
    Nasdisk(String),
    /// Something else, which setting it up would erase: what it looks like
    /// ("an NTFS file system").
    Other(String),
    /// nasdisk could not look at it: why.
    Unknown(String),
}

/// A volume (an iSCSI target's disk) on the NAS.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NasVolume {
    /// The iSCSI target's name.
    pub target: String,
    pub size: u64,
    /// Its SCSI serial number: how nasdisk finds it again.
    pub serial: String,
    pub contents: Contents,
    /// The drive on this computer that already uses it.
    pub in_use_by: Option<String>,
}

impl Default for Contents {
    fn default() -> Contents {
        Contents::Unknown(String::new())
    }
}

impl NasVolume {
    /// Whether a new drive can be made from it: nasdisk finds it again by
    /// its serial number.
    pub fn usable(&self) -> bool {
        self.in_use_by.is_none() && !matches!(self.contents, Contents::Unknown(_)) && !self.serial.is_empty()
    }
}

impl NasVolume {
    /// The short name a NAS gives its targets: the IQN's last part.
    pub fn short_name(&self) -> &str {
        self.target.rsplit([':', '.']).next().unwrap_or(&self.target)
    }
}

/// A new drive, as the Add a drive steps describe it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub name: String,
    pub nas: NasAddress,
    pub volume: NasVolume,
    /// The file system the cache goes on (`C:\`, `/`).
    pub cache_root: String,
    pub cache_size: u64,
    /// Fast writes (a write log on the SSD); without, writes go straight to
    /// the NAS.
    pub write_log: u64,
    /// Windows: the drive letter; elsewhere the folder to mount it at.
    pub mount_at: String,
    pub label: String,
    pub at_startup: bool,
    /// Erase the volume and make a new file system on it.
    pub format: bool,
}

/// A new cache for a drive, as the Resize the cache card describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheChange {
    /// The file system the new cache goes on (`C:\`, `/`); `None` keeps it
    /// where it is.
    pub cache_root: Option<String>,
    pub cache_size: u64,
    /// Fast writes (a write log on the SSD); 0: writes go straight to the
    /// NAS.
    pub write_log: u64,
}

/// Where nasdisk is installed, and whether this copy of the app is the
/// installed one (Windows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Install {
    /// The folder this copy runs from.
    pub here: String,
    /// Where nasdisk installs itself: `C:\Program Files\nasdisk`.
    pub folder: String,
    /// This copy runs from there.
    pub is_installed: bool,
    /// The version of the nasdisk beside this copy: what Install puts there.
    pub version: Option<String>,
    /// The version of the nasdisk there now, if there is one.
    pub installed_version: Option<String>,
    /// The nasdisk there now is the one beside this copy, byte for byte.
    pub same_nasdisk: bool,
    /// The app there now is this copy, byte for byte.
    pub same_app: bool,
}

/// Where facts come from and changes go.
pub trait Backend: Send + Sync {
    /// The drives installed on this computer.
    fn drives(&self) -> Result<Vec<DriveInfo>, String>;
    /// A drive's status file, read again.
    fn status(&self, path: &str) -> Result<Status, String>;
    /// Where a cache could go.
    fn local_disks(&self) -> Result<Vec<LocalDisk>, String>;
    /// Starts the drive's service: the drive comes back.
    fn mount(&self, d: &DriveInfo) -> Result<String, String>;
    /// Stops the drive's service, refused while a program uses the drive.
    fn unmount(&self, d: &DriveInfo) -> Result<String, String>;
    /// Lets this account mount and unmount the drive without being asked
    /// for administrator permission each time.
    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String>;
    /// The volumes a NAS offers.
    fn find_volumes(&self, nas: &NasAddress) -> Result<Vec<NasVolume>, String>;
    /// Sets up a new drive, telling `progress` each step as it starts.
    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String>;
    /// Takes a drive away: everything is written back first; the volume on
    /// the NAS keeps what it holds.
    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String>;
    /// Gives the drive a new, empty cache: everything is written back
    /// first, and the drive is mounted again if it was.
    fn resize_cache(&self, d: &DriveInfo, change: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String>;
    /// Makes the drive and its file system fill its volume on the NAS, once
    /// the volume is bigger there. What it holds stays.
    fn grow(&self, d: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String>;
    /// Where nasdisk is installed and whether this copy is that one; `None`
    /// where the app does not install itself (the demo; Linux and macOS for
    /// now).
    fn install_state(&self) -> Option<Install> {
        None
    }
    /// Puts nasdisk and the app in Program Files, with an entry in the Start
    /// menu and one under Installed apps.
    fn install(&self, _progress: &dyn Fn(&str)) -> Result<String, String> {
        Err("the app installs itself on Windows only, for now".into())
    }
    /// Takes nasdisk and the app off this computer, once no drives are left.
    fn uninstall(&self, _progress: &dyn Fn(&str)) -> Result<String, String> {
        Err("the app uninstalls itself on Windows only, for now".into())
    }
    /// Opens the installed app.
    fn open_installed(&self) -> Result<(), String> {
        Err("there is no installed app to open".into())
    }
    /// The time, in Unix seconds.
    fn now(&self) -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }
    /// Whether nothing real changes (the demo).
    fn is_demo(&self) -> bool {
        false
    }
    /// Whether drives get letters (Windows) rather than folders.
    fn windows(&self) -> bool {
        cfg!(windows)
    }
}

// ---------------------------------------------------------------- system --

/// The real thing: the `nasdisk` program on this computer.
pub struct System {
    nasdisk: PathBuf,
}

impl System {
    pub fn new() -> System {
        System { nasdisk: find_nasdisk() }
    }

    /// The program the app runs.
    pub fn program(&self) -> &Path {
        &self.nasdisk
    }

    /// Runs nasdisk (without administrator rights) and returns what it
    /// printed.
    fn run(&self, args: &[&str]) -> Result<String, String> {
        self.run_with_input(args, None)
    }

    /// Runs nasdisk with `input` on its standard input.
    fn run_with_input(&self, args: &[&str], input: Option<&str>) -> Result<String, String> {
        let mut cmd = Command::new(&self.nasdisk);
        cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // No console window flashing up behind the app.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| format!("cannot run {}: {e}", self.nasdisk.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Some(text) = input {
                // A program that exits early closes the pipe: its error says why.
                let _ = stdin.write_all(text.as_bytes());
            }
        }
        let out = child.wait_with_output().map_err(|e| format!("cannot run {}: {e}", self.nasdisk.display()))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(err.trim().trim_start_matches("nasdisk: ").to_string())
        }
    }

    fn config(d: &DriveInfo) -> Result<&str, String> {
        d.config.as_deref().ok_or_else(|| format!("the service {} names no configuration file", d.service))
    }

    /// `nasdisk mount` or `unmount` for the drive: as this account where it
    /// needs no administrator rights for them, else through the system's
    /// prompt.
    fn drive_request(&self, command: &str, d: &DriveInfo) -> Result<String, String> {
        let request = format!("name = {}\n", d.name);
        if d.mount_without_admin {
            self.run_request(command, &request)
        } else {
            crate::elevate::run_with_request(&self.nasdisk, command, &request, &|_| {})
        }
    }

    /// Runs `nasdisk COMMAND` as this account with a request on its
    /// standard input, and returns what its `done:` line says, or its
    /// `error:` line as the error.
    fn run_request(&self, command: &str, request: &str) -> Result<String, String> {
        let mut cmd = Command::new(&self.nasdisk);
        cmd.arg(command).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| format!("cannot run {}: {e}", self.nasdisk.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(format!("{request}end\n").as_bytes());
        }
        let out = child.wait_with_output().map_err(|e| format!("cannot run {}: {e}", self.nasdisk.display()))?;
        let mut outcome = crate::elevate::Outcome::default();
        outcome.take(&out.stdout, &|_| {});
        // What it said on its error output, for an error it gave no line for.
        outcome.take(&out.stderr, &|_| {});
        outcome.finish(out.status.code().map_or(1, |c| c as u32), &|_| {})
    }
}

impl Default for System {
    fn default() -> System {
        System::new()
    }
}

/// The nasdisk program: `NASDISK_BIN`, else beside the app, else where
/// nasdisk installs itself, else on the PATH.
pub fn find_nasdisk() -> PathBuf {
    if let Some(p) = std::env::var_os("NASDISK_BIN") {
        return PathBuf::from(p);
    }
    let exe = if cfg!(windows) { "nasdisk.exe" } else { "nasdisk" };
    if let Some(beside) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(exe))) {
        if beside.is_file() {
            return beside;
        }
    }
    let installed = if cfg!(windows) {
        PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into()))
            .join("nasdisk")
            .join(exe)
    } else {
        PathBuf::from("/usr/local/bin/nasdisk")
    };
    if installed.is_file() {
        installed
    } else {
        PathBuf::from(exe)
    }
}

/// Where nasdisk installs itself on Windows.
pub fn install_folder() -> PathBuf {
    PathBuf::from(install_folder_text())
}

/// The same, as Windows writes it (also where the demo runs).
pub fn install_folder_text() -> String {
    match std::env::var("ProgramFiles") {
        Ok(p) if !p.is_empty() => format!(r"{}\nasdisk", p.trim_end_matches('\\')),
        _ => r"C:\Program Files\nasdisk".into(),
    }
}

/// Whether two paths name the same folder.
fn same_folder(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
    }
}

/// Two files hold the same bytes (false when either cannot be read).
fn same_contents(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) if x.len() == y.len() => {
            matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y)
        }
        _ => false,
    }
}

/// A nasdisk program's version, from `nasdisk --version`.
fn version_of(program: &Path) -> Option<String> {
    if !program.is_file() {
        return None;
    }
    let mut cmd = Command::new(program);
    cmd.arg("--version").stdin(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    version_in(&String::from_utf8_lossy(&out.stdout))
}

/// The version in what `nasdisk --version` printed: `nasdisk 0.1.0`.
pub fn version_in(text: &str) -> Option<String> {
    let v = text.trim().strip_prefix("nasdisk ")?.trim();
    (!v.is_empty() && !v.contains(char::is_whitespace)).then(|| v.to_string())
}

/// `host:port`, an IPv6 address in brackets.
fn portal(host: &str, port: u16) -> String {
    let host = host.trim();
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn volume_from(v: FoundVolume) -> NasVolume {
    let contents = match (&v.error, &v.contents) {
        (Some(e), _) => Contents::Unknown(e.clone()),
        (None, Some(c)) if c.kind == "blank" => Contents::Blank,
        (None, Some(c)) if c.kind == "nasdisk" => Contents::Nasdisk(c.label.clone()),
        (None, Some(c)) => Contents::Other(if c.what.is_empty() { "data".into() } else { c.what.clone() }),
        (None, None) => Contents::Unknown("nasdisk said nothing about it".into()),
    };
    NasVolume { target: v.target, size: v.size_bytes, serial: v.serial.unwrap_or_default(), contents, in_use_by: None }
}

impl Backend for System {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        let text = self.run(&["drives", "--json"])?;
        let list: DriveList =
            serde_json::from_str(&text).map_err(|e| format!("cannot read what nasdisk drives printed: {e}"))?;
        Ok(list.drives)
    }

    fn status(&self, path: &str) -> Result<Status, String> {
        std::fs::read_to_string(path).map(|t| Status::parse(&t)).map_err(|e| format!("cannot read {path}: {e}"))
    }

    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        let text = self.run(&["local-disks", "--json"])?;
        let list: LocalDiskList =
            serde_json::from_str(&text).map_err(|e| format!("cannot read what nasdisk local-disks printed: {e}"))?;
        Ok(list.disks)
    }

    fn mount(&self, d: &DriveInfo) -> Result<String, String> {
        if cfg!(windows) {
            return self.drive_request("mount", d);
        }
        let conf = System::config(d)?;
        crate::elevate::run(&self.nasdisk, &["service", "start", "-c", conf])?;
        Ok(format!("{} is mounted", d.name))
    }

    fn unmount(&self, d: &DriveInfo) -> Result<String, String> {
        if cfg!(windows) {
            return self.drive_request("unmount", d);
        }
        let conf = System::config(d)?;
        crate::elevate::run(&self.nasdisk, &["stop", "-c", conf])?;
        Ok(format!("{} is unmounted", d.name))
    }

    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String> {
        let request = format!("name = {}\n", d.name);
        crate::elevate::run_with_request(&self.nasdisk, "allow-mount", &request, &|_| {})
    }

    fn find_volumes(&self, nas: &NasAddress) -> Result<Vec<NasVolume>, String> {
        let portal = portal(&nas.host, nas.port);
        let mut args = vec!["nas-find", "--json", "--portal", portal.as_str()];
        // The secret goes on standard input, never on the command line.
        let secret = if nas.chap_user.is_empty() {
            None
        } else {
            args.extend(["--chap-user", nas.chap_user.as_str()]);
            Some(format!("{}\n", nas.chap_secret))
        };
        let text = self.run_with_input(&args, secret.as_deref())?;
        let found: NasFind =
            serde_json::from_str(&text).map_err(|e| format!("cannot read what nasdisk nas-find printed: {e}"))?;
        Ok(found.volumes.into_iter().map(volume_from).collect())
    }

    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        let request = setup_request(plan)?;
        crate::elevate::run_with_request(&self.nasdisk, "setup", &request, progress)
    }

    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String> {
        let request = format!("name = {}\ndelete_cache = {}\n", d.name, yes(delete_cache));
        crate::elevate::run_with_request(&self.nasdisk, "remove", &request, progress)
    }

    fn resize_cache(&self, d: &DriveInfo, change: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String> {
        let request = resize_request(&d.name, change)?;
        crate::elevate::run_with_request(&self.nasdisk, "resize-cache", &request, progress)
    }

    fn grow(&self, d: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String> {
        crate::elevate::run_with_request(&self.nasdisk, "grow", &format!("name = {}\n", d.name), progress)
    }

    fn install_state(&self) -> Option<Install> {
        if !cfg!(windows) {
            return None;
        }
        let here = std::env::current_exe().ok()?.parent()?.to_path_buf();
        // Install copies this copy and the nasdisk beside it: without one
        // beside it, there is nothing to install.
        if !self.nasdisk.parent().is_some_and(|d| same_folder(d, &here)) {
            return None;
        }
        let folder = install_folder();
        let is_installed = same_folder(&here, &folder);
        let version = version_of(&self.nasdisk);
        let installed_version = if is_installed { version.clone() } else { version_of(&folder.join("nasdisk.exe")) };
        let app = std::env::current_exe().ok()?;
        Some(Install {
            here: here.display().to_string(),
            folder: folder.display().to_string(),
            is_installed,
            version,
            installed_version,
            same_nasdisk: is_installed || same_contents(&self.nasdisk, &folder.join("nasdisk.exe")),
            same_app: is_installed || same_contents(&app, &folder.join("nasdisk-app.exe")),
        })
    }

    fn install(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        crate::elevate::run_with_request(&self.nasdisk, "app-install", "", progress)
    }

    fn uninstall(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        crate::elevate::run_with_request(&self.nasdisk, "app-uninstall", "", progress)
    }

    fn open_installed(&self) -> Result<(), String> {
        let app = install_folder().join("nasdisk-app.exe");
        Command::new(&app).spawn().map(|_| ()).map_err(|e| format!("cannot open {}: {e}", app.display()))
    }
}

/// The request `nasdisk resize-cache` takes: `key = value` lines.
pub fn resize_request(name: &str, change: &CacheChange) -> Result<String, String> {
    let mut text = format!("name = {name}\ncache_size = {}\nlog_size = {}\n", change.cache_size, change.write_log);
    if let Some(root) = &change.cache_root {
        if root.contains(['\n', '\r']) {
            return Err("cache_dir cannot hold a line break".into());
        }
        text += &format!("cache_dir = {root}\n");
    }
    Ok(text)
}

fn yes(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

/// The request `nasdisk setup` takes for a plan: `key = value` lines.
pub fn setup_request(plan: &Plan) -> Result<String, String> {
    let mut pairs = vec![
        ("name", plan.name.clone()),
        ("nas_portal", portal(&plan.nas.host, plan.nas.port)),
        ("nas_target", plan.volume.target.clone()),
        ("nas_serial", plan.volume.serial.clone()),
    ];
    if !plan.nas.chap_user.is_empty() {
        pairs.push(("nas_chap_user", plan.nas.chap_user.clone()));
        pairs.push(("nas_chap_secret", plan.nas.chap_secret.clone()));
    }
    pairs.extend([
        ("cache_dir", plan.cache_root.clone()),
        ("cache_size", plan.cache_size.to_string()),
        ("log_size", plan.write_log.to_string()),
        ("format", yes(plan.format).into()),
        ("erase_other_data", yes(plan.format && matches!(plan.volume.contents, Contents::Other(_))).into()),
        ("mount_at", plan.mount_at.clone()),
        ("at_startup", yes(plan.at_startup).into()),
    ]);
    if !plan.label.is_empty() {
        pairs.push(("label", plan.label.clone()));
    }
    let mut text = String::new();
    for (k, v) in pairs {
        if v.contains(['\n', '\r']) {
            return Err(format!("{k} cannot hold a line break"));
        }
        text += &format!("{k} = {v}\n");
    }
    Ok(text)
}

// ------------------------------------------------------------------ demo --

const GIB: u64 = 1 << 30;
const TIB: u64 = 1 << 40;

/// Made-up drives and disks, for trying the app: nothing on this computer
/// changes. The time can stand still (for tests and screenshots).
pub struct Demo {
    state: Mutex<DemoState>,
    fixed_time: Option<u64>,
    windows: bool,
}

struct DemoState {
    drives: Vec<DriveInfo>,
    /// When the numbers last moved on.
    last: u64,
}

impl Demo {
    /// Demo drives whose numbers move on with the clock, as this system
    /// shows them.
    pub fn new() -> Demo {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        Demo::make(now, None, cfg!(windows))
    }

    /// Demo drives at a time that stands still, as Windows shows them
    /// (`windows`: drive letters) or as Linux does (folders).
    pub fn at(now: u64, windows: bool) -> Demo {
        Demo::make(now, Some(now), windows)
    }

    fn make(now: u64, fixed_time: Option<u64>, windows: bool) -> Demo {
        Demo { state: Mutex::new(DemoState { drives: demo_drives(now, windows), last: now }), fixed_time, windows }
    }

    /// A moment between the steps of a change, unless time stands still.
    fn pause(&self) {
        if self.fixed_time.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DemoState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Moves the numbers on: write-back drains the log, status files are
    /// rewritten.
    fn tick(&self) {
        let now = self.now();
        let mut s = self.lock();
        let dt = now.saturating_sub(s.last);
        s.last = now;
        for d in &mut s.drives {
            let running = d.service_state == "running";
            if let Some(st) = d.status.as_mut() {
                if running {
                    st.updated_unix = Some(now);
                    if let (Some(unsent), Some(rate)) = (st.log_unsent, st.writeback_rate) {
                        let left = unsent.saturating_sub(rate.saturating_mul(dt));
                        st.log_unsent = Some(left);
                        st.log_used = Some(left);
                        if left == 0 {
                            st.writeback_rate = Some(0);
                        }
                    }
                }
            }
        }
    }
}

impl Default for Demo {
    fn default() -> Demo {
        Demo::new()
    }
}

/// The demo's games drive's NAS volume.
const GAMES_SERIAL: &str = "6589cfc000000e7c";

fn demo_drives(now: u64, windows: bool) -> Vec<DriveInfo> {
    use crate::model::Volume;
    let (conf_dir, games_at, games_cache, scratch_cache) = if windows {
        (r"C:\ProgramData\nasdisk\", r"G:\", r"C:\ProgramData\nasdisk\games-cache.bin", r"D:\nasdisk\scratch-cache.bin")
    } else {
        ("/etc/nasdisk/", "/mnt/games", "/var/lib/nasdisk/games-cache.bin", "/srv/fast/scratch-cache.bin")
    };
    let games = DriveInfo {
        name: "games".into(),
        service: "nasdisk-games".into(),
        service_state: "running".into(),
        pid: Some(4242),
        start_at_boot: Some(true),
        config: Some(format!("{conf_dir}games.conf")),
        status_path: Some(format!("{conf_dir}games.status")),
        status: Some(Status {
            state: "serving".into(),
            nas: Some("up".into()),
            drive: Some("logged in, disk 5".into()),
            cache_path: Some(games_cache.into()),
            nas_serial: Some(GAMES_SERIAL.into()),
            cache_size: Some(TIB),
            cache_filled: Some(TIB * 88 / 100),
            log_size: Some(32 * GIB),
            log_used: Some(1_288_490_188),
            log_unsent: Some(1_288_490_188),
            writeback_rate: Some(310 << 20),
            reads: Some(48 * GIB),
            reads_from_ssd: Some(48 * GIB * 96 / 100),
            updated_unix: Some(now),
            ..Status::default()
        }),
        volumes: vec![Volume {
            at: games_at.into(),
            label: Some("Games".into()),
            file_system: Some(if windows { "NTFS" } else { "ext4" }.into()),
            size_bytes: Some(8 * TIB),
            free_bytes: Some(8 * TIB - TIB * 11 / 10),
        }],
        ..DriveInfo::default()
    };
    // Set up from the app: this account mounts it without a prompt. The
    // games drive was set up by hand.
    let scratch = DriveInfo {
        name: "scratch".into(),
        service: "nasdisk-scratch".into(),
        service_state: "stopped".into(),
        start_at_boot: Some(false),
        mount_without_admin: true,
        config: Some(format!("{conf_dir}scratch.conf")),
        status_path: Some(format!("{conf_dir}scratch.status")),
        status: Some(Status {
            state: "stopped".into(),
            cache_path: Some(scratch_cache.into()),
            cache_size: Some(200 * GIB),
            cache_filled: Some(37 * GIB),
            log_size: Some(8 * GIB),
            log_used: Some(0),
            log_unsent: Some(0),
            updated_unix: Some(now.saturating_sub(86_400)),
            ..Status::default()
        }),
        ..DriveInfo::default()
    };
    vec![games, scratch]
}

impl Backend for Demo {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        self.tick();
        Ok(self.lock().drives.clone())
    }

    fn status(&self, path: &str) -> Result<Status, String> {
        self.tick();
        let s = self.lock();
        s.drives
            .iter()
            .find(|d| d.status_path.as_deref() == Some(path))
            .and_then(|d| d.status.clone())
            .ok_or_else(|| format!("no status file at {path}"))
    }

    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        let disk = |root: &str, label: &str, size: u64, free: u64, model: &str, bus: &str, kind: &str| LocalDisk {
            root: root.into(),
            label: label.into(),
            file_system: if self.windows { "NTFS" } else { "ext4" }.into(),
            size_bytes: size,
            free_bytes: free,
            device: String::new(),
            model: model.into(),
            bus: bus.into(),
            kind: kind.into(),
            unsuitable: (kind == "hdd").then(|| "a hard disk: too slow for a cache".to_string()),
        };
        let (c, d, e, system) =
            if self.windows { (r"C:\", r"D:\", r"E:\", "Windows") } else { ("/", "/srv/fast", "/srv/archive", "") };
        Ok(vec![
            disk(c, system, 2 * TIB, 612 * GIB, "Samsung SSD 990 PRO 2TB", "NVMe", "ssd"),
            disk(d, "Fast", TIB, 201 * GIB, "Crucial MX500 1TB", "SATA", "ssd"),
            disk(e, "Archive", 8 * TIB, TIB * 24 / 10, "WDC WD80EFZZ", "SATA", "hdd"),
        ])
    }

    fn mount(&self, d: &DriveInfo) -> Result<String, String> {
        let now = self.now();
        let mut s = self.lock();
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        drive.service_state = "running".into();
        drive.pid = Some(5150);
        if let Some(st) = drive.status.as_mut() {
            st.state = "serving".into();
            st.nas = Some("up".into());
            st.reads = Some(0);
            st.reads_from_ssd = Some(0);
            st.writeback_rate = Some(0);
            st.updated_unix = Some(now);
        }
        if drive.volumes.is_empty() {
            drive.volumes.push(crate::model::Volume {
                at: if self.windows { r"S:\" } else { "/mnt/scratch" }.into(),
                label: Some("Scratch".into()),
                file_system: Some(if self.windows { "NTFS" } else { "ext4" }.into()),
                size_bytes: Some(2 * TIB),
                free_bytes: Some(2 * TIB - 310 * GIB),
            });
        }
        Ok(format!("{} is mounted", d.name))
    }

    fn unmount(&self, d: &DriveInfo) -> Result<String, String> {
        let mut s = self.lock();
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        // As nasdisk does, writes not yet sent stay in the write log and go
        // to the NAS when the drive is mounted again.
        drive.service_state = "stopped".into();
        drive.pid = None;
        drive.volumes.clear();
        if let Some(st) = drive.status.as_mut() {
            st.state = "stopped".into();
            st.nas = None;
            st.writeback_rate = None;
        }
        Ok(format!("{} is unmounted", d.name))
    }

    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String> {
        let mut s = self.lock();
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        drive.mount_without_admin = true;
        Ok(format!("this account can mount and unmount the drive {} without administrator rights", d.name))
    }

    fn find_volumes(&self, nas: &NasAddress) -> Result<Vec<NasVolume>, String> {
        if nas.host.trim().is_empty() {
            return Err("enter the NAS's address".into());
        }
        let iqn = |n: &str| format!("iqn.2005-10.org.freenas.ctl:{n}");
        Ok(vec![
            NasVolume {
                target: iqn("media"),
                size: 4 * TIB,
                serial: "6589cfc000000a1b".into(),
                contents: Contents::Blank,
                in_use_by: None,
            },
            NasVolume {
                target: iqn("games"),
                size: 8 * TIB,
                serial: GAMES_SERIAL.into(),
                contents: Contents::Nasdisk("Games".into()),
                in_use_by: None,
            },
            NasVolume {
                target: iqn("backup"),
                size: 2 * TIB,
                serial: "6589cfc0000003f2".into(),
                contents: Contents::Other("an NTFS file system".into()),
                in_use_by: None,
            },
        ])
    }

    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        if self.lock().drives.iter().any(|d| d.name == plan.name) {
            return Err(format!("there is a drive called {} already", plan.name));
        }
        let mut steps =
            vec!["Checking the request", "Writing the drive's settings", "Logging in to the volume on the NAS"];
        if plan.format {
            steps.push("Erasing the volume and making a new nasdisk volume");
        }
        steps.extend([
            "Creating the cache",
            "Installing and starting the drive's service",
            "Letting this account mount and unmount the drive",
        ]);
        steps.push(if plan.format { "Making a file system on the drive" } else { "Mounting the drive" });
        for step in steps {
            progress(step);
            self.pause();
        }
        let now = self.now();
        let mut s = self.lock();
        let conf_dir = if self.windows { r"C:\ProgramData\nasdisk\" } else { "/etc/nasdisk/" };
        let cache_path = if self.windows {
            format!("{}nasdisk\\{}-cache.bin", plan.cache_root, plan.name)
        } else {
            format!("{}/nasdisk/{}-cache.bin", plan.cache_root.trim_end_matches('/'), plan.name)
        };
        s.drives.push(DriveInfo {
            name: plan.name.clone(),
            service: format!("nasdisk-{}", plan.name),
            service_state: "running".into(),
            pid: Some(6000),
            start_at_boot: Some(plan.at_startup),
            mount_without_admin: true,
            config: Some(format!("{conf_dir}{}.conf", plan.name)),
            status_path: Some(format!("{conf_dir}{}.status", plan.name)),
            status: Some(Status {
                state: "serving".into(),
                nas: Some("up".into()),
                cache_path: Some(cache_path),
                nas_serial: Some(plan.volume.serial.clone()),
                cache_size: Some(plan.cache_size),
                cache_filled: Some(0),
                log_size: Some(plan.write_log),
                log_used: Some(0),
                log_unsent: Some(0),
                writeback_rate: Some(0),
                reads: Some(0),
                reads_from_ssd: Some(0),
                updated_unix: Some(now),
                ..Status::default()
            }),
            volumes: vec![crate::model::Volume {
                at: plan.mount_at.clone(),
                label: Some(plan.label.clone()),
                file_system: Some(if self.windows { "NTFS" } else { "ext4" }.into()),
                size_bytes: Some(plan.volume.size),
                free_bytes: Some(plan.volume.size - plan.volume.size / 100),
            }],
            ..DriveInfo::default()
        });
        Ok(format!("the drive {} is set up and mounted at {}", plan.name, plan.mount_at))
    }

    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String> {
        if !self.lock().drives.iter().any(|x| x.name == d.name) {
            return Err(format!("there is no drive called {}", d.name));
        }
        let mut steps = vec![];
        if d.service_state != "running" {
            steps.push("Starting the drive, to write everything back");
        }
        steps.extend(["Writing everything back to the NAS and releasing the volume", "Removing the drive's service"]);
        steps.push(if delete_cache {
            "Deleting the drive's cache and settings"
        } else {
            "Deleting the drive's settings"
        });
        for step in steps {
            progress(step);
            self.pause();
        }
        self.lock().drives.retain(|x| x.name != d.name);
        Ok(format!("the drive {} is removed; its volume on the NAS keeps everything it holds", d.name))
    }

    fn resize_cache(&self, d: &DriveInfo, change: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String> {
        let (old_path, mounted) = {
            let s = self.lock();
            let x = s.drives.iter().find(|x| x.name == d.name).ok_or(format!("there is no drive called {}", d.name))?;
            (x.status.as_ref().and_then(|st| st.cache_path.clone()).unwrap_or_default(), x.service_state == "running")
        };
        // Where nasdisk puts a cache on another file system: beside the
        // settings on the system drive, else in a folder of its own.
        let (path, root) = match &change.cache_root {
            None => (old_path.clone(), crate::view::cache_place(&old_path)),
            Some(root) => {
                let file = format!("{}-cache.bin", d.name);
                let path = if !self.windows {
                    format!("{}/nasdisk/{file}", root.trim_end_matches('/'))
                } else if root.eq_ignore_ascii_case(r"C:\") {
                    format!(r"C:\ProgramData\nasdisk\{file}")
                } else {
                    format!(r"{root}nasdisk\{file}")
                };
                (path, crate::view::short_place(root))
            }
        };
        let mut steps = vec![];
        if !mounted {
            steps.push("Starting the drive, to write everything back".to_string());
        }
        steps.push("Writing everything back to the NAS and releasing the volume".into());
        steps.push(format!("Making a new {} cache on {root}", crate::view::size(change.cache_size)));
        if mounted {
            steps.push("Mounting the drive again".into());
        }
        for step in &steps {
            progress(step);
            self.pause();
        }
        let mut s = self.lock();
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        if let Some(st) = drive.status.as_mut() {
            st.cache_path = Some(path.clone());
            st.cache_size = Some(change.cache_size);
            st.cache_filled = Some(0);
            st.log_size = Some(change.write_log);
            st.log_used = Some(0);
            st.log_unsent = Some(0);
            st.writeback_rate = mounted.then_some(0);
        }
        if let Some(set) = drive.settings.as_mut() {
            set.cache_path = Some(path);
            set.cache_size_bytes = Some(change.cache_size);
            set.log_size_bytes = Some(change.write_log);
        }
        Ok(format!(
            "the cache of {} is now {} on {root}, empty: it fills again as the drive is used",
            d.name,
            crate::view::size(change.cache_size)
        ))
    }

    fn grow(&self, d: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String> {
        let mounted = {
            let s = self.lock();
            let x = s.drives.iter().find(|x| x.name == d.name).ok_or(format!("there is no drive called {}", d.name))?;
            x.service_state == "running"
        };
        let mut steps = vec![];
        if mounted {
            steps.push("Unmounting the drive");
        }
        steps.extend([
            "Growing the drive to fill its volume on the NAS",
            "Mounting the drive",
            "Growing its file system",
        ]);
        if !mounted {
            steps.push("Unmounting the drive again");
        }
        for step in steps {
            progress(step);
            self.pause();
        }
        // The demo's volumes grew by half on the NAS.
        let mut s = self.lock();
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        let mut size = None;
        for v in &mut drive.volumes {
            if let (Some(total), Some(free)) = (v.size_bytes, v.free_bytes) {
                v.size_bytes = Some(total / 2 * 3);
                v.free_bytes = Some(free + total / 2);
                size = v.size_bytes;
            }
        }
        Ok(match size {
            Some(b) => format!("the drive {} is now {}, and so is its file system", d.name, crate::view::size(b)),
            None => format!("the drive {} and its file system now fill its volume on the NAS", d.name),
        })
    }

    fn install(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        for s in [
            "Checking the files",
            r"Copying nasdisk and the app to C:\Program Files\nasdisk",
            "Adding nasdisk to the Start menu and to Installed apps",
        ] {
            progress(s);
            self.pause();
        }
        Ok(format!(
            r"nasdisk {} is installed in C:\Program Files\nasdisk, with an entry in the Start menu",
            env!("CARGO_PKG_VERSION")
        ))
    }

    fn uninstall(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        progress("Checking that no drives are left");
        self.pause();
        let names: Vec<String> = self.lock().drives.iter().map(|d| d.name.clone()).collect();
        if !names.is_empty() {
            return Err(format!(
                "remove the drives first: {} (in the app: Manage, then Remove); a drive's volume on the NAS keeps \
                 everything it holds",
                names.join(", ")
            ));
        }
        for s in ["Removing nasdisk from the Start menu and from Installed apps", r"Deleting C:\Program Files\nasdisk"]
        {
            progress(s);
            self.pause();
        }
        Ok("nasdisk is uninstalled; Windows deletes its last files when it restarts".into())
    }

    fn now(&self) -> u64 {
        self.fixed_time.unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()))
    }

    fn is_demo(&self) -> bool {
        true
    }

    fn windows(&self) -> bool {
        self.windows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app reads what the real nasdisk prints. CI builds nasdisk and
    /// names it in NASDISK_BIN; without it there is nothing to run.
    #[test]
    fn the_real_nasdisk_answers() {
        if std::env::var_os("NASDISK_BIN").is_none() {
            eprintln!("NASDISK_BIN is not set: no nasdisk to run");
            return;
        }
        let system = System::new();
        // No drives on a test machine, but the list must read.
        system.drives().unwrap();
        let disks = system.local_disks().unwrap();
        assert!(!disks.is_empty(), "no local disk for a cache");
        for d in &disks {
            assert!(!d.root.is_empty() && d.size_bytes > 0, "{d:?}");
        }

        // A NAS: nasdisk's RAM disk target, on a free port.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let listen = format!("127.0.0.1:{port}");
        let mut nas = Command::new(system.program())
            .args(["ram-target", "--listen", &listen, "--size", "64M", "-q"])
            .spawn()
            .unwrap();
        let up = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            std::net::TcpStream::connect(&listen).is_ok()
        });
        let found = system.find_volumes(&NasAddress { host: "127.0.0.1".into(), port, ..NasAddress::default() });
        let _ = nas.kill();
        let _ = nas.wait();
        assert!(up, "the RAM disk target did not start");
        let found = found.unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target, "iqn.2026-12.local.nasdisk:ramdisk");
        assert_eq!(found[0].size, 64 << 20);
        assert_eq!(found[0].serial, "NASDISKRAM0001");
        assert_eq!(found[0].contents, Contents::Blank);
        // Nothing listens there now.
        let e = system.find_volumes(&NasAddress { host: "127.0.0.1".into(), port, ..NasAddress::default() });
        assert!(e.unwrap_err().contains("cannot ask"));
    }

    /// The way in to an elevated nasdisk (the pipe, the request, the steps
    /// and the outcome), where the tests run as an administrator, as on CI:
    /// then Windows asks nothing. nasdisk refuses both requests before it
    /// changes anything.
    #[cfg(windows)]
    #[test]
    fn requests_reach_an_elevated_nasdisk_through_the_pipe() {
        #[link(name = "shell32")]
        extern "system" {
            fn IsUserAnAdmin() -> i32;
        }
        // SAFETY: no arguments.
        let elevated = unsafe { IsUserAnAdmin() } != 0;
        if std::env::var_os("NASDISK_BIN").is_none() || !elevated {
            eprintln!("skipped: needs NASDISK_BIN and administrator rights (elevated: {elevated})");
            return;
        }
        let system = System::new();
        let steps = std::cell::RefCell::new(Vec::new());
        let plan = Plan {
            name: "pipe-test".into(),
            nas: NasAddress { host: "127.0.0.1".into(), port: 3260, ..NasAddress::default() },
            volume: NasVolume {
                target: "iqn.2026-12.test:pipe".into(),
                size: TIB,
                serial: "PIPETEST0001".into(),
                contents: Contents::Blank,
                in_use_by: None,
            },
            cache_root: r"Q:\".into(),
            cache_size: 8 * GIB,
            write_log: GIB,
            mount_at: "P:".into(),
            label: "Pipe test".into(),
            at_startup: false,
            format: true,
        };
        let e = system.set_up(&plan, &|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert!(e.contains(r"Q:\ is not one of this computer's own disks"), "{e}");
        assert_eq!(steps.borrow().as_slice(), ["Checking the request"]);
        eprintln!("setup through the pipe: {e}");

        steps.borrow_mut().clear();
        let d = DriveInfo { name: "no-such-drive".into(), ..DriveInfo::default() };
        let e = system.remove(&d, true, &|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert_eq!(e, "there is no drive called no-such-drive");
        assert_eq!(steps.borrow().as_slice(), ["Finding the drive"]);

        // Mount and unmount: through the pipe for a drive this account
        // needs administrator rights for, else as this account.
        for (without_admin, how) in [(false, "through the pipe"), (true, "as this account")] {
            let d = DriveInfo { mount_without_admin: without_admin, ..d.clone() };
            assert_eq!(system.mount(&d).unwrap_err(), "there is no drive called no-such-drive", "mount {how}");
            assert_eq!(system.unmount(&d).unwrap_err(), "there is no drive called no-such-drive", "unmount {how}");
        }
        assert_eq!(system.allow_mount(&d).unwrap_err(), "there is no drive called no-such-drive");

        steps.borrow_mut().clear();
        let change = CacheChange { cache_root: None, cache_size: 8 * GIB, write_log: GIB };
        let e = system.resize_cache(&d, &change, &|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert_eq!(e, "there is no drive called no-such-drive");
        assert_eq!(steps.borrow().as_slice(), ["Checking the request"]);

        steps.borrow_mut().clear();
        let e = system.grow(&d, &|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert_eq!(e, "there is no drive called no-such-drive");
        assert_eq!(steps.borrow().as_slice(), ["Finding the drive"]);

        // The nasdisk built for the tests has no app beside it: install
        // stops before it changes anything. (Uninstall is not tried: it
        // would take an installed nasdisk away.)
        steps.borrow_mut().clear();
        let e = system.install(&|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert!(e.starts_with("there is no nasdisk-app.exe beside "), "{e}");
        assert_eq!(steps.borrow().as_slice(), ["Checking the files"]);
    }

    #[test]
    fn the_demo_mounts_and_unmounts() {
        let demo = Demo::at(1_000, true);
        let drives = demo.drives().unwrap();
        assert_eq!(drives.len(), 2);
        let scratch = drives.iter().find(|d| d.name == "scratch").unwrap().clone();
        assert_eq!(scratch.service_state, "stopped");
        demo.mount(&scratch).unwrap();
        let st = demo.status(scratch.status_path.as_deref().unwrap()).unwrap();
        assert_eq!(st.state, "serving");
        demo.unmount(&scratch).unwrap();
        assert_eq!(demo.drives().unwrap()[1].service_state, "stopped");
    }

    #[test]
    fn the_demo_sends_writes_back_as_time_passes() {
        let demo = Demo::new();
        {
            let mut s = demo.lock();
            s.last -= 10;
        }
        let games = demo.drives().unwrap().remove(0);
        let st = games.status.unwrap();
        assert!(st.log_unsent.unwrap() < 1_288_490_188, "{st:?}");
    }

    #[test]
    fn a_plan_makes_a_request() {
        let plan = Plan {
            name: "media".into(),
            nas: NasAddress {
                host: "nas.local".into(),
                port: 3260,
                chap_user: "pc".into(),
                chap_secret: "abcdefghijkl".into(),
            },
            volume: NasVolume {
                target: "iqn.2005-10.org.freenas.ctl:media".into(),
                size: 4 * TIB,
                serial: "6589cfc000000a1b".into(),
                contents: Contents::Other("an NTFS file system".into()),
                in_use_by: None,
            },
            cache_root: r"D:\".into(),
            cache_size: 200 * GIB,
            write_log: 12 * GIB,
            mount_at: "M:".into(),
            label: "Media".into(),
            at_startup: true,
            format: true,
        };
        assert_eq!(
            setup_request(&plan).unwrap(),
            "name = media\nnas_portal = nas.local:3260\nnas_target = iqn.2005-10.org.freenas.ctl:media\n\
             nas_serial = 6589cfc000000a1b\nnas_chap_user = pc\nnas_chap_secret = abcdefghijkl\ncache_dir = D:\\\n\
             cache_size = 214748364800\nlog_size = 12884901888\nformat = yes\nerase_other_data = yes\nmount_at = M:\n\
             at_startup = yes\nlabel = Media\n"
        );
        let no_chap = Plan { nas: NasAddress { chap_user: String::new(), ..plan.nas.clone() }, ..plan.clone() };
        assert!(!setup_request(&no_chap).unwrap().contains("chap"));
        let sneaky = Plan { label: "a\nformat = yes".into(), ..plan.clone() };
        assert!(setup_request(&sneaky).unwrap_err().contains("line break"));
    }

    #[test]
    fn the_demo_sets_up_and_removes_with_steps() {
        let demo = Demo::at(1_000, true);
        let steps = std::cell::RefCell::new(Vec::new());
        let plan = Plan {
            name: "media".into(),
            nas: NasAddress::default(),
            volume: NasVolume { size: TIB, serial: "x".into(), contents: Contents::Blank, ..NasVolume::default() },
            cache_root: r"C:\".into(),
            cache_size: 64 * GIB,
            write_log: 4 * GIB,
            mount_at: "M:".into(),
            label: "Media".into(),
            at_startup: true,
            format: true,
        };
        demo.set_up(&plan, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert!(steps.borrow().iter().any(|s| s.contains("Erasing")));
        let media = demo.drives().unwrap().into_iter().find(|d| d.name == "media").unwrap();
        steps.borrow_mut().clear();
        demo.remove(&media, true, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert!(steps.borrow().last().unwrap().contains("cache"));
        assert!(demo.drives().unwrap().iter().all(|d| d.name != "media"));
        assert!(demo.remove(&media, true, &|_| {}).unwrap_err().contains("no drive"));
    }

    #[test]
    fn a_cache_change_makes_a_request() {
        let change = CacheChange { cache_root: None, cache_size: 300 * GIB, write_log: 8 * GIB };
        assert_eq!(
            resize_request("scratch", &change).unwrap(),
            "name = scratch\ncache_size = 322122547200\nlog_size = 8589934592\n"
        );
        let moved = CacheChange { cache_root: Some(r"C:\".into()), write_log: 0, ..change.clone() };
        assert!(resize_request("scratch", &moved).unwrap().ends_with("log_size = 0\ncache_dir = C:\\\n"));
        let sneaky = CacheChange { cache_root: Some("C:\\\nformat = yes".into()), ..change };
        assert!(resize_request("scratch", &sneaky).unwrap_err().contains("line break"));
    }

    #[test]
    fn the_demo_resizes_a_cache_with_steps() {
        let demo = Demo::at(1_000, true);
        let steps = std::cell::RefCell::new(Vec::new());
        let scratch = demo.drives().unwrap().into_iter().find(|d| d.name == "scratch").unwrap();
        let change = CacheChange { cache_root: Some(r"C:\".into()), cache_size: 300 * GIB, write_log: 0 };
        let done = demo.resize_cache(&scratch, &change, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert_eq!(done, "the cache of scratch is now 300 GiB on C:, empty: it fills again as the drive is used");
        // Unmounted: started to write everything back, and left unmounted.
        assert_eq!(steps.borrow()[0], "Starting the drive, to write everything back");
        assert_eq!(steps.borrow().last().unwrap(), "Making a new 300 GiB cache on C:");
        let st = demo.drives().unwrap().into_iter().find(|d| d.name == "scratch").unwrap().status.unwrap();
        assert_eq!(st.cache_path.as_deref(), Some(r"C:\ProgramData\nasdisk\scratch-cache.bin"));
        assert_eq!((st.cache_size, st.cache_filled, st.log_size), (Some(300 * GIB), Some(0), Some(0)));
        // Mounted: mounted again; staying where it is.
        let games = demo.drives().unwrap().into_iter().find(|d| d.name == "games").unwrap();
        steps.borrow_mut().clear();
        let change = CacheChange { cache_root: None, cache_size: 512 * GIB, write_log: 32 * GIB };
        assert!(demo
            .resize_cache(&games, &change, &|s| steps.borrow_mut().push(s.to_string()))
            .unwrap()
            .contains("on C:"));
        assert_eq!(steps.borrow().last().unwrap(), "Mounting the drive again");
    }

    #[test]
    fn the_demo_grows_a_drive_with_steps() {
        let demo = Demo::at(1_000, true);
        let steps = std::cell::RefCell::new(Vec::new());
        let games = demo.drives().unwrap().into_iter().find(|d| d.name == "games").unwrap();
        let done = demo.grow(&games, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert_eq!(done, "the drive games is now 12 TiB, and so is its file system");
        assert_eq!(steps.borrow()[0], "Unmounting the drive");
        assert_eq!(steps.borrow().last().unwrap(), "Growing its file system");
        let games = demo.drives().unwrap().into_iter().find(|d| d.name == "games").unwrap();
        assert_eq!(games.volumes[0].size_bytes, Some(12 * TIB));
    }

    #[test]
    fn the_demo_uninstalls_once_no_drives_are_left() {
        let demo = Demo::at(1_000, true);
        let steps = std::cell::RefCell::new(Vec::new());
        let e = demo.uninstall(&|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert!(e.starts_with("remove the drives first: games, "), "{e}");
        for d in demo.drives().unwrap() {
            demo.remove(&d, true, &|_| {}).unwrap();
        }
        steps.borrow_mut().clear();
        let done = demo.uninstall(&|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert!(done.starts_with("nasdisk is uninstalled"), "{done}");
        assert_eq!(steps.borrow().len(), 3);
    }

    #[test]
    fn versions_are_read_from_what_nasdisk_prints() {
        assert_eq!(version_in("nasdisk 0.1.0\n").as_deref(), Some("0.1.0"));
        assert_eq!(version_in("nasdisk-app 0.1.0"), None);
        assert_eq!(version_in("nasdisk "), None);
        assert_eq!(version_in("nasdisk 0.1.0 extra"), None);
    }

    #[test]
    fn volumes_have_short_names() {
        let v = NasVolume { target: "iqn.2005-10.org.freenas.ctl:games".into(), size: 1, ..NasVolume::default() };
        assert_eq!(v.short_name(), "games");
    }
}
