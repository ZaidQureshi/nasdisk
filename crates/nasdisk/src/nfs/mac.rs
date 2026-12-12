//! The macOS side of the NFS frontend.
//!
//! serve starts the NFS server on /private/var/run/nasdisk/NAME.sock, mounts
//! its export with Apple's mount_nfs at /private/var/run/nasdisk/NAME
//! (hidden from Finder; the folder is root's alone), and attaches the one
//! file there, `disk.img`, as a raw disk image: macOS makes /dev/diskN and
//! mounts its volumes under /Volumes, as for any disk.
//!
//! When serve ends without taking the drive away (a crash, or a restart in
//! place), the mount and the attached image stay, and the client waits:
//! the next serve listens on the same socket, finds both, and serves them
//! again. A stop or detach ejects the disk first, which macOS refuses while
//! a program has a file open on it (diskutil names the program). At a
//! shutdown everything on the disk is synced, then unmounted and ejected
//! whatever holds it. An eject in Finder ends serve: the drive is gone, as
//! after a stop.

use super::iokit;
use super::parse::{busy_reason, disk_id, disk_of_image};
use super::plist;
use super::server::{Identity, Server, EXPORT, FILE_NAME};
use crate::config::Config;
use iscsi_target::{debug, info, warn, TargetStats};
use nasdisk_engine::Engine;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CString};
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Where the sockets and the hidden mounts are (/var/run is a link to it).
const RUN_DIR: &str = "/private/var/run/nasdisk";

/// The NFS mount: hard (a missing server is waited for, never an error),
/// local locks (the disk image driver locks the file; there is no lock
/// manager), hidden, "try later" answers never make the server look dead,
/// 1 MiB reads and 128 KiB writes.
///
/// The writes are smaller because Apple's NFS client builds each write in
/// the kernel's 16 KB network buffers and keeps up to 128 writes in flight.
/// The 16 KB buffers are a third of a pool sized by memory (96 MB with
/// 4 to 8 GB, 128 MB up to 16 GB): 128 writes of 1 MiB can take them all,
/// and a write that finds none waits until the kernel's 15-second zone
/// trim hands back freed ones. Writes of 128 KiB keep at most 16 MiB in
/// flight. Reads come back over the Unix socket in 4 KB buffers instead.
const MOUNT_OPTIONS: &str = "vers=3,hard,locallocks,nobrowse,mutejukebox,rsize=1048576,wsize=131072";

/// How long the commands of a normal attach, stop or detach may take.
const COMMAND_WAIT: Duration = Duration::from_secs(60);

/// At a shutdown launchd waits 60 s at most, for everything: syncing gets
/// this long, and each command after it a short while.
const SHUTDOWN_SYNC_WAIT: Duration = Duration::from_secs(25);
const SHUTDOWN_COMMAND_WAIT: Duration = Duration::from_secs(8);

/// How often the disk is checked for, and its mounts looked up.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// The served disk as an attached disk image.
pub(crate) struct Nfs {
    sock: PathBuf,
    mnt: PathBuf,
    /// The whole disk, /dev/diskN.
    disk: String,
    server: Option<Server>,
    /// The disk was ejected and the export unmounted: nothing is served.
    released: bool,
    watch: Arc<Watch>,
    watcher: Option<JoinHandle<()>>,
}

/// What the watching thread finds out.
struct Watch {
    disk: String,
    stop: AtomicBool,
    /// The disk and where its volumes are mounted, for the status file.
    describe: Mutex<String>,
    /// Why the disk is gone, once it is (ejected without serve).
    gone: Mutex<Option<String>>,
}

impl Nfs {
    /// Serves the engine's disk over NFS and attaches it as a disk image,
    /// or takes back the mount and the image an earlier serve of this disk
    /// left.
    pub(crate) fn attach(engine: Arc<Engine>, cfg: &Config) -> Result<Nfs, String> {
        // SAFETY: no arguments.
        if unsafe { geteuid() } != 0 {
            return Err("frontend nfs needs root, to mount and attach the drive: run serve with sudo".into());
        }
        if cfg.name.starts_with('.') {
            return Err(format!("name {:?} cannot start with a dot", cfg.name));
        }
        let dir = Path::new(RUN_DIR);
        private_dir(dir)?;
        let sock = dir.join(format!("{}.sock", cfg.name));
        let mnt = dir.join(&cfg.name);
        let image = mnt.join(FILE_NAME);
        let size = engine.virtual_size();
        let header = engine.image();
        let id = Identity::new(&header.image_uuid.0, &header.cache_uuid.0, &boot_id());

        // Serving starts first: a mount left by an earlier serve is waiting
        // for an answer, and everything below goes through the server.
        let mut server =
            Server::start(engine, id, cfg.workers).map_err(|e| format!("cannot start the NFS threads: {e}"))?;
        let listening = remove_stale_socket(&sock)
            .and_then(|()| UnixListener::bind(&sock).map_err(|e| format!("cannot listen on {}: {e}", sock.display())))
            .and_then(|l| {
                fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))
                    .map_err(|e| format!("cannot make {} root's alone: {e}", sock.display()))?;
                server.listen(l, sock.clone()).map_err(|e| format!("cannot start the NFS listener: {e}"))
            });
        if let Err(e) = listening {
            server.stop();
            return Err(e);
        }
        let attached = (|| -> Result<(String, bool), String> {
            private_dir(&mnt)?;
            let spec = mount_spec(&sock);
            match mount_at(&mnt) {
                Some(m) if m.fs_type == "nfs" && m.from == spec => {
                    info!("took back the NFS mount at {}, which an earlier serve left", mnt.display())
                }
                Some(m) => {
                    return Err(format!(
                        "{} is in the way at {} ({}); unmount it first",
                        m.from,
                        mnt.display(),
                        m.fs_type
                    ))
                }
                None => {
                    let opts = format!("proto=ticotsord,port={0},mountport={0},{MOUNT_OPTIONS}", sock.display());
                    let mnt_s = mnt.to_string_lossy();
                    let out = run("/sbin/mount_nfs", &["-o", &opts, &spec, &mnt_s], COMMAND_WAIT)?;
                    if !out.ok {
                        return Err(format!("mount_nfs failed: {}", out.text));
                    }
                    debug!("mounted {spec} at {}", mnt.display());
                }
            }
            let len = fs::metadata(&image).map_err(|e| format!("cannot see {}: {e}", image.display()))?.len();
            if len != size {
                return Err(format!(
                    "{} has {len} bytes, not the {size} of this volume: a mount of another volume is in the way; \
                     unmount it (umount -f {}) first",
                    image.display(),
                    mnt.display()
                ));
            }
            if let Some(disk) = attached_disk(&image) {
                info!("took back {disk}, which an earlier serve left attached");
                return Ok((disk, true));
            }
            let img = image.to_string_lossy();
            let out = run("/usr/sbin/diskutil", &["image", "attach", "--noMount", &img], COMMAND_WAIT)?;
            let disk = out.text.split_whitespace().find(|w| w.starts_with("/dev/disk")).map(str::to_string);
            match disk {
                Some(d) if out.ok => Ok((d, false)),
                _ => Err(format!("cannot attach {}: {}", image.display(), out.text)),
            }
        })();
        let (disk, took_back) = match attached {
            Ok(a) => a,
            Err(e) => {
                // An NFS mount of ours with nothing attached is of no use.
                if attached_disk(&image).is_none() && mount_at(&mnt).is_some_and(|m| m.from == mount_spec(&sock)) {
                    let _ = unmount(&mnt, false);
                }
                server.stop();
                let _ = fs::remove_file(&sock);
                return Err(e);
            }
        };
        if !took_back {
            match run("/usr/sbin/diskutil", &["mountDisk", &disk], COMMAND_WAIT) {
                Ok(out) if out.ok => info!("{}", out.text.trim()),
                Ok(out) => info!(
                    "{disk} has no volume to mount yet ({}); to make one: diskutil eraseDisk APFS {} GPT {disk}",
                    out.text.trim(),
                    cfg.name
                ),
                Err(e) => warn!("{e}"),
            }
        }
        let watch = Arc::new(Watch {
            disk: disk.clone(),
            stop: AtomicBool::new(false),
            describe: Mutex::new(disk.clone()),
            gone: Mutex::new(None),
        });
        watch.refresh();
        let watcher = {
            let w = watch.clone();
            thread::Builder::new()
                .name("nfs-watch".into())
                .spawn(move || w.run())
                .map_err(|e| format!("cannot start the disk watcher: {e}"))?
        };
        Ok(Nfs { sock, mnt, disk, server: Some(server), released: false, watch, watcher: Some(watcher) })
    }

    /// /dev/diskN.
    pub(crate) fn device(&self) -> &str {
        &self.disk
    }

    pub(crate) fn stats(&self) -> TargetStats {
        self.server.as_ref().map(Server::stats).unwrap_or_default()
    }

    /// Why the disk is gone when serve did not eject it.
    pub(crate) fn lost(&self) -> Option<String> {
        if self.released {
            return None;
        }
        lock(&self.watch.gone).clone()
    }

    /// The disk and where its volumes are mounted, for the status file.
    pub(crate) fn describe(&self) -> String {
        if self.released {
            return format!("{} ejected", self.disk);
        }
        lock(&self.watch.describe).clone()
    }

    /// Ejects the disk and unmounts the export, refused (saying what holds
    /// it) while a program has a file open on it. Afterwards nothing more
    /// comes from macOS.
    pub(crate) fn release(&mut self) -> Result<(), String> {
        if self.released {
            return Ok(());
        }
        if !self.disk_gone() {
            let out = run("/usr/sbin/diskutil", &["unmountDisk", &self.disk], COMMAND_WAIT)?;
            if !out.ok {
                // A volume that did unmount comes back, so the refusal
                // changes nothing.
                let _ = run("/usr/sbin/diskutil", &["mountDisk", &self.disk], COMMAND_WAIT);
                return Err(busy_reason(&self.disk, &out.text));
            }
            let out = run("/usr/sbin/diskutil", &["eject", &self.disk], COMMAND_WAIT)?;
            if !out.ok && !self.disk_gone() {
                return Err(format!("cannot eject {}: {}", self.disk, out.text.trim()));
            }
        }
        self.unmount_export(false)?;
        self.finish("ejected");
        info!("ejected {}", self.disk);
        Ok(())
    }

    /// The system is shutting down (launchd allows 60 s): every volume on
    /// the disk writes what it holds, through this serve into the cache,
    /// then the disk is unmounted and ejected whatever holds it. Writes that
    /// come later fail; nothing acknowledged is lost.
    pub(crate) fn shutdown(&mut self) {
        if self.released {
            return;
        }
        let volumes = self.mounted_volumes();
        if volumes.is_empty() {
            debug!("nothing of {} is mounted", self.disk);
        } else {
            warn!("{} is still mounted at {}; syncing, then ejecting it anyway", self.disk, volumes.join(", "));
            let t = Instant::now();
            for v in &volumes {
                let left = SHUTDOWN_SYNC_WAIT.saturating_sub(t.elapsed());
                match sync_volume(v, left) {
                    Ok(()) => info!("synced {v}"),
                    Err(e) => warn!("{e}"),
                }
            }
        }
        if !self.disk_gone() {
            let w = SHUTDOWN_COMMAND_WAIT;
            let unmounted = run("/usr/sbin/diskutil", &["unmountDisk", &self.disk], w).is_ok_and(|o| o.ok)
                || run("/usr/sbin/diskutil", &["unmountDisk", "force", &self.disk], w).is_ok_and(|o| o.ok);
            if !unmounted {
                for v in self.mounted_volumes() {
                    if let Err(e) = unmount(Path::new(&v), true) {
                        warn!("cannot unmount {v}: {e}");
                    }
                }
            }
            let ejected = run("/usr/sbin/diskutil", &["eject", &self.disk], w).is_ok_and(|o| o.ok)
                || run("/usr/bin/hdiutil", &["detach", "-force", &self.disk], w).is_ok_and(|o| o.ok)
                || self.disk_gone();
            if !ejected {
                warn!("cannot eject {}; macOS takes it down as it shuts down", self.disk);
            }
        }
        if let Err(e) = self.unmount_export(true) {
            warn!("{e}");
        }
        self.finish("the system is shutting down");
        info!("ejected {}", self.disk);
    }

    /// Stops serving. A disk that was not ejected stays attached, with its
    /// reads and writes waiting for the next serve to take it back; one that
    /// was ejected elsewhere takes its export with it.
    pub(crate) fn stop(mut self) -> TargetStats {
        let stats = self.stats();
        if !self.released {
            if self.disk_gone() {
                if let Err(e) = self.unmount_export(true) {
                    warn!("{e}");
                }
                self.finish("the disk was ejected");
                return stats;
            }
            warn!("{} stays attached without a server: what reads and writes it waits for the next serve", self.disk);
        }
        self.stop_watcher();
        if let Some(s) = self.server.take() {
            log_counts(&s);
            s.stop();
        }
        stats
    }

    fn disk_gone(&self) -> bool {
        !Path::new(&self.disk).exists()
    }

    fn mounted_volumes(&self) -> Vec<String> {
        volumes_on(&self.disk, &mounts(), &mut HashMap::new())
    }

    /// Unmounts the NFS export (forcing it with `force` when it is busy).
    fn unmount_export(&self, force: bool) -> Result<(), String> {
        if mount_at(&self.mnt).is_none() {
            return Ok(());
        }
        // The disk image driver lets go of the file just after the eject.
        let t = Instant::now();
        loop {
            match unmount(&self.mnt, false) {
                Ok(()) => return Ok(()),
                Err(e) if e.raw_os_error() == Some(16) && t.elapsed() < Duration::from_secs(5) => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(e) if force => {
                    return unmount(&self.mnt, true)
                        .map_err(|f| format!("cannot unmount {} ({e}), not even by force: {f}", self.mnt.display()))
                }
                Err(e) => return Err(format!("cannot unmount {}: {e}", self.mnt.display())),
            }
        }
    }

    /// Ends serving for good: the watcher, the server and its socket.
    fn finish(&mut self, why: &str) {
        self.released = true;
        self.stop_watcher();
        if let Some(s) = self.server.take() {
            log_counts(&s);
            debug!("stopping the NFS server: {why}");
            s.stop();
        }
        let _ = fs::remove_file(&self.sock);
    }

    fn stop_watcher(&mut self) {
        self.watch.stop.store(true, Relaxed);
        if let Some(t) = self.watcher.take() {
            let _ = t.join();
        }
    }
}

fn log_counts(s: &Server) {
    debug!("NFS connections made: {}", s.connections());
    let (errors, retries) = s.errors_and_retries();
    if errors + retries > 0 {
        info!("NFS requests that failed: {errors}; answered \"try later\" while the NAS was away: {retries}");
    }
}

impl Watch {
    fn run(&self) {
        let mut seen = Vec::new();
        let mut known = HashMap::new();
        while !self.stop.load(Relaxed) {
            thread::sleep(WATCH_INTERVAL);
            if self.stop.load(Relaxed) {
                return;
            }
            if !Path::new(&self.disk).exists() {
                let mut g = lock(&self.gone);
                if g.is_none() {
                    *g = Some(format!("{} was ejected (in Finder, or with diskutil)", self.disk));
                }
                *lock(&self.describe) = format!("{} ejected", self.disk);
                continue;
            }
            // Disk names are used again once their disk is gone, which the
            // mounts show: the registry's answers hold until they change.
            let all = mounts();
            let now = disk_mounts(&all);
            if now != seen {
                known.clear();
                seen = now;
            }
            self.describe_mounts(&all, &mut known);
        }
    }

    /// Looks up where the drive's volumes are mounted.
    fn refresh(&self) {
        self.describe_mounts(&mounts(), &mut HashMap::new());
    }

    fn describe_mounts(&self, all: &[Mount], known: &mut HashMap<String, bool>) {
        let mounted = volumes_on(&self.disk, all, known);
        *lock(&self.describe) = if mounted.is_empty() {
            format!("{} (not mounted)", self.disk)
        } else {
            format!("{} mounted at {}", self.disk, mounted.join(", "))
        };
    }
}

/// Where the volumes on `disk` (/dev/diskN) are mounted: its own slices and
/// the volumes of APFS containers on it, as the I/O Registry links them.
/// `known` keeps the registry's answers; a disk not in the registry (yet)
/// is asked about again next time.
fn volumes_on(disk: &str, all: &[Mount], known: &mut HashMap<String, bool>) -> Vec<String> {
    let whole = disk_id(disk);
    let mut out = Vec::new();
    for m in all {
        let Some(bsd) = m.from.strip_prefix("/dev/") else { continue };
        let on = match known.get(bsd) {
            Some(&on) => on,
            None => match iokit::on_disk(bsd, whole) {
                Some(on) => *known.entry(bsd.to_string()).or_insert(on),
                None => false,
            },
        };
        if on {
            out.push(m.on.clone());
        }
    }
    out
}

/// The disks mounted anywhere: when they change, disks came or went.
fn disk_mounts(all: &[Mount]) -> Vec<String> {
    all.iter().filter(|m| m.from.starts_with("/dev/disk")).map(|m| m.from.clone()).collect()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The whole disk that `image` is attached as, from `hdiutil info`.
fn attached_disk(image: &Path) -> Option<String> {
    let out = run("/usr/bin/hdiutil", &["info", "-plist"], COMMAND_WAIT).ok()?;
    let v = plist::parse(&out.text)?;
    let want = [image.to_path_buf(), fs::canonicalize(image).unwrap_or_else(|_| image.to_path_buf())];
    disk_of_image(&v, &want)
}

/// "</path/to/sock>:/nasdisk", the NFS mount's source.
fn mount_spec(sock: &Path) -> String {
    format!("<{}>:{EXPORT}", sock.display())
}

fn private_dir(p: &Path) -> Result<(), String> {
    match fs::create_dir(p) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("cannot make {}: {e}", p.display())),
    }
    let meta = fs::symlink_metadata(p).map_err(|e| format!("cannot see {}: {e}", p.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a folder", p.display()));
    }
    // A mount point shows the mounted file system's mode: leave that alone.
    if mount_at(p).is_none() {
        fs::set_permissions(p, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot make {} root's alone: {e}", p.display()))?;
    }
    Ok(())
}

fn remove_stale_socket(sock: &Path) -> Result<(), String> {
    match fs::symlink_metadata(sock) {
        Ok(m) if m.file_type().is_socket() => {
            fs::remove_file(sock).map_err(|e| format!("cannot remove the old {}: {e}", sock.display()))
        }
        Ok(_) => Err(format!("{} is in the way (not a socket)", sock.display())),
        Err(_) => Ok(()),
    }
}

/// Identifies the running boot: a serve started again in the same boot
/// keeps the NFS write verifier.
fn boot_id() -> Vec<u8> {
    let mut tv = [0u8; 16];
    let mut len = tv.len();
    let name = CString::new("kern.boottime").unwrap();
    // SAFETY: a buffer of `len` bytes, no new value.
    let r = unsafe { sysctlbyname(name.as_ptr(), tv.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    if r == 0 {
        tv[..len.min(16)].to_vec()
    } else {
        // Unknown: a new verifier for every start, which is always safe.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        now.as_nanos().to_be_bytes().to_vec()
    }
}

// ----- commands -----------------------------------------------------------

#[derive(Debug)]
struct Output {
    ok: bool,
    /// stdout, then stderr.
    text: String,
}

/// Runs a command, killing it after `wait`.
fn run(prog: &str, args: &[&str], wait: Duration) -> Result<Output, String> {
    let shown = || format!("{prog} {}", args.join(" "));
    debug!("running {}", shown());
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {prog}: {e}"))?;
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let readers = (
        thread::spawn(move || {
            let mut s = String::new();
            let _ = out.read_to_string(&mut s);
            s
        }),
        thread::spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            s
        }),
    );
    let t = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if t.elapsed() >= wait => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} did not finish within {} s", shown(), wait.as_secs()));
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("{}: {e}", shown())),
        }
    };
    let mut text = readers.0.join().unwrap_or_default();
    let e = readers.1.join().unwrap_or_default();
    if !e.trim().is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&e);
    }
    debug!("{} -> {status}: {}", shown(), text.trim());
    Ok(Output { ok: status.success(), text })
}

// ----- system calls -------------------------------------------------------

/// One mounted file system.
pub(crate) struct Mount {
    pub fs_type: String,
    /// What is mounted (/dev/disk6s1, or the NFS source).
    pub from: String,
    /// Where.
    pub on: String,
    /// Its size and the space free for anyone, in bytes.
    pub size: u64,
    pub free: u64,
    /// On a disk of this Mac (not a network file system).
    pub local: bool,
    pub read_only: bool,
}

/// `struct statfs` with 64-bit inodes (sys/mount.h).
#[repr(C)]
struct StatFs {
    f_bsize: u32,
    f_iosize: i32,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [i32; 2],
    f_owner: u32,
    f_type: u32,
    f_flags: u32,
    f_fssubtype: u32,
    f_fstypename: [c_char; 16],
    f_mntonname: [c_char; 1024],
    f_mntfromname: [c_char; 1024],
    f_flags_ext: u32,
    f_reserved: [u32; 7],
}

const MNT_NOWAIT: c_int = 2;
const MNT_RDONLY: u32 = 0x1;
const MNT_LOCAL: u32 = 0x1000;
const MNT_FORCE: c_int = 0x0008_0000;
/// _IOW('A', 1, uint32_t) (sys/fsctl.h).
const FSIOC_SYNC_VOLUME: u64 = 0x8004_4101;
const FSCTL_SYNC_FULLSYNC: u32 = 1;
const FSCTL_SYNC_WAIT: u32 = 2;

extern "C" {
    fn geteuid() -> u32;
    #[cfg_attr(target_arch = "x86_64", link_name = "getfsstat$INODE64")]
    fn getfsstat(buf: *mut StatFs, bufsize: c_int, mode: c_int) -> c_int;
    #[link_name = "unmount"]
    fn sys_unmount(dir: *const c_char, flags: c_int) -> c_int;
    fn fsctl(path: *const c_char, request: u64, data: *mut c_void, options: u32) -> c_int;
    fn sysctlbyname(
        name: *const c_char,
        old: *mut c_void,
        oldlen: *mut usize,
        new: *mut c_void,
        newlen: usize,
    ) -> c_int;
}

fn cstr(b: &[c_char]) -> String {
    // SAFETY: the kernel ends each name with a NUL inside the array.
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(b.as_ptr().cast(), b.len()) };
    let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Every mounted file system, as the kernel last knew it (nothing is
/// asked of any file system, so a missing NFS server cannot hold it up).
pub(crate) fn mounts() -> Vec<Mount> {
    for _ in 0..3 {
        // SAFETY: a null buffer asks for the count.
        let n = unsafe { getfsstat(std::ptr::null_mut(), 0, MNT_NOWAIT) };
        if n <= 0 {
            return Vec::new();
        }
        let room = n as usize + 4;
        let mut v: Vec<StatFs> = Vec::with_capacity(room);
        let bytes = (room * std::mem::size_of::<StatFs>()) as c_int;
        // SAFETY: room for `room` entries; the kernel fills `got` of them.
        let got = unsafe { getfsstat(v.as_mut_ptr(), bytes, MNT_NOWAIT) };
        if got < 0 {
            return Vec::new();
        }
        if (got as usize) < room {
            // SAFETY: the kernel wrote `got` whole entries.
            unsafe { v.set_len(got as usize) };
            return v
                .iter()
                .map(|s| Mount {
                    fs_type: cstr(&s.f_fstypename),
                    from: cstr(&s.f_mntfromname),
                    on: cstr(&s.f_mntonname),
                    size: s.f_blocks.saturating_mul(s.f_bsize.into()),
                    free: s.f_bavail.saturating_mul(s.f_bsize.into()),
                    local: s.f_flags & MNT_LOCAL != 0,
                    read_only: s.f_flags & MNT_RDONLY != 0,
                })
                .collect();
        }
        // More mounts appeared meanwhile: ask again.
    }
    Vec::new()
}

/// The file system mounted exactly at `p` (a path without links), if one
/// is. Nothing is asked of the file system there.
fn mount_at(p: &Path) -> Option<Mount> {
    mounts().into_iter().rev().find(|m| Path::new(&m.on) == p)
}

fn c_path(p: &Path) -> Result<CString, io::Error> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn unmount(p: &Path, force: bool) -> io::Result<()> {
    let c = c_path(p)?;
    // SAFETY: a NUL-terminated path.
    if unsafe { sys_unmount(c.as_ptr(), if force { MNT_FORCE } else { 0 }) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Makes the volume mounted at `at` write everything it holds and flush
/// the disk, waiting up to `wait`.
fn sync_volume(at: &str, wait: Duration) -> Result<(), String> {
    let c = c_path(Path::new(at)).map_err(|e| format!("cannot sync {at}: {e}"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    thread::Builder::new()
        .name("sync-volume".into())
        .spawn(move || {
            let mut flags = FSCTL_SYNC_FULLSYNC | FSCTL_SYNC_WAIT;
            // SAFETY: a NUL-terminated path and a u32 argument.
            let r = unsafe { fsctl(c.as_ptr(), FSIOC_SYNC_VOLUME, (&mut flags as *mut u32).cast(), 0) };
            let _ = tx.send(if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) });
        })
        .map_err(|e| format!("cannot sync {at}: {e}"))?;
    match rx.recv_timeout(wait) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("syncing {at} failed: {e}")),
        Err(_) => Err(format!("{at} did not finish syncing within {} s", wait.as_secs())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statfs_has_the_kernels_layout() {
        assert_eq!(std::mem::size_of::<StatFs>(), 2168);
    }

    #[test]
    fn mounts_include_the_root() {
        assert!(mounts().iter().any(|m| m.on == "/"));
        assert!(mount_at(Path::new("/")).is_some());
        assert!(mount_at(Path::new("/usr/bin")).is_none());
    }

    #[test]
    fn commands_run_and_time_out() {
        let o = run("/bin/sh", &["-c", "echo out; echo err >&2; exit 3"], Duration::from_secs(10)).unwrap();
        assert!(!o.ok);
        assert_eq!(o.text, "out\nerr\n");
        let t = Instant::now();
        assert!(run("/bin/sleep", &["30"], Duration::from_millis(300)).unwrap_err().contains("did not finish"));
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_boot_is_known() {
        assert_eq!(boot_id(), boot_id());
        assert_eq!(boot_id().len(), 16);
    }
}
