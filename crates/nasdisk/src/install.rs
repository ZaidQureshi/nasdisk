//! `app-install` and `app-uninstall` (Windows): nasdisk and the app put in
//! Program Files, with a Start menu entry and an entry under Installed apps,
//! and taken away again. The app runs them through User Account Control
//! with `--pipe NAME`, as it runs setup; from a command prompt run as
//! administrator they take no request.
//!
//! A program that runs cannot be overwritten or deleted, but Windows lets
//! it be renamed: an old nasdisk.exe that a drive's service still runs moves
//! aside (`nasdisk.exe.<time>.old`), and Windows deletes it when it
//! restarts. The service keeps running it until then, or until it is
//! unmounted; its next start runs the new one.

use crate::setup::{finish, no_keys, read_request};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The program and the app, as installed.
#[cfg_attr(not(windows), allow(dead_code))]
const PROGRAM: &str = "nasdisk.exe";
#[cfg_attr(not(windows), allow(dead_code))]
const APP: &str = "nasdisk-app.exe";

/// `nasdisk app-install [--pipe NAME]`.
pub fn app_install(args: &[String]) -> Result<(), String> {
    let text = if args.is_empty() { String::new() } else { read_request(args)? };
    finish(no_keys(&text).and_then(|()| imp::install()))
}

/// `nasdisk app-uninstall [--pipe NAME]`.
pub fn app_uninstall(args: &[String]) -> Result<(), String> {
    let text = if args.is_empty() { String::new() } else { read_request(args)? };
    finish(no_keys(&text).and_then(|()| imp::uninstall()))
}

/// Where nasdisk installs itself: `C:\Program Files\nasdisk`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn folder() -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into())).join("nasdisk")
}

/// Whether two paths name the same file.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Whether two files hold the same bytes.
#[cfg_attr(not(windows), allow(dead_code))]
fn same_contents(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) if x.len() == y.len() => {
            matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y)
        }
        _ => false,
    }
}

/// A free name to move `path` aside to: `nasdisk.exe.<unix time>.old`.
#[cfg_attr(not(windows), allow(dead_code))]
fn aside_path(path: &Path) -> PathBuf {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    (0u32..)
        .map(|i| {
            path.with_file_name(if i == 0 { format!("{name}.{secs}.old") } else { format!("{name}.{secs}-{i}.old") })
        })
        .find(|p| !p.exists())
        .expect("a free name")
}

/// An error, with a word on why when it is a lack of rights.
#[cfg_attr(not(windows), allow(dead_code))]
fn denied(what: String, e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        format!("{what}: {e} (this needs administrator rights)")
    } else {
        format!("{what}: {e}")
    }
}

/// Puts the program `src` at `dest`, unless the same file is there already.
/// An old file moves aside first; if a program still runs it, it is
/// deleted when Windows restarts (or `later` says so where that is
/// unknown). Returns whether an old file that was in use moved aside.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn install_program(src: &Path, dest: &Path, later: &dyn Fn(&Path)) -> Result<bool, String> {
    if !dest.exists() {
        std::fs::copy(src, dest)
            .map_err(|e| denied(format!("cannot copy {} to {}", src.display(), dest.display()), e))?;
        return Ok(false);
    }
    if same_file(src, dest) || same_contents(src, dest) {
        return Ok(false);
    }
    let aside = aside_path(dest);
    std::fs::rename(dest, &aside).map_err(|e| denied(format!("cannot move {} aside", dest.display()), e))?;
    if let Err(e) = std::fs::copy(src, dest) {
        let _ = std::fs::remove_file(dest);
        let _ = std::fs::rename(&aside, dest);
        return Err(denied(format!("cannot copy {} to {}", src.display(), dest.display()), e));
    }
    if std::fs::remove_file(&aside).is_ok() {
        return Ok(false);
    }
    later(&aside);
    Ok(true)
}

/// Has Windows delete a file, or an empty folder, when it restarts.
#[cfg(windows)]
pub(crate) fn delete_at_restart(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_DELAY_UNTIL_REBOOT: u32 = 0x4;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: a NUL-terminated path; no new name.
    if unsafe { MoveFileExW(wide.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) } == 0 {
        println!(
            "Cannot have Windows delete {} when it restarts: {}.",
            path.display(),
            std::io::Error::last_os_error()
        );
    } else {
        println!("{} is in use: Windows deletes it when it restarts.", path.display());
    }
}

#[cfg(not(windows))]
mod imp {
    pub(super) fn install() -> Result<String, String> {
        Err("nasdisk app-install is for Windows for now; on Linux and macOS, docs/linux.md and docs/macos.md say \
             where nasdisk goes"
            .into())
    }

    pub(super) fn uninstall() -> Result<String, String> {
        Err("nasdisk app-uninstall is for Windows for now".into())
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::setup::imp::{powershell, program_data};
    use crate::setup::step;

    /// The Start menu entry and the entry under Installed apps (the
    /// Uninstall button there opens the app, which asks to uninstall).
    const ADD_ENTRIES: &str = r#"
$ErrorActionPreference = 'Stop'
$link = Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'nasdisk.lnk'
$s = (New-Object -ComObject WScript.Shell).CreateShortcut($link)
$s.TargetPath = $env:NASDISK_APP
$s.WorkingDirectory = $env:NASDISK_DIR
$s.Description = 'Set up, mount and unmount nasdisk drives'
$s.Save()
$key = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\nasdisk'
New-Item -Path $key -Force | Out-Null
$text = [ordered]@{
    DisplayName = 'nasdisk'
    DisplayVersion = $env:NASDISK_VERSION
    Publisher = 'The nasdisk authors'
    InstallLocation = $env:NASDISK_DIR
    DisplayIcon = "$env:NASDISK_APP,0"
    UninstallString = "`"$env:NASDISK_APP`" --uninstall"
    QuietUninstallString = "`"$env:NASDISK_EXE`" app-uninstall"
    URLInfoAbout = 'https://github.com/ZaidQureshi/nasdisk'
}
foreach ($k in $text.Keys) { New-ItemProperty -Path $key -Name $k -Value $text[$k] -PropertyType String -Force | Out-Null }
foreach ($k in 'NoModify', 'NoRepair') { New-ItemProperty -Path $key -Name $k -Value 1 -PropertyType DWord -Force | Out-Null }
New-ItemProperty -Path $key -Name EstimatedSize -Value ([int]$env:NASDISK_SIZE_KB) -PropertyType DWord -Force | Out-Null
$link
"#;

    const REMOVE_ENTRIES: &str = r#"
$ErrorActionPreference = 'Stop'
$link = Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'nasdisk.lnk'
if (Test-Path -LiteralPath $link) { Remove-Item -LiteralPath $link -Force }
$key = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\nasdisk'
if (Test-Path -LiteralPath $key) { Remove-Item -LiteralPath $key -Recurse -Force }
"#;

    /// Deletes what earlier installs moved aside, where nothing runs it any
    /// more.
    fn clean_aside(dir: &Path) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().ends_with(".old") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    pub(super) fn install() -> Result<String, String> {
        step("Checking the files");
        let exe = std::env::current_exe().map_err(|e| format!("cannot find this program's path: {e}"))?;
        let here = exe.parent().ok_or("this program's path has no folder")?;
        let app = here.join(APP);
        if !app.is_file() {
            return Err(format!(
                "there is no {APP} beside {}: it comes in the same download as nasdisk.exe",
                exe.display()
            ));
        }
        let dir = folder();
        step(&format!("Copying nasdisk and the app to {}", dir.display()));
        std::fs::create_dir_all(&dir).map_err(|e| denied(format!("cannot create {}", dir.display()), e))?;
        clean_aside(&dir);
        let (program, installed_app) = (dir.join(PROGRAM), dir.join(APP));
        let program_in_use = install_program(&exe, &program, &delete_at_restart)?;
        let app_in_use = install_program(&app, &installed_app, &delete_at_restart)?;

        step("Adding nasdisk to the Start menu and to Installed apps");
        let size_kb =
            [&program, &installed_app].iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum::<u64>()
                / 1024;
        let (d, a, p) = (dir.display().to_string(), installed_app.display().to_string(), program.display().to_string());
        let link = powershell(
            ADD_ENTRIES,
            &[
                ("NASDISK_DIR", &d),
                ("NASDISK_APP", &a),
                ("NASDISK_EXE", &p),
                ("NASDISK_VERSION", env!("CARGO_PKG_VERSION")),
                ("NASDISK_SIZE_KB", &size_kb.to_string()),
            ],
        )?;
        println!("Start menu entry: {}", link.trim());

        let mut done =
            format!("nasdisk {} is installed in {d}, with an entry in the Start menu", env!("CARGO_PKG_VERSION"));
        if program_in_use {
            done += "; drives that are mounted keep running the nasdisk they started with until they are unmounted \
                     or Windows restarts";
        }
        if app_in_use {
            done += "; an app window that is open stays the old app until it is opened again";
        }
        Ok(done)
    }

    pub(super) fn uninstall() -> Result<String, String> {
        step("Checking that no drives are left");
        let drives = crate::service::installed()?;
        if !drives.is_empty() {
            let names: Vec<&str> = drives.iter().map(|d| d.name.as_str()).collect();
            return Err(format!(
                "remove the drives first: {} (in the app: Manage, then Remove); a drive's volume on the NAS keeps \
                 everything it holds",
                names.join(", ")
            ));
        }

        step("Removing nasdisk from the Start menu and from Installed apps");
        powershell(REMOVE_ENTRIES, &[])?;

        let dir = folder();
        step(&format!("Deleting {}", dir.display()));
        let mut later = 0;
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if !(name == PROGRAM || name == APP || name.ends_with(".old")) {
                continue;
            }
            let path = e.path();
            if std::fs::remove_file(&path).is_ok() {
                continue;
            }
            // In use: this program, or the app's window. Moved aside first,
            // so that an install before the restart is not deleted then.
            let aside = if name.ends_with(".old") {
                path
            } else {
                let aside = aside_path(&path);
                std::fs::rename(&path, &aside).map_err(|e| denied(format!("cannot delete {}", path.display()), e))?;
                aside
            };
            delete_at_restart(&aside);
            later += 1;
        }
        if std::fs::remove_dir(&dir).is_err() && dir.exists() {
            // Windows removes it when it restarts, if it is empty by then.
            delete_at_restart(&dir);
        }
        // Empty once no drives are left, unless something else is kept there.
        let _ = std::fs::remove_dir(program_data());
        Ok(if later == 0 {
            "nasdisk is uninstalled".into()
        } else {
            "nasdisk is uninstalled; Windows deletes its last files when it restarts".into()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nasdisk-install-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_program_is_copied_replaced_and_left_alone_when_the_same() {
        let d = temp_dir("copy");
        let (src, dest) = (d.join("new.exe"), d.join("installed.exe"));
        let later = RefCell::new(Vec::new());
        let note = |p: &Path| later.borrow_mut().push(p.to_path_buf());

        std::fs::write(&src, b"one").unwrap();
        assert_eq!(install_program(&src, &dest, &note), Ok(false));
        assert_eq!(std::fs::read(&dest).unwrap(), b"one");

        // The same bytes: nothing moves.
        assert_eq!(install_program(&src, &dest, &note), Ok(false));
        assert_eq!(install_program(&dest, &dest, &note), Ok(false));

        // Other bytes: the old file moves aside and, in use by nothing, is
        // deleted at once.
        std::fs::write(&src, b"two, longer").unwrap();
        assert_eq!(install_program(&src, &dest, &note), Ok(false));
        assert_eq!(std::fs::read(&dest).unwrap(), b"two, longer");
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(later.borrow().is_empty());

        // A source that is not there: the installed file stays.
        assert!(install_program(&d.join("missing.exe"), &dest, &note).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"two, longer");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn aside_names_are_free_and_end_in_old() {
        let d = temp_dir("aside");
        let p = d.join("nasdisk.exe");
        let a = aside_path(&p);
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("nasdisk.exe.") && name.ends_with(".old"), "{name}");
        std::fs::write(&a, b"").unwrap();
        let b = aside_path(&p);
        assert_ne!(a, b);
        assert!(b.file_name().unwrap().to_string_lossy().ends_with(".old"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
