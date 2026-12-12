//! End-to-end tests of the `nasdisk` binary with a file as the NAS volume:
//! the setup commands prepare a volume and a cache, `nasdisk serve` runs as
//! a child process, and a minimal iSCSI initiator logs in with CHAP, writes,
//! reads back and checks everything against a model of the disk, across
//! clean restarts (warm cache) and kills (cold cache).

#![cfg(unix)]

#[path = "support/initiator.rs"]
mod initiator;

use initiator::{Initiator, BLOCK};
use std::fs::{self, File};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const DISK: usize = 32 << 20;
const IQN: &str = "iqn.2026-12.local.nasdisk:e2e";

fn nasdisk(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_nasdisk")).args(args).output().expect("cannot run nasdisk")
}

fn nasdisk_ok(args: &[&str]) -> String {
    let out = nasdisk(args);
    assert!(out.status.success(), "nasdisk {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A NAS volume file, a cache file, a CHAP secret and a configuration in a
/// temporary directory. The directory is kept if the test fails.
struct Env {
    dir: PathBuf,
    conf: PathBuf,
    nas: PathBuf,
    addr: SocketAddr,
    secret: Vec<u8>,
}

impl Env {
    fn new(name: &str) -> Env {
        Self::with_log(name, 0)
    }

    /// With `log_mib` > 0, a write-back cache with a write log that size.
    fn with_log(name: &str, log_mib: u64) -> Env {
        let dir = std::env::temp_dir().join(format!("nasdisk-e2e-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let nas = dir.join("nas.img");
        File::create(&nas).unwrap().set_len(DISK as u64 + (1 << 20)).unwrap();
        let addr: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
        let conf = dir.join("nasdisk.conf");
        Self::write_conf(&conf, &dir, &nas, addr);
        if log_mib > 0 {
            let text = fs::read_to_string(&conf).unwrap().replace("cache_size = 64M", "cache_size = 160M");
            fs::write(&conf, format!("{text}log_size = {log_mib}M\n")).unwrap();
        }
        let c = conf.to_str().unwrap();
        nasdisk_ok(&["chap-create", "-c", c]);
        nasdisk_ok(&["cache-create", "-c", c]);
        nasdisk_ok(&["image-format", "-c", c, "--yes-destroy-data", "--label", "e2e"]);
        let secret = fs::read_to_string(dir.join("chap.txt")).unwrap().trim().as_bytes().to_vec();
        Env { dir, conf, nas, addr, secret }
    }

    fn write_conf(conf: &PathBuf, dir: &std::path::Path, nas: &std::path::Path, addr: SocketAddr) {
        fs::write(
            conf,
            format!(
                "nas_path = {}\nnas_sector = 4096\ncache_path = {}\ncache_size = 64M\nlisten = {addr}\n\
                 allowed_pids = any\nchap_secret_file = {}\nname = e2e\nstats_interval = 1\nfrontend = iscsi\n",
                nas.display(),
                dir.join("cache.bin").display(),
                dir.join("chap.txt").display()
            ),
        )
        .unwrap();
    }

    fn start(&self) -> Server {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        let n = RUNS.fetch_add(1, Ordering::Relaxed);
        Server::start(&self.conf, &self.dir.join(format!("serve-{n}.log")))
    }

    fn login(&self) -> Initiator {
        Initiator::login(self.addr, IQN, "nasdisk", &self.secret).expect("login failed")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// A running `nasdisk serve`.
struct Server {
    child: Child,
    log: PathBuf,
}

impl Server {
    fn start(conf: &std::path::Path, log: &std::path::Path) -> Server {
        let child = Command::new(env!("CARGO_BIN_EXE_nasdisk"))
            .args(["serve", "-c", conf.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(File::create(log).unwrap())
            .spawn()
            .unwrap();
        let s = Server { child, log: log.to_path_buf() };
        s.wait_for("serving ");
        s
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_for(&self, what: &str) {
        let t = Instant::now();
        while !self.log().contains(what) {
            assert!(t.elapsed() < Duration::from_secs(20), "no {what:?} in the log:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stops the server with SIGTERM; returns its log.
    fn stop(mut self) -> String {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: sends a signal to our own child.
        unsafe { kill(self.child.id() as i32, 15) };
        let t = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "serve exited with {status}:\n{}", self.log());
                return self.log();
            }
            assert!(t.elapsed() < Duration::from_secs(30), "serve did not stop:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Kills the server at once (SIGKILL), like a crash or power loss of the
    /// service; returns its log.
    fn kill(mut self) -> String {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        self.log()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn fill(&mut self, b: &mut [u8]) {
        for c in b.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
}

/// What the disk should hold. Blocks that were unmapped are unknown until
/// written again: they may read as zeros or as their old contents.
struct Model {
    data: Vec<u8>,
    known: Vec<bool>,
}

impl Model {
    fn new() -> Model {
        // The volume file starts sparse, so a new disk reads as zeros.
        Model { data: vec![0; DISK], known: vec![true; DISK / BLOCK] }
    }

    fn check(&self, lba: u64, got: &[u8], context: &str) {
        for (i, chunk) in got.chunks(BLOCK).enumerate() {
            let b = lba as usize + i;
            if self.known[b] {
                assert!(chunk == &self.data[b * BLOCK..(b + 1) * BLOCK], "{context}: block {b} differs");
            }
        }
    }

    /// Reads the whole disk through the initiator and checks it.
    fn verify_all(&self, ini: &mut Initiator, context: &str) {
        let per = (256 << 10) / BLOCK;
        for lba in (0..DISK / BLOCK).step_by(per) {
            let got = ini.read(lba as u64, per as u32).unwrap();
            self.check(lba as u64, &got, context);
        }
    }

    /// Checks the NAS volume file itself: the virtual disk starts 1 MiB in.
    fn verify_nas_file(&self, nas: &std::path::Path) {
        let f = File::open(nas).unwrap();
        let mut got = vec![0u8; DISK];
        f.read_exact_at(&mut got, 1 << 20).unwrap();
        self.check(0, &got, "NAS volume file");
    }
}

/// Random writes, reads, unmaps and flushes, half of them in a 4 MiB hot
/// spot so that reads hit the cache. Offsets and lengths are in 512-byte
/// blocks, so many writes cover only part of a 4 KiB NAS sector.
fn random_io(ini: &mut Initiator, model: &mut Model, rng: &mut Rng, ops: usize) {
    let blocks = (DISK / BLOCK) as u64;
    for op in 0..ops {
        let max = if rng.below(4) == 0 { 512 } else { 64 };
        let len = 1 + rng.below(max);
        let start = if rng.below(2) == 0 { rng.below((4 << 20) / BLOCK as u64) } else { rng.below(blocks) };
        let start = start.min(blocks - len);
        let (s, n) = (start as usize, len as usize);
        match rng.below(20) {
            0..=8 => {
                let mut buf = vec![0u8; n * BLOCK];
                rng.fill(&mut buf);
                ini.write(start, &buf).unwrap_or_else(|e| panic!("op {op}: write at {start}: {e}"));
                model.data[s * BLOCK..(s + n) * BLOCK].copy_from_slice(&buf);
                model.known[s..s + n].fill(true);
            }
            9..=17 => {
                let got = ini.read(start, len as u32).unwrap_or_else(|e| panic!("op {op}: read at {start}: {e}"));
                model.check(start, &got, &format!("op {op}: read of {len} blocks at {start}"));
            }
            18 => {
                ini.unmap(start, len as u32).unwrap();
                model.known[s..s + n].fill(false);
            }
            _ => ini.sync_cache().unwrap(),
        }
    }
}

/// The percentage in "N% from the SSD" of the log's totals line.
fn total_hit_percent(log: &str) -> f64 {
    let line = log.lines().find(|l| l.contains("totals: ")).expect("no totals line");
    let end = line.find("% from the SSD").expect("no hit percentage");
    let start = line[..end].rfind(' ').unwrap() + 1;
    line[start..end].parse().unwrap()
}

#[test]
fn data_survives_clean_restarts_and_kills() {
    let env = Env::new("restarts");
    let mut model = Model::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);

    // 1. A new cache: cold start, random I/O, clean stop.
    let server = env.start();
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 600);
    model.verify_all(&mut ini, "first run");
    ini.logout().unwrap();
    let log = server.stop();
    assert!(log.contains("cold start: the cache held no data of this volume"), "{log}");
    assert!(log.contains("closed: the cache map was saved"), "{log}");
    assert!(!log.contains("ERRORS"), "{log}");
    // Writes go through: the NAS volume alone holds everything.
    model.verify_nas_file(&env.nas);

    // 2. Warm start: the saved map is loaded and reads hit the SSD.
    let server = env.start();
    let log = server.log();
    assert!(log.contains("warm start: "), "{log}");
    let mut ini = env.login();
    model.verify_all(&mut ini, "after a clean restart");
    ini.logout().unwrap();
    let log = server.stop();
    let hits = total_hit_percent(&log);
    assert!(hits > 50.0, "only {hits}% of the reads after a warm start came from the SSD:\n{log}");

    // 3. More I/O, then the service is killed without logging out.
    let server = env.start();
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 400);
    drop(ini);
    server.kill();

    // 4. After the kill the saved map is not trusted: cold start, and every
    // acknowledged write is there.
    let server = env.start();
    let log = server.log();
    assert!(log.contains("cold start: the cache was not closed cleanly"), "{log}");
    let mut ini = env.login();
    model.verify_all(&mut ini, "after a kill");
    random_io(&mut ini, &mut model, &mut rng, 200);
    ini.logout().unwrap();
    server.stop();
    model.verify_nas_file(&env.nas);
}

/// Waits until a statistics line says the write log is empty.
fn wait_written_back(server: &Server) {
    let t = Instant::now();
    loop {
        let log = server.log();
        if log.lines().rev().find(|l| l.contains(" used (")).is_some_and(|l| l.contains("; log 0.0 MiB of ")) {
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "writeback did not finish:\n{log}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn image_dirty(env: &Env) -> bool {
    let out = nasdisk_ok(&["image-info", "-c", env.conf.to_str().unwrap()]);
    out.lines().any(|l| l.starts_with("dirty:") && l.ends_with("true"))
}

#[test]
fn write_back_data_survives_clean_restarts_and_kills() {
    let env = Env::with_log("write-back", 64);
    let info = nasdisk_ok(&["cache-info", "-c", env.conf.to_str().unwrap()]);
    assert!(info.contains("write-back, 64.0 MiB write log"), "{info}");
    let mut model = Model::new();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);

    // 1. Writes go to the log; writeback copies them to the NAS.
    let server = env.start();
    let log = server.log();
    assert!(log.contains("write-back: 64.0 MiB write log; 0 records"), "{log}");
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 600);
    model.verify_all(&mut ini, "first run");
    wait_written_back(&server);
    ini.logout().unwrap();
    let log = server.stop();
    assert!(log.contains("closed: the cache map was saved"), "{log}");
    assert!(!log.contains("ERRORS"), "{log}");
    assert!(!log.contains("not yet on the NAS"), "{log}");
    model.verify_nas_file(&env.nas);
    assert!(!image_dirty(&env), "an empty log releases the volume at close");

    // 2. Killed with data in the log: the next start replays it.
    let server = env.start();
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 400);
    drop(ini);
    server.kill();
    assert!(image_dirty(&env), "the volume stays tied to the cache while its log holds data");
    let server = env.start();
    let log = server.log();
    assert!(log.contains("cold start: the cache was not closed cleanly"), "{log}");
    let mut ini = env.login();
    model.verify_all(&mut ini, "after a kill");
    random_io(&mut ini, &mut model, &mut rng, 200);
    model.verify_all(&mut ini, "after more I/O");
    wait_written_back(&server);
    ini.logout().unwrap();
    server.stop();
    model.verify_nas_file(&env.nas);

    // 3. Warm start: the saved map is loaded and reads hit the SSD.
    let server = env.start();
    assert!(server.log().contains("warm start: "), "{}", server.log());
    let mut ini = env.login();
    model.verify_all(&mut ini, "after a clean restart");
    ini.logout().unwrap();
    server.stop();
}

fn status_of(env: &Env) -> std::collections::BTreeMap<String, String> {
    let text = fs::read_to_string(env.dir.join("e2e.status")).unwrap();
    text.lines().filter_map(|l| l.split_once(" = ")).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The status file once it shows `state`. serve logs that it is serving a
/// moment before it writes the file, so a test that saw the log line waits.
fn status_once(env: &Env, state: &str) -> std::collections::BTreeMap<String, String> {
    let t = Instant::now();
    loop {
        let st = status_of(env);
        if st.get("state").map(String::as_str) == Some(state) {
            return st;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "the status file never showed {state}: {st:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
const SIGUSR1: i32 = 10;
#[cfg(not(target_os = "linux"))]
const SIGUSR1: i32 = 30;

fn signal(server: &Server, sig: i32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: signals our own child.
    unsafe { kill(server.child.id() as i32, sig) };
}

#[test]
fn the_status_file_follows_serve() {
    let env = Env::with_log("status", 64);
    let c = env.conf.to_str().unwrap();
    let server = env.start();
    let st = status_once(&env, "serving");
    assert_eq!(st["nas"], "up");
    assert_eq!(st["pid"], server.child.id().to_string());
    let mut ini = env.login();
    let mut model = Model::new();
    let mut rng = Rng(7);
    random_io(&mut ini, &mut model, &mut rng, 200);
    wait_written_back(&server);
    std::thread::sleep(Duration::from_millis(1200));
    let st = status_of(&env);
    assert!(st["written_back_bytes"].parse::<u64>().unwrap() > 0, "{st:?}");
    assert_eq!(st["log_size_bytes"], (64u64 << 20).to_string());
    let shown = nasdisk_ok(&["status", "-c", c]);
    assert!(shown.contains("state = serving") && shown.contains("log = ") && !shown.contains("_bytes"), "{shown}");
    ini.logout().unwrap();
    server.stop();
    let st = status_of(&env);
    assert_eq!(st["state"], "stopped");
    assert!(!st.contains_key("error"), "{st:?}");

    // A serve that cannot attach says why.
    fs::rename(&env.nas, env.dir.join("nas.moved")).unwrap();
    let out = nasdisk(&["serve", "-c", c]);
    assert!(!out.status.success());
    let st = status_of(&env);
    assert_eq!(st["state"], "stopped");
    assert!(st["error"].contains("nas.img"), "{st:?}");
    fs::rename(env.dir.join("nas.moved"), &env.nas).unwrap();
}

#[test]
fn a_drive_grows_with_its_volume_and_keeps_its_data_and_warm_cache() {
    let env = Env::with_log("grow", 64);
    let c = env.conf.to_str().unwrap();
    let mut model = Model::new();
    let mut rng = Rng(5);
    let server = env.start();
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 300);
    ini.logout().unwrap();
    // Not while the drive is served.
    assert!(!nasdisk(&["image-grow", "-c", c]).status.success());
    server.stop();

    // The volume is no bigger on the NAS yet.
    let out = nasdisk(&["image-grow", "-c", c]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("make the volume bigger on the NAS first"), "{err}");

    // 16 MiB more on the NAS: the drive takes all of it.
    File::options().write(true).open(&env.nas).unwrap().set_len(DISK as u64 + (17 << 20)).unwrap();
    let out = nasdisk_ok(&["image-grow", "-c", c]);
    assert!(out.contains("Grew the drive from 32.0 MiB to 48.0 MiB."), "{out}");
    assert!(nasdisk_ok(&["image-info", "-c", c]).contains("virtual disk:  48.0 MiB"));

    // It starts warm, holds what it held, and takes writes past its old end.
    let server = env.start();
    assert!(server.log().contains("warm start: "), "{}", server.log());
    let mut ini = env.login();
    model.verify_all(&mut ini, "after growing");
    let past = (DISK as u64 + (8 << 20)) / BLOCK as u64;
    let mut data = vec![0u8; 64 << 10];
    rng.fill(&mut data);
    ini.write(past, &data).unwrap();
    assert_eq!(ini.read(past, (data.len() / BLOCK) as u32).unwrap(), data);
    ini.logout().unwrap();
    let log = server.stop();
    assert!(!log.contains("ERRORS"), "{log}");
}

#[test]
fn detach_writes_everything_back_and_releases_the_volume() {
    let env = Env::with_log("detach", 64);
    let server = env.start();
    let mut ini = env.login();
    let mut model = Model::new();
    let mut rng = Rng(11);
    random_io(&mut ini, &mut model, &mut rng, 400);
    ini.logout().unwrap();
    assert!(image_dirty(&env));
    signal(&server, SIGUSR1);
    // serve stops by itself once the log is empty.
    let t = Instant::now();
    let mut server = server;
    let status = loop {
        if let Some(s) = server.child.try_wait().unwrap() {
            break s;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "serve did not finish detaching:\n{}", server.log());
        std::thread::sleep(Duration::from_millis(50));
    };
    let log = server.log();
    assert!(status.success(), "{log}");
    assert!(log.contains("detaching: the drive is logged out"), "{log}");
    assert!(log.contains("detached: everything is on the NAS, and the volume is released"), "{log}");
    assert!(!image_dirty(&env), "{log}");
    model.verify_nas_file(&env.nas);
    let st = status_of(&env);
    assert_eq!(st["state"], "stopped");
    assert!(st["detached"].ends_with("everything is on the NAS, and the volume is released"), "{st:?}");
    assert!(st["detached_unix_ms"].parse::<u64>().is_ok(), "{st:?}");
}

/// Waits for a serve that was asked to stop by a command; returns its log.
fn wait_exit(mut server: Server) -> String {
    let t = Instant::now();
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            assert!(status.success(), "serve exited with {status}:\n{}", server.log());
            return server.log();
        }
        assert!(t.elapsed() < Duration::from_secs(30), "serve did not stop:\n{}", server.log());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_stop_and_detach_commands_reach_a_console_serve() {
    let env = Env::with_log("commands", 64);
    let c = env.conf.to_str().unwrap();
    // Nothing runs yet.
    assert!(nasdisk_ok(&["stop", "-c", c]).contains("is not running"));
    let out = nasdisk(&["detach", "-c", c]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("is not running"), "{out:?}");

    // stop: serve saves the cache map and exits; the writes stay in the log.
    let server = env.start();
    let mut ini = env.login();
    let mut model = Model::new();
    let mut rng = Rng(13);
    random_io(&mut ini, &mut model, &mut rng, 200);
    ini.logout().unwrap();
    let out = nasdisk_ok(&["stop", "-c", c]);
    assert!(out.contains("Stopped."), "{out}");
    let log = wait_exit(server);
    assert!(log.contains("closed: the cache map was saved"), "{log}");
    assert_eq!(status_of(&env)["state"], "stopped");

    // detach: everything is written back and the volume released.
    let server = env.start();
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 200);
    ini.logout().unwrap();
    assert!(image_dirty(&env));
    let out = nasdisk_ok(&["detach", "-c", c]);
    assert!(out.contains("Detached: everything is on the NAS"), "{out}");
    let log = wait_exit(server);
    assert!(log.contains("detached: everything is on the NAS, and the volume is released"), "{log}");
    assert!(!image_dirty(&env), "{log}");
    model.verify_nas_file(&env.nas);

    // A stale status file never gets another process signalled.
    assert!(nasdisk_ok(&["stop", "-c", c]).contains("is not running"));
}

#[test]
fn logins_need_the_right_secret_and_target_name() {
    let env = Env::new("login");
    let server = env.start();
    assert!(Initiator::login(env.addr, IQN, "nasdisk", b"wrong-secret-123").is_err());
    assert!(Initiator::login(env.addr, IQN, "someone", &env.secret).is_err());
    assert!(Initiator::login(env.addr, "iqn.2026-12.local.nasdisk:other", "nasdisk", &env.secret).is_err());
    let mut ini = env.login();
    assert_eq!(ini.read(0, 8).unwrap(), vec![0u8; 8 * BLOCK]);
    ini.logout().unwrap();
    let log = server.stop();
    assert!(log.contains("CHAP authentication failed"), "{log}");
}

#[test]
fn a_second_process_cannot_use_the_same_cache_or_volume() {
    let env = Env::new("locks");
    let server = env.start();
    let mut ini = env.login();
    ini.write(8, &[0x5a; 4096]).unwrap();

    // The same configuration on another port: both files are in use.
    let other = env.dir.join("other.conf");
    Env::write_conf(&other, &env.dir, &env.nas, format!("127.0.0.1:{}", free_port()).parse().unwrap());
    let out = nasdisk(&["serve", "-c", other.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("in use by another nasdisk process"));
    // Neither may the volume be formatted or the cache replaced under it.
    let out = nasdisk(&["image-format", "-c", other.to_str().unwrap(), "--yes-destroy-data"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("in use"), "{out:?}");
    let out = nasdisk(&["cache-create", "-c", other.to_str().unwrap(), "--replace"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("in use"), "{out:?}");

    // The running server was not disturbed.
    assert_eq!(ini.read(8, 8).unwrap(), vec![0x5a; 4096]);
    ini.logout().unwrap();
    let log = server.stop();
    assert!(log.contains("closed: the cache map was saved"), "{log}");
}

/// Runs serve and expects it to refuse to start; returns its log.
fn serve_refuses(env: &Env) -> String {
    let log = env.dir.join("refused.log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_nasdisk"))
        .args(["serve", "-c", env.conf.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let t = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let text = fs::read_to_string(&log).unwrap_or_default();
            assert!(!status.success(), "serve started:\n{text}");
            return text;
        }
        if t.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            panic!("serve neither started nor refused:\n{}", fs::read_to_string(&log).unwrap_or_default());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Writes `data` at `lba` and kills serve at once, before writeback has
/// verified it, so the write log holds it.
fn write_and_kill(env: &Env, lba: u64, data: &[u8]) {
    let server = env.start();
    let mut ini = env.login();
    ini.write(lba, data).unwrap();
    drop(ini);
    server.kill();
}

#[test]
fn cache_commands_keep_unwritten_writes_and_recover_from_a_rolled_back_volume() {
    let env = Env::with_log("cache-commands", 64);
    let c = env.conf.to_str().unwrap();
    // A clean run, then a snapshot of the volume.
    let server = env.start();
    let mut ini = env.login();
    ini.write(0, &[1u8; 4096]).unwrap();
    wait_written_back(&server);
    ini.logout().unwrap();
    server.stop();
    let snapshot = fs::read(&env.nas).unwrap();
    // More writes, the last one still in the log when serve dies; then the
    // volume is rolled back to the snapshot.
    write_and_kill(&env, 0, &[2u8; 4096]);
    write_and_kill(&env, 8, &[3u8; 4096]);
    fs::write(&env.nas, &snapshot).unwrap();
    let log = serve_refuses(&env);
    assert!(log.contains("older than this cache"), "{log}");
    // The log's writes are not dropped without being told to.
    let out = nasdisk(&["cache-create", "-c", c, "--replace"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("have not reached the NAS"), "{out:?}");
    let out = nasdisk(&["cache-discard", "-c", c]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("have not reached the NAS: "), "{out:?}");
    let out = nasdisk_ok(&["cache-discard", "-c", c, "--yes"]);
    // The snapshot was taken after a clean close, so no cache held it.
    assert!(out.contains("Discarded") && !out.contains("released"), "{out}");
    // The volume is used as the snapshot left it.
    let server = env.start();
    assert!(server.log().contains("cold start"), "{}", server.log());
    let mut ini = env.login();
    assert_eq!(ini.read(0, 8).unwrap(), vec![1u8; 4096]);
    assert_eq!(ini.read(8, 8).unwrap(), vec![0u8; 4096]);
    ini.logout().unwrap();
    server.stop();

    // A cache replaced with writes in its log: only when told to, and the
    // volume is released from it.
    write_and_kill(&env, 16, &[4u8; 4096]);
    assert!(image_dirty(&env));
    let out = nasdisk(&["cache-create", "-c", c, "--replace"]);
    assert!(!out.status.success(), "{out:?}");
    let out = nasdisk_ok(&["cache-create", "-c", c, "--replace", "--discard-unwritten"]);
    assert!(out.contains("Released the NAS volume") && out.contains("NAS: 1 record(s)"), "{out}");
    assert!(!image_dirty(&env));

    // A lost cache: the volume stays tied to it until released by force.
    write_and_kill(&env, 24, &[5u8; 4096]);
    fs::remove_file(env.dir.join("cache.bin")).unwrap();
    nasdisk_ok(&["cache-create", "-c", c]);
    let log = serve_refuses(&env);
    assert!(log.contains("has not reached the NAS"), "{log}");
    let out = nasdisk(&["image-release", "-c", c]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stdout).contains("tied to cache"), "{out:?}");
    nasdisk_ok(&["image-release", "-c", c, "--force"]);
    assert!(!image_dirty(&env));
    let server = env.start();
    let mut ini = env.login();
    assert_eq!(ini.read(0, 8).unwrap(), vec![1u8; 4096]);
    ini.logout().unwrap();
    server.stop();
}

/// The signals that pause and resume a process.
#[cfg(target_os = "linux")]
const SIGSTOP_SIGCONT: (i32, i32) = (19, 18);
#[cfg(not(target_os = "linux"))]
const SIGSTOP_SIGCONT: (i32, i32) = (17, 19);

/// `nasdisk ram-target` standing in for the NAS: an iSCSI target with
/// 4 KiB blocks and CHAP, as a TrueNAS zvol, that serve logs in to with its
/// built-in initiator.
struct RamNas {
    child: Child,
    addr: SocketAddr,
    secret_file: PathBuf,
}

const NAS_IQN: &str = "iqn.2026-12.local.nasdisk:ci-nas";
const NAS_SERIAL: &str = "NASDISKCI0001";

impl RamNas {
    fn start(dir: &std::path::Path) -> RamNas {
        let addr: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
        let secret_file = dir.join("nas-chap.txt");
        fs::write(&secret_file, "nas-secret-0123\n").unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_nasdisk"))
            .args(["ram-target", "--listen", &addr.to_string(), "--size", "33M", "--block-size", "4096"])
            .args(["--serial", NAS_SERIAL, "--iqn", NAS_IQN, "--chap-user", "nas", "--chap-secret-file"])
            .arg(&secret_file)
            .stdout(Stdio::null())
            .stderr(File::create(dir.join("ram-target.log")).unwrap())
            .spawn()
            .unwrap();
        let t = Instant::now();
        while std::net::TcpStream::connect(addr).is_err() {
            assert!(t.elapsed() < Duration::from_secs(10), "ram-target did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        RamNas { child, addr, secret_file }
    }

    fn signal(&self, sig: i32) {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: signals our own child.
        unsafe { kill(self.child.id() as i32, sig) };
    }
}

impl Drop for RamNas {
    fn drop(&mut self) {
        self.signal(SIGSTOP_SIGCONT.1);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn serve_logs_in_to_the_nas_itself() {
    let env_dir = std::env::temp_dir().join(format!("nasdisk-e2e-initiator-{}", std::process::id()));
    let _ = fs::remove_dir_all(&env_dir);
    fs::create_dir_all(&env_dir).unwrap();
    let nas = RamNas::start(&env_dir);
    let addr: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let conf = env_dir.join("nasdisk.conf");
    fs::write(
        &conf,
        format!(
            "nas_serial = {}\nnas_target = {NAS_IQN}\nnas_portal = {}\nnas_chap_user = nas\nnas_chap_secret_file = {}\n\
             nas_initiator_name = iqn.2026-12.local.nasdisk.client:ci\ncache_path = {}\ncache_size = 160M\n\
             log_size = 64M\nlisten = {addr}\nallowed_pids = any\nchap_secret_file = {}\nname = e2e\n\
             stats_interval = 1\nfrontend = iscsi\n",
            NAS_SERIAL.to_lowercase(),
            nas.addr,
            nas.secret_file.display(),
            env_dir.join("cache.bin").display(),
            env_dir.join("chap.txt").display()
        ),
    )
    .unwrap();
    let c = conf.to_str().unwrap();
    nasdisk_ok(&["chap-create", "-c", c]);
    nasdisk_ok(&["cache-create", "-c", c]);
    nasdisk_ok(&["image-format", "-c", c, "--yes-destroy-data", "--label", "e2e"]);
    // bench-nas reads the volume the way serve reaches it.
    let bench = nasdisk_ok(&["bench-nas", "-c", c, "--seconds", "1", "--threads", "2", "--block", "64K"]);
    assert!(bench.contains("2 streams of sequential 64.0 KiB reads") && bench.contains(" MiB/s, "), "{bench}");
    let secret = fs::read_to_string(env_dir.join("chap.txt")).unwrap().trim().as_bytes().to_vec();
    let login = || Initiator::login(addr, IQN, "nasdisk", &secret).expect("login failed");
    let start = |n: usize| Server::start(&conf, &env_dir.join(format!("serve-{n}.log")));

    let server = start(0);
    assert!(server.log().contains("logged in to"), "{}", server.log());
    let mut ini = login();
    let mut model = Model::new();
    let mut rng = Rng(17);
    random_io(&mut ini, &mut model, &mut rng, 300);
    model.verify_all(&mut ini, "first run");

    // The NAS stops answering for 3 s: writes go on into the log, reads
    // that need the NAS wait for it.
    nas.signal(SIGSTOP_SIGCONT.0);
    let resume = {
        let pid = nas.child.id() as i32;
        std::thread::spawn(move || {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            std::thread::sleep(Duration::from_secs(3));
            // SAFETY: signals our own child.
            unsafe { kill(pid, SIGSTOP_SIGCONT.1) };
        })
    };
    random_io(&mut ini, &mut model, &mut rng, 200);
    resume.join().unwrap();
    model.verify_all(&mut ini, "after a NAS pause");

    // A crash: the next serve logs in again with the same ISID, which ends
    // any session the old one left on the NAS.
    let log = server.kill();
    drop(ini);
    let isid = |log: &str| log.split("ISID ").nth(1).map(|s| s.split(',').next().unwrap().to_string());
    let first = isid(&log).expect("no ISID in the log");
    let server = start(1);
    assert_eq!(isid(&server.log()), Some(first), "{}", server.log());
    let mut ini = login();
    model.verify_all(&mut ini, "after a kill");
    random_io(&mut ini, &mut model, &mut rng, 200);
    ini.logout().unwrap();

    // Detach writes everything back; then a cold start from an emptied
    // cache reads it all from the NAS.
    let out = nasdisk_ok(&["detach", "-c", c]);
    assert!(out.contains("Detached"), "{out}");
    wait_exit(server);
    nasdisk_ok(&["cache-discard", "-c", c, "--yes"]);
    let server = start(2);
    let mut ini = login();
    model.verify_all(&mut ini, "cold, from the NAS");
    ini.logout().unwrap();
    let log = server.stop();
    assert!(log.contains("closed: the cache map was saved"), "{log}");
    drop(nas);
    let _ = fs::remove_dir_all(&env_dir);
}
