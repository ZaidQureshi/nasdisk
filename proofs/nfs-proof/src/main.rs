//! Phase 0 proof for the macOS frontend.
//!
//! Serves one raw disk image over NFSv3 on 127.0.0.1 or on a Unix socket, so
//! that macOS can mount it with its own NFS client and attach the file with
//! its own disk image tool. It counts every write by its stability and every
//! COMMIT, so the proof can see which flushes reach the server.
//!
//! ```text
//! nfs-proof serve --store PATH --size BYTES [--tcp 127.0.0.1:PORT] [--unix PATH]
//!                 [--control PATH] [--log PATH] [--volatile-unstable yes]
//!                 [--name disk.img] [--workers N] [--verifier N]
//! nfs-proof ctl --control PATH stats | jukebox SECS | delay MS | flushlog
//! nfs-proof fsync-test --dir DIR --control PATH [--mb N]
//! nfs-proof handle            # the root file handle, for mount_nfs -o fh=
//! ```
//!
//! `--volatile-unstable yes` keeps unstable writes in memory until COMMIT,
//! so a killed server loses them, as a real crash would. The client must
//! then send them again: that is what the restart step checks.

mod server;
mod xdr;

use server::{Config, Server};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

const HANDLE_KEY: [u8; 8] = *b"NASDISK0";

struct Args {
    cmd: String,
    opts: HashMap<String, String>,
    rest: Vec<String>,
}

impl Args {
    fn parse() -> Result<Args, String> {
        let mut it = std::env::args().skip(1);
        let cmd = it.next().ok_or("missing command: serve, ctl, fsync-test or handle")?;
        let mut opts = HashMap::new();
        let mut rest = Vec::new();
        while let Some(k) = it.next() {
            match k.strip_prefix("--") {
                Some(key) => {
                    let v = it.next().ok_or(format!("--{key} needs a value"))?;
                    opts.insert(key.to_string(), v);
                }
                None => rest.push(k),
            }
        }
        Ok(Args { cmd, opts, rest })
    }

    fn str(&self, k: &str) -> Result<&str, String> {
        self.opts.get(k).map(|s| s.as_str()).ok_or(format!("missing --{k}"))
    }
}

fn parse_size(s: &str) -> Option<u64> {
    let (n, mul) = match s.chars().last()? {
        'K' | 'k' => (&s[..s.len() - 1], 1u64 << 10),
        'M' | 'm' => (&s[..s.len() - 1], 1 << 20),
        'G' | 'g' => (&s[..s.len() - 1], 1 << 30),
        _ => (s, 1),
    };
    n.parse::<u64>().ok()?.checked_mul(mul)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn serve(a: &Args) -> Result<(), String> {
    let size = parse_size(a.str("size")?).ok_or("--size: not a number")?;
    let store = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(a.str("store")?)
        .map_err(|e| format!("store: {e}"))?;
    if store.metadata().map_err(|e| e.to_string())?.len() < size {
        store.set_len(size).map_err(|e| format!("store: {e}"))?;
    }
    let log = match a.opts.get("log") {
        Some(p) => Some(OpenOptions::new().create(true).append(true).open(p).map_err(|e| format!("log: {e}"))?),
        None => None,
    };
    let tcp = match a.opts.get("tcp") {
        Some(addr) => Some(TcpListener::bind(addr).map_err(|e| format!("tcp {addr}: {e}"))?),
        None => None,
    };
    let tcp_port = tcp.as_ref().and_then(|l| l.local_addr().ok()).map(|a| a.port()).unwrap_or(0);
    let unix = match a.opts.get("unix") {
        Some(path) => {
            let _ = std::fs::remove_file(path);
            let l = UnixListener::bind(path).map_err(|e| format!("unix {path}: {e}"))?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
            Some(l)
        }
        None => None,
    };
    if tcp.is_none() && unix.is_none() {
        return Err("give --tcp ADDR:PORT, --unix PATH or both".into());
    }
    let workers: usize = a.opts.get("workers").and_then(|w| w.parse().ok()).unwrap_or(8);
    let srv = Arc::new(
        Server::new(Config {
            store,
            size,
            name: a.opts.get("name").cloned().unwrap_or_else(|| "disk.img".into()),
            volatile_unstable: a.opts.get("volatile-unstable").is_some_and(|v| v == "yes"),
            handle_key: HANDLE_KEY,
            log,
            tcp_port,
            verifier: match a.opts.get("verifier") {
                Some(v) => Some(v.parse().map_err(|_| "--verifier needs a number".to_string())?),
                None => None,
            },
        })
        .map_err(|e| e.to_string())?,
    );

    if let Some(path) = a.opts.get("control") {
        let _ = std::fs::remove_file(path);
        let l = UnixListener::bind(path).map_err(|e| format!("control {path}: {e}"))?;
        let srv = srv.clone();
        thread::spawn(move || {
            for s in l.incoming().flatten() {
                let _ = control(&srv, s);
            }
        });
    }
    let mut threads = Vec::new();
    if let Some(l) = tcp {
        let srv = srv.clone();
        threads.push(thread::spawn(move || {
            for s in l.incoming().flatten() {
                let _ = s.set_nodelay(true);
                let (srv, rd) = (srv.clone(), s.try_clone());
                if let Ok(rd) = rd {
                    thread::spawn(move || srv.connection(Box::new(rd), Box::new(s), workers));
                }
            }
        }));
    }
    if let Some(l) = unix {
        let srv = srv.clone();
        threads.push(thread::spawn(move || {
            for s in l.incoming().flatten() {
                let (srv, rd) = (srv.clone(), s.try_clone());
                if let Ok(rd) = rd {
                    thread::spawn(move || srv.connection(Box::new(rd), Box::new(s), workers));
                }
            }
        }));
    }
    println!(
        "serving size={size} tcp_port={tcp_port} unix={} root_handle={} verifier={}",
        a.opts.get("unix").map(|s| s.as_str()).unwrap_or("-"),
        hex(&srv.handle(1)),
        u64::from_be_bytes(srv.verifier)
    );
    let _ = io::stdout().flush();
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}

fn control(srv: &Server, s: UnixStream) -> io::Result<()> {
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line)?;
    let words: Vec<&str> = line.split_whitespace().collect();
    let reply = match words.as_slice() {
        ["stats"] => srv.render_stats(),
        ["jukebox", secs] => {
            srv.set_jukebox(secs.parse().unwrap_or(0));
            "ok\n".into()
        }
        ["delay", ms] => {
            srv.set_delay_ms(ms.parse().unwrap_or(0));
            "ok\n".into()
        }
        ["flushlog"] => {
            srv.flush_log();
            "ok\n".into()
        }
        _ => "unknown command\n".into(),
    };
    (&s).write_all(reply.as_bytes())
}

fn ctl_request(path: &str, cmd: &str) -> io::Result<String> {
    let mut s = UnixStream::connect(path)?;
    s.write_all(format!("{cmd}\n").as_bytes())?;
    s.shutdown(std::net::Shutdown::Write)?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    Ok(out)
}

fn ctl_stats(path: &str) -> io::Result<HashMap<String, u64>> {
    Ok(ctl_request(path, "stats")?
        .lines()
        .filter_map(|l| l.split_once('=').and_then(|(k, v)| Some((k.to_string(), v.parse().ok()?))))
        .collect())
}

/// Writes a file on the volume, then asks for durability one way or
/// another, and reports what reached the server before the call returned.
fn fsync_test(a: &Args) -> Result<(), String> {
    let dir = Path::new(a.str("dir")?);
    let ctl = a.str("control")?;
    let mb: usize = a.opts.get("mb").and_then(|m| m.parse().ok()).unwrap_or(16);
    let mut data = vec![0u8; mb << 20];
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15 ^ Instant::now().elapsed().as_nanos() as u64;
    for chunk in data.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        chunk.copy_from_slice(&x.to_le_bytes()[..chunk.len()]);
    }
    for method in methods() {
        let path = dir.join(format!("fsync-test-{method}.dat"));
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        f.write_all(&data).map_err(|e| e.to_string())?;
        let s0 = ctl_stats(ctl).map_err(|e| format!("control: {e}"))?;
        let t0 = Instant::now();
        let result = durability_call(&f, method);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let s1 = ctl_stats(ctl).map_err(|e| format!("control: {e}"))?;
        let d = |k: &str| s1.get(k).copied().unwrap_or(0) as i64 - s0.get(k).copied().unwrap_or(0) as i64;
        println!(
            "method={method} result={} call_ms={ms:.1} commits=+{} unstable_bytes=+{} stable_bytes=+{} \
             writes=+{} written_mib={mb}",
            match &result {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("error:{e}"),
            },
            d("nfs_COMMIT"),
            d("write_unstable_bytes"),
            d("write_stable_bytes"),
            d("nfs_WRITE"),
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn methods() -> &'static [&'static str] {
    &["none", "fsync", "F_FULLFSYNC", "F_BARRIERFSYNC"]
}

#[cfg(not(target_os = "macos"))]
fn methods() -> &'static [&'static str] {
    &["none", "fsync"]
}

fn durability_call(f: &std::fs::File, method: &str) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn fsync(fd: i32) -> i32;
        #[cfg(target_os = "macos")]
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    let fd = f.as_raw_fd();
    // SAFETY: plain system calls on a descriptor we own.
    let r = unsafe {
        match method {
            "none" => 0,
            "fsync" => fsync(fd),
            #[cfg(target_os = "macos")]
            "F_FULLFSYNC" => fcntl(fd, 51),
            #[cfg(target_os = "macos")]
            "F_BARRIERFSYNC" => fcntl(fd, 85),
            _ => return Err(io::Error::new(io::ErrorKind::Unsupported, method.to_string())),
        }
    };
    if r == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn run(a: &Args) -> Result<(), String> {
    match a.cmd.as_str() {
        "serve" => serve(a),
        "ctl" => {
            let cmd = a.rest.join(" ");
            if cmd.is_empty() {
                return Err("ctl needs a command: stats, jukebox SECS, delay MS or flushlog".into());
            }
            print!("{}", ctl_request(a.str("control")?, &cmd).map_err(|e| format!("control: {e}"))?);
            Ok(())
        }
        "fsync-test" => fsync_test(a),
        "handle" => {
            let mut h = [0u8; 16];
            h[..8].copy_from_slice(&HANDLE_KEY);
            h[15] = 1;
            println!("{}", hex(&h));
            Ok(())
        }
        other => Err(format!("unknown command {other}")),
    }
}

fn main() {
    if let Err(e) = Args::parse().and_then(|a| run(&a)) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
