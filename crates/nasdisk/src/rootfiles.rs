//! Files the Linux and macOS services run from: written only by root, in
//! places only root can change, since the service runs as root and does
//! what they say.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

pub(crate) fn must_be_root() -> Result<(), String> {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: no arguments, no failure.
    if unsafe { geteuid() } != 0 {
        return Err("the service is managed as root (sudo)".into());
    }
    Ok(())
}

/// Refuses a file that someone other than root could change, or whose
/// folder someone other than root could change: the service runs as root
/// and does what the file says.
pub(crate) fn check_root_only(p: &Path, what: &str) -> Result<(), String> {
    let mut at = Some(p);
    while let Some(x) = at {
        let m = fs::metadata(x).map_err(|e| format!("{}: {e}", x.display()))?;
        // The sticky /tmp-like folders let others add files, not replace
        // ours, but nothing of the service belongs there.
        if m.uid() != 0 || m.permissions().mode() & 0o022 != 0 {
            return Err(format!(
                "{what} {} can be changed by someone other than root ({} is owned by uid {} with mode {:o}); the \
                 service runs as root, so keep it where only root can write",
                p.display(),
                x.display(),
                m.uid(),
                m.permissions().mode() & 0o7777
            ));
        }
        at = x.parent();
    }
    Ok(())
}

/// Writes `text` to `path` (mode `mode`) through a temporary file, so that
/// a reader never sees half of it and a running program is never changed.
pub(crate) fn write_atomic(path: &Path, text: &[u8], mode: u32) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| format!("{} has no folder", path.display()))?;
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let tmp = dir.join(format!(".{}.new", path.file_name().unwrap_or_default().to_string_lossy()));
    let r = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(text)?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if let Err(e) = r {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {e}", path.display()));
    }
    Ok(())
}

/// Copies this program to `bin` (a new file, so that a running service
/// keeps the program it started with); false if `bin` is this program.
pub(crate) fn install_program(bin: &Path) -> Result<bool, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program's path: {e}"))?;
    if fs::canonicalize(&exe).ok() == fs::canonicalize(bin).ok() {
        return Ok(false);
    }
    let data = fs::read(&exe).map_err(|e| format!("cannot read {}: {e}", exe.display()))?;
    write_atomic(bin, &data, 0o755)?;
    println!("Copied the program to {}.", bin.display());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_only_paths() {
        // The root folder is root's; a fresh temporary folder is not.
        assert!(check_root_only(Path::new("/"), "x").is_ok());
        let dir = std::env::temp_dir().join(format!("nasdisk-rootfiles-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        let e = check_root_only(&dir, "the configuration").unwrap_err();
        assert!(e.contains("can be changed by someone other than root"), "{e}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn writes_whole_files() {
        let dir = std::env::temp_dir().join(format!("nasdisk-rootfiles-w-{}", std::process::id()));
        let p = dir.join("sub").join("f.txt");
        write_atomic(&p, b"one", 0o640).unwrap();
        write_atomic(&p, b"two", 0o640).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
