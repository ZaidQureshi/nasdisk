//! The Linux frontend: the served disk becomes /dev/nbdN through the
//! kernel's own NBD driver, set up over generic netlink and fed over a Unix
//! socket pair, so nothing listens on any port and no other tool is needed.
//!
//! The device is made with one connection, 512-byte blocks (as the Windows
//! frontend's 512e disk, so a partition table works on both), no request
//! timeout of the driver's own, and a block-layer timer of 5 s: requests a
//! crashed serve took with it are sent again within 5 s of the next serve
//! taking the device back. Its backend name ("nasdisk:NAME:VOLUME") is how
//! that next serve finds it, in /sys/block/nbdN/backend.
//!
//! A stop or detach is refused while the device is mounted, claimed (device
//! mapper, LVM, RAID, swap) or open in a process: the kernel would fail the
//! file system's I/O once the device goes.

mod netlink;
pub(crate) mod server;

use iscsi_target::{info, warn, TargetStats};
use nasdisk_engine::Engine;
use server::Server;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Seconds requests wait for a new connection after the serve that had the
/// device ended without detaching it: time for it to be started again.
const DEAD_CONN_TIMEOUT: u64 = 120;

/// The block layer's timer for a request, in ms: when it fires for a request
/// sent on a connection that has since been replaced, the request is sent
/// again on the new one.
const IO_TIMEOUT_MS: u32 = 5000;

/// The largest request the kernel sends us, in KiB.
const MAX_SECTORS_KB: u32 = 1024;

const LOGICAL_BLOCK: u64 = 512;

/// How long a stop waits for requests in flight before it is refused.
const DRAIN_WAIT: Duration = Duration::from_secs(10);

/// How long a stop waits for an open of the device to go away.
const IN_USE_WAIT: Duration = Duration::from_secs(3);

/// How long the file systems on the device get, at a shutdown, to write
/// what they hold (their writes come to this serve).
const SHUTDOWN_SYNC_WAIT: Duration = Duration::from_secs(30);

/// The served disk as /dev/nbdN.
pub(crate) struct Nbd {
    index: u32,
    backend: String,
    server: Option<Server>,
    /// The device was detached: the kernel no longer sends anything.
    released: bool,
}

/// What the device's backend file says for this disk and volume.
pub(crate) fn backend_id(name: &str, volume: &nasdisk_engine::Uuid) -> String {
    format!("nasdisk:{name}:{volume}")
}

fn sys(index: u32) -> String {
    format!("/sys/block/nbd{index}")
}

/// The device whose backend file says `backend`, left by a serve that
/// ended without detaching it.
fn find_backend(backend: &str) -> Option<u32> {
    for e in fs::read_dir("/sys/block").ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(index) = name.strip_prefix("nbd").and_then(|n| n.parse::<u32>().ok()) else { continue };
        if fs::read_to_string(e.path().join("backend")).is_ok_and(|b| b.trim() == backend) {
            return Some(index);
        }
    }
    None
}

/// Best effort: a sysfs setting of the device's queue.
fn set_queue(index: u32, what: &str, value: u32) {
    let p = format!("{}/queue/{what}", sys(index));
    if let Err(e) = fs::write(&p, value.to_string()) {
        warn!("cannot set {p} to {value}: {e}");
    }
}

/// Guards serve against the low-memory deadlock of any disk served from
/// user space, where the kernel writes to the disk to free memory and
/// serve needs memory to take the writes: it is marked as an I/O flusher,
/// its memory is locked (the program fully, what it allocates later as it
/// is used), and the OOM killer leaves it alone. Call before any thread
/// starts.
pub(crate) fn harden() {
    mark_io_flusher();
    lock_memory();
    if let Err(e) = fs::write("/proc/self/oom_score_adj", "-1000") {
        warn!("cannot keep the OOM killer away from nasdisk: {e}");
    }
}

/// Locks the pages mapped now into memory, and every page mapped later
/// once it is first used (Linux 4.4).
fn lock_memory() {
    extern "C" {
        fn mlockall(flags: i32) -> i32;
    }
    const MCL_CURRENT: i32 = 1;
    const MCL_FUTURE: i32 = 2;
    const MCL_ONFAULT: i32 = 4;
    // SAFETY: mlockall with flags only. The second call sets the rule for
    // later mappings and leaves the current ones locked.
    let r = unsafe {
        if mlockall(MCL_CURRENT) != 0 {
            -1
        } else {
            mlockall(MCL_FUTURE | MCL_ONFAULT)
        }
    };
    if r != 0 {
        let e = io::Error::last_os_error();
        warn!("cannot lock nasdisk's memory ({e}): under memory pressure the drive may stall");
    }
}

/// Marks this process as one the kernel's memory reclaim must not wait on
/// (PR_SET_IO_FLUSHER, Linux 5.6): serve answers the block I/O that reclaim
/// itself may be waiting for. Call before any thread starts.
fn mark_io_flusher() {
    extern "C" {
        fn prctl(option: i32, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> i32;
    }
    const PR_SET_IO_FLUSHER: i32 = 57;
    // SAFETY: prctl with integer arguments only.
    if unsafe { prctl(PR_SET_IO_FLUSHER, 1, 0, 0, 0) } != 0 {
        let e = io::Error::last_os_error();
        warn!("cannot mark nasdisk as an I/O flusher ({e}): under memory pressure the drive may stall");
    }
}

impl Nbd {
    /// Attaches the engine's disk as an NBD device, or takes back the one a
    /// serve of the same disk and volume left, and serves it.
    pub(crate) fn attach(engine: Arc<Engine>, name: &str, workers: usize) -> Result<Nbd, String> {
        let size = engine.virtual_size();
        let backend = backend_id(name, &engine.image().image_uuid);
        let (kernel, ours) = UnixStream::pair().map_err(|e| format!("cannot make a socket pair: {e}"))?;
        let probe = ours.try_clone().map_err(|e| format!("cannot duplicate a socket: {e}"))?;
        // Serving starts first: the kernel may read the partition table as
        // soon as the device exists.
        let server = Server::start(engine, ours, workers).map_err(|e| format!("cannot start the NBD threads: {e}"))?;
        let connect = || {
            netlink::connect(&netlink::Connect {
                size,
                block: LOGICAL_BLOCK,
                timeout: 0,
                dead_timeout: DEAD_CONN_TIMEOUT,
                server_flags: server::FLAG_HAS_FLAGS
                    | server::FLAG_SEND_FLUSH
                    | server::FLAG_SEND_FUA
                    | server::FLAG_SEND_TRIM,
                backend: &backend,
                fd: kernel.as_raw_fd(),
            })
        };
        let mut took_back = false;
        let attached = match find_backend(&backend) {
            Some(index) => {
                let sectors: u64 = fs::read_to_string(format!("{}/size", sys(index)))
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0);
                if sectors * 512 != size {
                    Err(io::Error::other(format!(
                        "/dev/nbd{index} was left by an earlier serve of this volume with {} bytes, not {size}; \
                         detach it (nbd-client -d /dev/nbd{index}) once nothing uses it",
                        sectors * 512
                    )))
                } else {
                    match netlink::reconfigure(index, &backend, kernel.as_raw_fd()) {
                        Ok(()) => {
                            took_back = true;
                            Ok(index)
                        }
                        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(e),
                        // Being torn down, or no longer configured: the
                        // kernel kept nothing, so a new device it is.
                        Err(e) => {
                            warn!("cannot take back /dev/nbd{index} ({e}); attaching a new device");
                            connect()
                        }
                    }
                }
            }
            None => connect(),
        };
        // The kernel holds its own reference to its end now, if it kept it:
        // once ours is closed, a socket it did not keep is closed too.
        drop(kernel);
        let attached = attached.and_then(|index| {
            if peer_closed(&probe) {
                Err(io::Error::other(format!(
                    "/dev/nbd{index} is still served by another process (its connection is alive); stop that \
                     process first"
                )))
            } else {
                Ok(index)
            }
        });
        drop(probe);
        let index = match attached {
            Ok(i) => i,
            Err(e) => {
                server.stop("the device could not be attached");
                return Err(e.to_string());
            }
        };
        if took_back {
            // Its queue keeps the settings below. Setting max_sectors_kb
            // again would freeze the queue until the requests the old serve
            // took with it are sent again, up to IO_TIMEOUT_MS from now.
            info!("took back /dev/nbd{index}, which an earlier serve left attached");
        } else {
            set_queue(index, "io_timeout", IO_TIMEOUT_MS);
            set_queue(index, "max_sectors_kb", MAX_SECTORS_KB);
        }
        // The kernel announces a new device before its backend file exists:
        // announce it again, so that udev rules that match the backend (the
        // service's /dev/nasdisk/NAME) see it.
        let _ = fs::write(format!("{}/uevent", sys(index)), "change");
        Ok(Nbd { index, backend, server: Some(server), released: false })
    }

    pub(crate) fn device(&self) -> String {
        format!("/dev/nbd{}", self.index)
    }

    pub(crate) fn backend(&self) -> &str {
        &self.backend
    }

    pub(crate) fn stats(&self) -> TargetStats {
        self.server.as_ref().map(Server::stats).unwrap_or_default()
    }

    /// Why the kernel's connection ended, when it was not our detach: the
    /// device is gone, and there is nothing left to serve.
    pub(crate) fn lost(&self) -> Option<String> {
        if self.released {
            return None;
        }
        self.server.as_ref().and_then(Server::ended)
    }

    /// The device and where it is mounted, for the status file.
    pub(crate) fn describe(&self) -> String {
        if self.released {
            return format!("{} detached", self.device());
        }
        let mounts = mount_points(self.index);
        if mounts.is_empty() {
            format!("{} (not mounted)", self.device())
        } else {
            format!("{} mounted at {}", self.device(), mounts.join(", "))
        }
    }

    /// What keeps the device from being detached, if anything.
    pub(crate) fn in_use(&self) -> Option<String> {
        in_use(self.index)
    }

    /// Detaches the device, refused (saying why) while it is in use or
    /// requests are still in flight. Afterwards the engine gets nothing
    /// more from the kernel.
    pub(crate) fn release(&mut self) -> Result<(), String> {
        if self.released {
            return Ok(());
        }
        let dev = self.device();
        // udev and blkid open a device for a moment after every change: an
        // open that does not last is no reason to refuse. A mount is.
        let t = Instant::now();
        while let Some(why) = self.in_use() {
            if t.elapsed() >= IN_USE_WAIT || !mount_points(self.index).is_empty() {
                return Err(why);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // Claim the device while detaching it, so that nothing mounts it
        // between the check and the detach.
        let claim = fs::OpenOptions::new().read(true).custom_flags(O_EXCL).open(&dev).ok();
        self.drain()?;
        self.detach_now("detached")?;
        drop(claim);
        // The kernel announces the detach just before it removes the
        // backend and pid files: announce it again, so that udev drops the
        // service's /dev/nasdisk link and systemd sees the device go.
        let _ = fs::write(format!("{}/uevent", sys(self.index)), "change");
        Ok(())
    }

    /// Waits up to DRAIN_WAIT for the requests in flight to be answered.
    fn drain(&self) -> Result<(), String> {
        let Some(server) = &self.server else { return Ok(()) };
        let t = Instant::now();
        loop {
            let (n, held) = server.in_flight();
            if n == 0 {
                return Ok(());
            }
            if t.elapsed() >= DRAIN_WAIT {
                return Err(format!(
                    "{n} request(s) to {} are still in flight{}",
                    self.device(),
                    if held > 0 { format!(", {held} of them waiting for the NAS") } else { String::new() }
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Detaches the device from the kernel and stops serving it.
    fn detach_now(&mut self, why: &str) -> Result<(), String> {
        let dev = self.device();
        netlink::disconnect(self.index).map_err(|e| e.to_string())?;
        self.released = true;
        if let Some(server) = self.server.take() {
            let (errors, holds) = server.errors_and_holds();
            if errors + holds > 0 {
                info!("NBD requests that failed: {errors}; that waited for the NAS: {holds}");
            }
            // The kernel closes the connection; wait for that, briefly.
            let t = Instant::now();
            while server.ended().is_none() && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(10));
            }
            server.stop(why);
        }
        info!("detached {dev}");
        Ok(())
    }

    /// The system is shutting down, and something may still use the
    /// device: every file system on it writes what it holds (through this
    /// serve, into the cache), then the device is detached whatever uses
    /// it. Writes that come later fail; nothing acknowledged is lost, and a
    /// file system that stayed mounted replays its journal at its next
    /// mount.
    pub(crate) fn shutdown(&mut self) {
        if self.released {
            return;
        }
        let dev = self.device();
        let mounts = mount_points(self.index);
        if mounts.is_empty() {
            match self.release() {
                Ok(()) => return,
                Err(why) => warn!("{why}; detaching {dev} anyway, as the system is shutting down"),
            }
        } else {
            warn!("{dev} is still mounted at {}; syncing, then detaching it anyway", mounts.join(", "));
            for m in &mounts {
                match sync_file_system(m, SHUTDOWN_SYNC_WAIT) {
                    Ok(()) => info!("synced {m}"),
                    Err(e) => warn!("{e}"),
                }
            }
        }
        if let Err(e) = self.drain() {
            warn!("{e}; they fail");
        }
        if let Err(e) = self.detach_now("the system is shutting down") {
            warn!("cannot detach {dev}: {e}");
        }
    }

    /// Stops serving. A device that was not detached stays attached, with
    /// its requests waiting (up to two minutes) for the next serve to take
    /// it back.
    pub(crate) fn stop(mut self) -> TargetStats {
        let stats = self.stats();
        if let Some(server) = self.server.take() {
            let (errors, holds) = server.errors_and_holds();
            if errors + holds > 0 {
                info!("NBD requests that failed: {errors}; that waited for the NAS: {holds}");
            }
            if !self.released {
                warn!(
                    "{} stays attached without a server: its requests wait up to {} s for the next serve",
                    self.device(),
                    DEAD_CONN_TIMEOUT
                );
            }
            server.stop("serve is stopping");
        }
        stats
    }
}

const O_EXCL: i32 = 0o200;

/// Makes the file system mounted at `at` write what it holds (syncfs),
/// waiting up to `wait` for it.
fn sync_file_system(at: &str, wait: Duration) -> Result<(), String> {
    extern "C" {
        fn syncfs(fd: i32) -> i32;
    }
    let dir = fs::File::open(at).map_err(|e| format!("cannot open {at} to sync it: {e}"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("syncfs".into())
        .spawn(move || {
            // SAFETY: a valid descriptor, open for the whole call.
            let r = unsafe { syncfs(dir.as_raw_fd()) };
            let _ = tx.send(if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) });
        })
        .map_err(|e| format!("cannot sync {at}: {e}"))?;
    match rx.recv_timeout(wait) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("syncing {at} failed: {e}")),
        Err(_) => Err(format!("{at} did not finish syncing within {} s", wait.as_secs())),
    }
}

/// Whether the other end of a stream socket was closed.
fn peer_closed(sock: &UnixStream) -> bool {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    }
    const POLLHUP: i16 = 0x10;
    const POLLRDHUP: i16 = 0x2000;
    let mut p = PollFd { fd: sock.as_raw_fd(), events: POLLRDHUP, revents: 0 };
    // SAFETY: one valid pollfd, no waiting.
    unsafe { poll(&mut p, 1, 0) == 1 && p.revents & (POLLHUP | POLLRDHUP) != 0 }
}

/// The `major:minor` numbers of the device and its partitions.
fn dev_numbers(index: u32) -> Vec<(String, String)> {
    let base = sys(index);
    let mut out = Vec::new();
    let name = format!("nbd{index}");
    if let Ok(d) = fs::read_to_string(format!("{base}/dev")) {
        out.push((d.trim().to_string(), format!("/dev/{name}")));
    }
    if let Ok(dir) = fs::read_dir(&base) {
        for e in dir.flatten() {
            let part = e.file_name().to_string_lossy().into_owned();
            if part.starts_with(&name) && part != name {
                if let Ok(d) = fs::read_to_string(e.path().join("dev")) {
                    out.push((d.trim().to_string(), format!("/dev/{part}")));
                }
            }
        }
    }
    out
}

/// Where the device or its partitions are mounted (in this mount namespace).
fn mount_points(index: u32) -> Vec<String> {
    let devs = dev_numbers(index);
    let Ok(text) = fs::read_to_string("/proc/self/mountinfo") else { return Vec::new() };
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            let (num, at) = (f.get(2)?, f.get(4)?);
            devs.iter().any(|(d, _)| d == num).then(|| unescape(at))
        })
        .collect()
}

/// Mount points in mountinfo escape space, tab, newline and backslash.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Why the device cannot be detached now, if it cannot.
fn in_use(index: u32) -> Option<String> {
    let dev = format!("/dev/nbd{index}");
    let mounts = mount_points(index);
    if !mounts.is_empty() {
        return Some(format!("{dev} is mounted at {}; unmount it first", mounts.join(", ")));
    }
    let holders: Vec<String> = dev_numbers(index)
        .iter()
        .filter_map(|(_, path)| {
            let name = path.trim_start_matches("/dev/");
            let dir = if name == format!("nbd{index}") {
                format!("{}/holders", sys(index))
            } else {
                format!("{}/{name}/holders", sys(index))
            };
            fs::read_dir(dir).ok()
        })
        .flat_map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>())
        .collect();
    if !holders.is_empty() {
        return Some(format!("{dev} is held by {} (device mapper, LVM or RAID)", holders.join(", ")));
    }
    // Claimed in a way the above does not show: mounted in another mount
    // namespace, swap, or opened exclusively (mkfs, a VM).
    if Path::new(&dev).exists() {
        if let Err(e) = fs::OpenOptions::new().read(true).custom_flags(O_EXCL).open(&dev) {
            if e.raw_os_error() == Some(16) {
                return Some(format!(
                    "{dev} is in use (mounted in another mount namespace, used as swap, or opened exclusively)"
                ));
            }
        }
    }
    if let Some((pid, comm)) = opened_by(index) {
        return Some(format!("{dev} is open in process {pid} ({comm})"));
    }
    None
}

/// A process (other than this one) that has the device or a partition open.
fn opened_by(index: u32) -> Option<(u32, String)> {
    let paths: Vec<String> = dev_numbers(index).into_iter().map(|(_, p)| p).collect();
    let me = std::process::id();
    for e in fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        if pid == me {
            continue;
        }
        let Ok(fds) = fs::read_dir(e.path().join("fd")) else { continue };
        for fd in fds.flatten() {
            if let Ok(target) = fs::read_link(fd.path()) {
                if paths.iter().any(|p| Path::new(p) == target) {
                    let comm = fs::read_to_string(e.path().join("comm")).unwrap_or_default().trim().to_string();
                    return Some((pid, comm));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_points_are_unescaped() {
        assert_eq!(unescape(r"/mnt/my\040games"), "/mnt/my games");
        assert_eq!(unescape(r"/a\134b"), r"/a\b");
        assert_eq!(unescape("/plain"), "/plain");
        assert_eq!(unescape(r"/odd\04"), r"/odd\04");
    }

    #[test]
    fn backend_names_name_disk_and_volume() {
        let u = nasdisk_engine::Uuid::from_random([3; 16]);
        let b = backend_id("games", &u);
        assert!(b.starts_with("nasdisk:games:") && b.ends_with(&u.to_string()), "{b}");
    }

    #[test]
    fn a_closed_peer_is_seen_at_once() {
        let (a, b) = UnixStream::pair().unwrap();
        let c = b.try_clone().unwrap();
        assert!(!peer_closed(&a));
        drop(b);
        assert!(!peer_closed(&a), "a duplicate still holds the socket");
        drop(c);
        assert!(peer_closed(&a));
    }

    #[test]
    fn a_device_that_does_not_exist_is_not_in_use() {
        assert_eq!(in_use(999_999), None);
        assert!(mount_points(999_999).is_empty());
        assert_eq!(find_backend("nasdisk:no-such-disk:0"), None);
    }
}
