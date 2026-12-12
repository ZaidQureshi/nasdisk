//! The NAS volume through nasdisk's own iSCSI initiator (Linux and macOS,
//! which have no initiator nasdisk can use the way it uses Windows'): one
//! session to the NAS target, logged in again when it fails.
//!
//! `serve` logs in with an ISID made from its cache's ID, the same at every
//! login for the life of that cache. A new login then reinstates the old
//! session at the NAS (RFC 7143, 6.3.5): the NAS ends it, and drops any of
//! its writes still queued, before it accepts the new one. So a write the
//! engine gave up on can never reach the volume after a write that came
//! later. Setup commands use a random ISID, so that one run while `serve`
//! runs never ends `serve`'s session.

use crate::admin::fmt_size;
use crate::config::{read_chap_secret, Config, NasLogin};
use iscsi_initiator::{isid_from_seed, random_isid, Disk, DiskInfo, LoginError, LoginOptions, Session};
use iscsi_target::{info, warn};
use nasdisk_engine::{NasDevice, Storage};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};
use std::time::{Duration, Instant};

/// How long a logout at exit may take.
const LOGOUT_WAIT: Duration = Duration::from_secs(2);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The iSCSI name nasdisk logs in to the NAS with when the configuration
/// names none: one per computer, from its host name.
pub(crate) fn default_initiator_name() -> String {
    let host = hostname().unwrap_or_default();
    // The first label of the host name, as an iSCSI name allows it.
    let label: String = host
        .split('.')
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let label = if label.is_empty() { "host".to_string() } else { label };
    format!("iqn.2026-12.local.nasdisk.client:{label}")
}

/// On macOS the local host name (System Settings, Sharing), which stays
/// put: the host name proper can come from the network the Mac is on.
#[cfg(target_os = "macos")]
fn hostname() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil").args(["--get", "LocalHostName"]).output().ok();
    match out.filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()) {
        Some(name) if !name.is_empty() => Some(name),
        _ => unix_hostname(),
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn hostname() -> Option<String> {
    unix_hostname()
}

#[cfg(unix)]
fn unix_hostname() -> Option<String> {
    extern "C" {
        fn gethostname(name: *mut std::ffi::c_char, len: usize) -> i32;
    }
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname writes at
    // most that many bytes.
    if unsafe { gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..end]).into_owned())
}

#[cfg(windows)]
fn hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

/// The login the configuration describes, with `isid`.
pub(crate) fn login_options(cfg: &Config, login: &NasLogin, isid: [u8; 6]) -> Result<LoginOptions, String> {
    let portal = if login.address.contains(':') {
        format!("[{}]:{}", login.address, login.port)
    } else {
        format!("{}:{}", login.address, login.port)
    };
    let initiator = cfg.nas_initiator_name.clone().unwrap_or_else(default_initiator_name);
    let mut o = LoginOptions::new(portal, login.target.clone(), initiator);
    o.isid = isid;
    if let Some((user, file)) = &login.chap {
        o.chap = Some((user.clone(), read_chap_secret(file)?));
    }
    // A login on the LAN takes milliseconds; one that takes seconds will
    // not finish, and the engine tries again a second later.
    o.login_timeout = Duration::from_secs(5);
    Ok(o)
}

/// What to tell the user about a failed login.
fn login_error(o: &LoginOptions, e: LoginError) -> io::Error {
    let hint = match &e {
        LoginError::Refused { class: 2, detail: 1 } => {
            " Check nas_chap_user, and the secret in nas_chap_secret_file, against the NAS target's CHAP settings."
                .to_string()
        }
        LoginError::Refused { class: 2, detail: 2 | 3 } => format!(
            " Check nas_target, and that the NAS target allows the initiator {} (on TrueNAS: the target's \
             initiator group).",
            o.initiator
        ),
        _ => String::new(),
    };
    let kind = match &e {
        // A socket timeout reads as EAGAIN on macOS.
        LoginError::Io(x) if x.kind() == io::ErrorKind::WouldBlock => io::ErrorKind::TimedOut,
        LoginError::Io(x) => x.kind(),
        LoginError::Refused { .. } if e.is_transient() => io::ErrorKind::TimedOut,
        _ => io::ErrorKind::Other,
    };
    let what = match &e {
        LoginError::Io(x) if x.kind() == io::ErrorKind::WouldBlock => {
            format!("no answer within {} s", o.login_timeout.as_secs())
        }
        _ => e.to_string(),
    };
    io::Error::new(kind, format!("cannot log in to {} at {}: {what}.{hint}", o.target, o.portal))
}

/// Logs in and checks that the LUN is the volume the configuration names.
fn login(o: &LoginOptions, serial: &str) -> io::Result<(Arc<Session>, DiskInfo)> {
    let t = Instant::now();
    let s = Arc::new(Session::login(o).map_err(|e| login_error(o, e))?);
    s.logout_on_drop(LOGOUT_WAIT);
    let info = DiskInfo::probe(&s)
        .map_err(|e| io::Error::new(e.kind(), format!("cannot read what LUN {} of {} is: {e}", o.lun, o.target)))?;
    let found = info.serial.as_deref().unwrap_or("");
    if !found.eq_ignore_ascii_case(serial) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "LUN {} of {} has serial number {found:?}, not {serial:?} (nas_serial): refusing to use it",
                o.lun, o.target
            ),
        ));
    }
    if !info.block_size.is_power_of_two() || !(512..=4096).contains(&info.block_size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the NAS volume has {}-byte blocks; nasdisk needs 512 to 4096", info.block_size),
        ));
    }
    let n = s.negotiated();
    info!(
        "logged in to {} at {} as {} (ISID {}, TSIH {:#06x}, {}) in {} ms",
        o.target,
        s.portal(),
        o.initiator,
        hex(&s.isid()),
        n.tsih,
        if n.auth == "CHAP" { "CHAP" } else { "no authentication" },
        t.elapsed().as_millis()
    );
    Ok((s, info))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A description of the volume for the log.
fn describe(o: &LoginOptions, info: &DiskInfo) -> String {
    format!(
        "LUN {} of {} at {} ({} {}, serial {}, {}, {}-byte blocks{})",
        o.lun,
        o.target,
        o.portal,
        info.vendor,
        info.product,
        info.serial.as_deref().unwrap_or("?"),
        fmt_size(info.size()),
        info.block_size,
        if info.unmap { ", thin" } else { "" }
    )
}

/// The NAS volume as a [`Storage`]: one session's LUN.
pub(crate) struct IscsiStorage {
    disk: Disk,
}

impl Storage for IscsiStorage {
    fn size(&self) -> u64 {
        self.disk.info().size()
    }

    fn sector_size(&self) -> u32 {
        self.disk.info().block_size
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        Ok(self.disk.read(off, buf)?)
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        Ok(self.disk.write(off, buf, false)?)
    }

    fn flush(&self) -> io::Result<()> {
        Ok(self.disk.flush()?)
    }

    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        Ok(self.disk.unmap(off, len)?)
    }
}

/// Logs in once, with a random ISID, for a setup command.
pub(crate) fn open_once(cfg: &Config, serial: &str) -> Result<(Arc<dyn Storage>, String), String> {
    let login_cfg = cfg.nas_login.as_ref().ok_or_else(needs_login)?;
    let o = login_options(cfg, login_cfg, random_isid())?;
    let (s, info) = login(&o, serial).map_err(|e| e.to_string())?;
    let desc = describe(&o, &info);
    Ok((Arc::new(IscsiStorage { disk: Disk::with_info(s, info) }), desc))
}

pub(crate) fn needs_login() -> String {
    "nasdisk logs in to the NAS itself here: set nas_target and nas_portal (and nas_chap_user and \
     nas_chap_secret_file if the target uses CHAP) along with nas_serial"
        .into()
}

/// The NAS volume for `serve`: logs in again when the engine opens it again.
pub(crate) struct IscsiNas {
    opts: LoginOptions,
    serial: String,
    /// Held while a login runs: a second open does not wait for it.
    logging_in: Mutex<()>,
    state: Mutex<NasState>,
}

struct NasState {
    /// The session last logged in, and its LUN.
    current: Option<(Arc<Session>, DiskInfo)>,
    /// The storage last handed out on `current`: while someone holds it, a
    /// new open logs in again rather than handing out the same session.
    handed: Weak<IscsiStorage>,
    /// The first login's storage, kept for the engine's first open.
    first: Option<Arc<IscsiStorage>>,
    logins: u64,
}

impl IscsiNas {
    /// `isid_seed`: the cache's ID; `None` gives a random ISID.
    pub(crate) fn new(cfg: &Config, serial: &str, isid_seed: Option<&[u8]>) -> Result<IscsiNas, String> {
        let login_cfg = cfg.nas_login.as_ref().ok_or_else(needs_login)?;
        let isid = isid_seed.map_or_else(random_isid, isid_from_seed);
        Ok(IscsiNas {
            opts: login_options(cfg, login_cfg, isid)?,
            serial: serial.to_string(),
            logging_in: Mutex::new(()),
            state: Mutex::new(NasState { current: None, handed: Weak::new(), first: None, logins: 0 }),
        })
    }

    /// Logs in for the engine's first open, and describes the volume.
    pub(crate) fn open_first(&self) -> Result<String, String> {
        let (s, info) = login(&self.opts, &self.serial).map_err(|e| e.to_string())?;
        let desc = describe(&self.opts, &info);
        let storage = Arc::new(IscsiStorage { disk: Disk::with_info(s.clone(), info.clone()) });
        let mut st = lock(&self.state);
        st.current = Some((s, info));
        st.logins += 1;
        st.first = Some(storage);
        Ok(desc)
    }
}

impl NasDevice for IscsiNas {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        let _g = match self.logging_in.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "a login to the NAS is already under way"))
            }
        };
        {
            let mut st = lock(&self.state);
            if let Some(f) = st.first.take() {
                st.handed = Arc::downgrade(&f);
                return Ok(f);
            }
            // A login whose open was given up on (it took too long) and
            // that nobody uses: hand it out now.
            if let Some((s, info)) = &st.current {
                if s.closed().is_none() && st.handed.strong_count() == 0 {
                    let storage = Arc::new(IscsiStorage { disk: Disk::with_info(s.clone(), info.clone()) });
                    st.handed = Arc::downgrade(&storage);
                    return Ok(storage);
                }
            }
            // The session in use failed: end it here, so that whatever still
            // waits on it fails now (the new login ends it at the NAS).
            if let Some((s, _)) = st.current.take() {
                s.close("the NAS volume is being opened again");
            }
        }
        let (s, info) = login(&self.opts, &self.serial).inspect_err(|e| warn!("{e}"))?;
        let storage = Arc::new(IscsiStorage { disk: Disk::with_info(s.clone(), info.clone()) });
        let mut st = lock(&self.state);
        st.current = Some((s, info));
        st.logins += 1;
        st.handed = Arc::downgrade(&storage);
        Ok(storage)
    }

    fn connection(&self) -> Option<String> {
        let st = lock(&self.state);
        let (s, _) = st.current.as_ref()?;
        Some(format!("{} TSIH {:#06x}, login {}", s.portal(), s.negotiated().tsih, st.logins))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ramdisk::RamDisk;
    use iscsi_target::chap::ChapCredentials;
    use iscsi_target::{Target, TargetConfig};
    use std::net::TcpListener;
    use std::path::Path;

    const SERIAL: &str = "NASDISKTEST0001";

    /// A RAM disk target with CHAP; returns its port and the target.
    fn nas(block: u32) -> (u16, Arc<Target>) {
        iscsi_target::logging::set_level(iscsi_target::logging::ERROR);
        let mut tc = TargetConfig::new("iqn.2026-12.local.nasdisk:nas-test", SERIAL);
        tc.chap = Some(ChapCredentials { user: "client".into(), secret: b"nas-secret-0001".to_vec() });
        let target = Target::new(tc, Arc::new(RamDisk::new(256 << 20, block, 0)));
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let t = target.clone();
        std::thread::spawn(move || iscsi_target::serve(l, t));
        (port, target)
    }

    fn config(port: u16, serial: &str, secret_file: &Path) -> Config {
        let text = format!(
            "nas_serial = {serial}\nnas_target = iqn.2026-12.local.nasdisk:nas-test\nnas_portal = 127.0.0.1:{port}\n\
             nas_chap_user = client\nnas_chap_secret_file = {}\ncache_path = /nonexistent/cache.bin\n\
             nas_initiator_name = iqn.2026-12.local.nasdisk.client:test\n",
            secret_file.display()
        );
        Config::parse(&text, Path::new("/etc/nasdisk/test.conf")).unwrap()
    }

    fn secret_file(name: &str, secret: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("nasdisk-{name}-{}.txt", std::process::id()));
        std::fs::write(&p, secret).unwrap();
        p
    }

    #[test]
    fn default_names_are_iscsi_names() {
        let n = default_initiator_name();
        assert!(n.starts_with("iqn.2026-12.local.nasdisk.client:"), "{n}");
        let label = n.rsplit(':').next().unwrap();
        assert!(!label.is_empty() && label.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
    }

    #[test]
    fn opens_reopens_and_checks_the_serial() {
        let (port, target) = nas(4096);
        let secret = secret_file("chap-ok", "nas-secret-0001\n");
        let cfg = config(port, &SERIAL.to_ascii_lowercase(), &secret);
        let nas = IscsiNas::new(&cfg, &SERIAL.to_ascii_lowercase(), Some(&[1, 2, 3, 4, 5, 6])).unwrap();
        assert_eq!(nas.opts.isid, [0x80, 1, 2, 3, 4, 5]);
        let desc = nas.open_first().unwrap();
        assert!(desc.contains(SERIAL) && desc.contains("4096-byte blocks") && desc.contains("thin"), "{desc}");
        let first_conn = nas.connection().unwrap();
        assert!(first_conn.ends_with("login 1"), "{first_conn}");

        let a = nas.open().unwrap();
        assert_eq!((a.size(), a.sector_size()), (256 << 20, 4096));
        let data = vec![0x5au8; 64 << 10];
        a.write_at(1 << 20, &data).unwrap();
        a.flush().unwrap();
        let mut back = vec![0u8; data.len()];
        a.read_at(1 << 20, &mut back).unwrap();
        assert!(back == data);
        a.trim(1 << 20, 64 << 10).unwrap();

        // The session fails: waiting requests fail, and the next open logs
        // in again.
        target.disconnect_all();
        let t = Instant::now();
        let e = loop {
            match a.read_at(0, &mut back[..4096]) {
                Err(e) => break e,
                Ok(()) if t.elapsed() < Duration::from_secs(2) => std::thread::sleep(Duration::from_millis(10)),
                Ok(()) => panic!("reads still work on a dropped session"),
            }
        };
        assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
        let b = nas.open().unwrap();
        b.read_at(1 << 20, &mut back).unwrap();
        assert!(back.iter().all(|&x| x == 0), "the trimmed range reads as zeros");
        let second_conn = nas.connection().unwrap();
        assert!(second_conn.ends_with("login 2") && second_conn != first_conn, "{second_conn}");

        // While `b` is held, an open logs in again; once nobody holds the
        // storage of a live session, an open hands it out with no login.
        let c = nas.open().unwrap();
        assert!(nas.connection().unwrap().ends_with("login 3"));
        assert!(b.read_at(0, &mut back[..4096]).is_err(), "the replaced session is closed");
        drop(c);
        let d = nas.open().unwrap();
        assert!(nas.connection().unwrap().ends_with("login 3"));
        d.read_at(0, &mut back[..4096]).unwrap();

        // Another LUN serial is refused.
        let other = IscsiNas::new(&cfg, "SOMETHINGELSE", None).unwrap();
        let e = other.open_first().unwrap_err();
        assert!(e.contains("serial number") && e.contains("SOMETHINGELSE"), "{e}");
        let _ = std::fs::remove_file(secret);
    }

    #[test]
    fn a_wrong_secret_says_what_to_check() {
        let (port, _target) = nas(512);
        let secret = secret_file("chap-bad", "not-the-secret1");
        let cfg = config(port, SERIAL, &secret);
        let e = open_once(&cfg, SERIAL).err().unwrap();
        assert!(e.contains("authentication failure") && e.contains("nas_chap_user"), "{e}");
        let _ = std::fs::remove_file(secret);
    }

    #[test]
    fn setup_logins_use_their_own_isid() {
        let (port, target) = nas(512);
        let secret = secret_file("chap-once", "nas-secret-0001");
        let cfg = config(port, SERIAL, &secret);
        let (s, desc) = open_once(&cfg, SERIAL).unwrap();
        assert!(desc.contains("512-byte blocks"), "{desc}");
        assert_eq!(target.connections(), 1);
        drop(s);
        // Dropping the last handle logs out.
        let t = Instant::now();
        while target.connections() > 0 && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(target.connections(), 0);
        let _ = std::fs::remove_file(secret);
    }
}
