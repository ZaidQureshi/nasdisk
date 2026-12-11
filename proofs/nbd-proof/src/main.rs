//! Phase 0 proof for the Linux frontend.
//!
//! Attaches a disk through the kernel's own NBD driver over generic netlink
//! and serves it from a file over Unix socket pairs, so nothing listens on
//! any port. The same program re-attaches to the device after it was killed,
//! which is how a crashed nasdisk service would take its drive back without
//! an unmount.
//!
//! ```text
//! nbd-proof attach   --store PATH --size BYTES --backend ID [--conns N]
//!                    [--dead-timeout SECS] [--timeout SECS] [--index N]
//!                    [--block BYTES] [--stats PATH] [--stall-file PATH]
//! nbd-proof reattach --store PATH --index N --backend ID [--conns N]
//!                    [--stats PATH] [--stall-file PATH]
//! nbd-proof detach   --index N
//! ```
//!
//! `--stall-file`: while that file exists, every request waits before it is
//! served, as nasdisk would hold requests while the NAS is away.
//! `--stats`: counters are written there twice a second.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// NBD request and reply framing (include/uapi/linux/nbd.h).
mod proto {
    pub const REQUEST_MAGIC: u32 = 0x2560_9513;
    pub const REPLY_MAGIC: u32 = 0x6744_6698;
    pub const REQUEST_LEN: usize = 28;
    pub const REPLY_LEN: usize = 16;

    pub const CMD_READ: u32 = 0;
    pub const CMD_WRITE: u32 = 1;
    pub const CMD_DISC: u32 = 2;
    pub const CMD_FLUSH: u32 = 3;
    pub const CMD_TRIM: u32 = 4;
    pub const CMD_FLAG_FUA: u32 = 1 << 16;

    pub const FLAG_HAS_FLAGS: u64 = 1 << 0;
    pub const FLAG_SEND_FLUSH: u64 = 1 << 2;
    pub const FLAG_SEND_FUA: u64 = 1 << 3;
    pub const FLAG_SEND_TRIM: u64 = 1 << 5;
    pub const FLAG_CAN_MULTI_CONN: u64 = 1 << 8;

    pub const EIO: u32 = 5;
    pub const EINVAL: u32 = 22;

    pub fn reply_header(cookie: &[u8], error: u32) -> [u8; REPLY_LEN] {
        let mut r = [0u8; REPLY_LEN];
        r[0..4].copy_from_slice(&REPLY_MAGIC.to_be_bytes());
        r[4..8].copy_from_slice(&error.to_be_bytes());
        r[8..16].copy_from_slice(cookie);
        r
    }
}

/// Generic netlink, just enough for the "nbd" family.
#[cfg(target_os = "linux")]
mod genl {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    const AF_NETLINK: i32 = 16;
    const SOCK_RAW: i32 = 3;
    const SOCK_CLOEXEC: i32 = 0o2_000_000;
    const NETLINK_GENERIC: i32 = 16;
    const NLM_F_REQUEST: u16 = 0x01;
    const NLM_F_ACK: u16 = 0x04;
    const NLMSG_ERROR: u16 = 2;
    const NLMSG_DONE: u16 = 3;
    const GENL_ID_CTRL: u16 = 16;
    const CTRL_CMD_GETFAMILY: u8 = 3;
    const CTRL_ATTR_FAMILY_ID: u16 = 1;
    const CTRL_ATTR_FAMILY_NAME: u16 = 2;
    const NLA_F_NESTED: u16 = 1 << 15;
    const NLA_F_NET_BYTEORDER: u16 = 1 << 14;

    #[repr(C)]
    struct SockaddrNl {
        nl_family: u16,
        nl_pad: u16,
        nl_pid: u32,
        nl_groups: u32,
    }

    extern "C" {
        fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
        fn bind(fd: i32, addr: *const SockaddrNl, len: u32) -> i32;
        fn send(fd: i32, buf: *const u8, len: usize, flags: i32) -> isize;
        fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize;
    }

    /// One generic netlink request: headers, then attributes.
    pub struct Msg {
        buf: Vec<u8>,
    }

    impl Msg {
        pub fn new(family: u16, cmd: u8, version: u8) -> Msg {
            let mut buf = Vec::with_capacity(256);
            buf.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_len, set when sent
            buf.extend_from_slice(&family.to_ne_bytes());
            buf.extend_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
            buf.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_seq, set when sent
            buf.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_pid: the kernel fills it
            buf.extend_from_slice(&[cmd, version, 0, 0]);
            Msg { buf }
        }

        pub fn put(&mut self, ty: u16, data: &[u8]) -> &mut Msg {
            self.buf.extend_from_slice(&((4 + data.len()) as u16).to_ne_bytes());
            self.buf.extend_from_slice(&ty.to_ne_bytes());
            self.buf.extend_from_slice(data);
            while self.buf.len() % 4 != 0 {
                self.buf.push(0);
            }
            self
        }

        pub fn put_u32(&mut self, ty: u16, v: u32) -> &mut Msg {
            self.put(ty, &v.to_ne_bytes())
        }

        pub fn put_u64(&mut self, ty: u16, v: u64) -> &mut Msg {
            self.put(ty, &v.to_ne_bytes())
        }

        pub fn put_str(&mut self, ty: u16, s: &str) -> &mut Msg {
            let mut d = s.as_bytes().to_vec();
            d.push(0);
            self.put(ty, &d)
        }

        /// Starts a nested attribute; pass the result to `end_nest`.
        pub fn begin_nest(&mut self, ty: u16) -> usize {
            let at = self.buf.len();
            self.buf.extend_from_slice(&0u16.to_ne_bytes());
            self.buf.extend_from_slice(&(ty | NLA_F_NESTED).to_ne_bytes());
            at
        }

        pub fn end_nest(&mut self, at: usize) {
            let len = (self.buf.len() - at) as u16;
            self.buf[at..at + 2].copy_from_slice(&len.to_ne_bytes());
        }

        #[cfg(test)]
        pub fn bytes(&self) -> &[u8] {
            &self.buf
        }
    }

    pub type Attrs = Vec<(u16, Vec<u8>)>;

    pub fn parse_attrs(mut b: &[u8]) -> Attrs {
        let mut out = Vec::new();
        while b.len() >= 4 {
            let len = u16::from_ne_bytes([b[0], b[1]]) as usize;
            let ty = u16::from_ne_bytes([b[2], b[3]]) & !(NLA_F_NESTED | NLA_F_NET_BYTEORDER);
            if len < 4 || len > b.len() {
                break;
            }
            out.push((ty, b[4..len].to_vec()));
            let next = (len + 3) & !3;
            if next >= b.len() {
                break;
            }
            b = &b[next..];
        }
        out
    }

    pub struct Socket {
        fd: OwnedFd,
        seq: u32,
    }

    impl Socket {
        pub fn open() -> io::Result<Socket> {
            // SAFETY: plain socket(2); the result is checked before use.
            let fd = unsafe { socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_GENERIC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fd is a new descriptor that nothing else owns.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let sa = SockaddrNl { nl_family: AF_NETLINK as u16, nl_pad: 0, nl_pid: 0, nl_groups: 0 };
            // SAFETY: sa is a valid sockaddr_nl for the call's duration.
            if unsafe { bind(fd.as_raw_fd(), &sa, std::mem::size_of::<SockaddrNl>() as u32) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Socket { fd, seq: 0 })
        }

        /// Sends `msg` and returns the attributes of each reply message that
        /// came before the kernel's acknowledgement.
        pub fn request(&mut self, mut msg: Msg) -> io::Result<Vec<Attrs>> {
            self.seq = self.seq.wrapping_add(1);
            let seq = self.seq;
            let len = msg.buf.len() as u32;
            msg.buf[0..4].copy_from_slice(&len.to_ne_bytes());
            msg.buf[8..12].copy_from_slice(&seq.to_ne_bytes());
            // SAFETY: the buffer is valid for its length.
            let n = unsafe { send(self.fd.as_raw_fd(), msg.buf.as_ptr(), msg.buf.len(), 0) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut replies = Vec::new();
            let mut buf = vec![0u8; 65536];
            loop {
                // SAFETY: the buffer is valid for its length.
                let n = unsafe { recv(self.fd.as_raw_fd(), buf.as_mut_ptr(), buf.len(), 0) };
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
                let n = n as usize;
                let mut off = 0;
                while off + 16 <= n {
                    let mlen = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
                    let mtype = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().unwrap());
                    let mseq = u32::from_ne_bytes(buf[off + 8..off + 12].try_into().unwrap());
                    if mlen < 16 || off + mlen > n {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad netlink message"));
                    }
                    if mseq == seq {
                        match mtype {
                            NLMSG_ERROR => {
                                let err = i32::from_ne_bytes(buf[off + 16..off + 20].try_into().unwrap());
                                return if err == 0 { Ok(replies) } else { Err(io::Error::from_raw_os_error(-err)) };
                            }
                            NLMSG_DONE => return Ok(replies),
                            _ if mlen >= 20 => replies.push(parse_attrs(&buf[off + 20..off + mlen])),
                            _ => {}
                        }
                    }
                    off += (mlen + 3) & !3;
                }
            }
        }

        /// Resolves a generic netlink family by name. The kernel loads the
        /// module that provides it when it can.
        pub fn family(&mut self, name: &str) -> io::Result<u16> {
            let mut m = Msg::new(GENL_ID_CTRL, CTRL_CMD_GETFAMILY, 1);
            m.put_str(CTRL_ATTR_FAMILY_NAME, name);
            for attrs in self.request(m)? {
                for (ty, data) in attrs {
                    if ty == CTRL_ATTR_FAMILY_ID && data.len() >= 2 {
                        return Ok(u16::from_ne_bytes([data[0], data[1]]));
                    }
                }
            }
            Err(io::Error::new(io::ErrorKind::NotFound, format!("no generic netlink family {name}")))
        }
    }
}

/// The NBD netlink commands (include/uapi/linux/nbd-netlink.h).
#[cfg(target_os = "linux")]
mod nbdnl {
    use super::genl::{Msg, Socket};
    use std::io;
    use std::os::fd::RawFd;

    const VERSION: u8 = 1;
    const CMD_CONNECT: u8 = 1;
    const CMD_DISCONNECT: u8 = 2;
    const CMD_RECONFIGURE: u8 = 3;
    const ATTR_INDEX: u16 = 1;
    const ATTR_SIZE_BYTES: u16 = 2;
    const ATTR_BLOCK_SIZE_BYTES: u16 = 3;
    const ATTR_TIMEOUT: u16 = 4;
    const ATTR_SERVER_FLAGS: u16 = 5;
    const ATTR_CLIENT_FLAGS: u16 = 6;
    const ATTR_SOCKETS: u16 = 7;
    const ATTR_DEAD_CONN_TIMEOUT: u16 = 8;
    const ATTR_BACKEND_IDENTIFIER: u16 = 10;
    const SOCK_ITEM: u16 = 1;
    const SOCK_FD: u16 = 1;

    pub struct Connect<'a> {
        pub index: Option<u32>,
        pub size: u64,
        pub block: u64,
        pub timeout: u64,
        pub dead_timeout: u64,
        pub server_flags: u64,
        pub backend: &'a str,
        pub fds: &'a [RawFd],
    }

    fn open() -> io::Result<(Socket, u16)> {
        let mut s = Socket::open()?;
        let family = s.family("nbd").map_err(|e| {
            if e.raw_os_error() == Some(2) || e.kind() == io::ErrorKind::NotFound {
                io::Error::new(io::ErrorKind::NotFound, "the kernel has no nbd driver loaded (try: modprobe nbd)")
            } else {
                e
            }
        })?;
        Ok((s, family))
    }

    fn put_sockets(m: &mut Msg, fds: &[RawFd]) {
        let socks = m.begin_nest(ATTR_SOCKETS);
        for &fd in fds {
            let item = m.begin_nest(SOCK_ITEM);
            m.put_u32(SOCK_FD, fd as u32);
            m.end_nest(item);
        }
        m.end_nest(socks);
    }

    pub fn connect_msg(family: u16, c: &Connect) -> Msg {
        let mut m = Msg::new(family, CMD_CONNECT, VERSION);
        if let Some(i) = c.index {
            m.put_u32(ATTR_INDEX, i);
        }
        m.put_u64(ATTR_SIZE_BYTES, c.size)
            .put_u64(ATTR_BLOCK_SIZE_BYTES, c.block)
            .put_u64(ATTR_TIMEOUT, c.timeout)
            .put_u64(ATTR_DEAD_CONN_TIMEOUT, c.dead_timeout)
            .put_u64(ATTR_SERVER_FLAGS, c.server_flags)
            .put_u64(ATTR_CLIENT_FLAGS, 0)
            .put_str(ATTR_BACKEND_IDENTIFIER, c.backend);
        put_sockets(&mut m, c.fds);
        m
    }

    /// Returns the index of the device the kernel bound.
    pub fn connect(c: &Connect) -> io::Result<u32> {
        let (mut s, family) = open()?;
        for attrs in s.request(connect_msg(family, c))? {
            for (ty, data) in attrs {
                if ty == ATTR_INDEX && data.len() >= 4 {
                    return Ok(u32::from_ne_bytes(data[0..4].try_into().unwrap()));
                }
            }
        }
        Err(io::Error::new(io::ErrorKind::InvalidData, "the kernel did not say which device it bound"))
    }

    /// Hands new sockets to a device whose connections are dead.
    pub fn reconfigure(index: u32, backend: &str, fds: &[RawFd]) -> io::Result<()> {
        let (mut s, family) = open()?;
        let mut m = Msg::new(family, CMD_RECONFIGURE, VERSION);
        m.put_u32(ATTR_INDEX, index).put_str(ATTR_BACKEND_IDENTIFIER, backend);
        put_sockets(&mut m, fds);
        s.request(m).map(|_| ())
    }

    pub fn disconnect(index: u32) -> io::Result<()> {
        let (mut s, family) = open()?;
        let mut m = Msg::new(family, CMD_DISCONNECT, VERSION);
        m.put_u32(ATTR_INDEX, index);
        s.request(m).map(|_| ())
    }
}

#[derive(Default)]
struct Stats {
    requests: AtomicU64,
    reads: AtomicU64,
    read_bytes: AtomicU64,
    writes: AtomicU64,
    write_bytes: AtomicU64,
    fua_writes: AtomicU64,
    flushes: AtomicU64,
    trims: AtomicU64,
    trim_bytes: AtomicU64,
    errors: AtomicU64,
    stalled_requests: AtomicU64,
    stall_ms: AtomicU64,
}

impl Stats {
    fn render(&self) -> String {
        let f = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "requests={}\nreads={}\nread_bytes={}\nwrites={}\nwrite_bytes={}\nfua_writes={}\nflushes={}\n\
             trims={}\ntrim_bytes={}\nerrors={}\nstalled_requests={}\nstall_ms={}\n",
            f(&self.requests),
            f(&self.reads),
            f(&self.read_bytes),
            f(&self.writes),
            f(&self.write_bytes),
            f(&self.fua_writes),
            f(&self.flushes),
            f(&self.trims),
            f(&self.trim_bytes),
            f(&self.errors),
            f(&self.stalled_requests),
            f(&self.stall_ms),
        )
    }
}

/// The served disk: a file, so that its contents outlive this process.
struct Store {
    file: File,
    size: u64,
}

impl Store {
    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            extern "C" {
                fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
            }
            const FALLOC_FL_KEEP_SIZE: i32 = 1;
            const FALLOC_FL_PUNCH_HOLE: i32 = 2;
            // SAFETY: plain fallocate(2) on a descriptor we own.
            let r = unsafe {
                fallocate(
                    self.file.as_raw_fd(),
                    FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
                    off as i64,
                    len as i64,
                )
            };
            if r == 0 {
                return Ok(());
            }
        }
        // No hole punching: write zeros instead.
        let zeros = vec![0u8; 1 << 20];
        let mut done = 0;
        while done < len {
            let n = (len - done).min(zeros.len() as u64) as usize;
            self.file.write_all_at(&zeros[..n], off + done)?;
            done += n as u64;
        }
        Ok(())
    }
}

struct Serve {
    store: Arc<Store>,
    stats: Arc<Stats>,
    stall_file: Option<PathBuf>,
}

impl Serve {
    fn wait_while_stalled(&self) {
        let Some(path) = &self.stall_file else { return };
        if !path.exists() {
            return;
        }
        let start = Instant::now();
        self.stats.stalled_requests.fetch_add(1, Ordering::Relaxed);
        while path.exists() {
            thread::sleep(Duration::from_millis(20));
        }
        self.stats.stall_ms.fetch_add(start.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// Serves one connection until the kernel closes it or sends DISC.
    fn connection(&self, sock: UnixStream) -> io::Result<()> {
        let mut rd = BufReader::with_capacity(1 << 20, sock.try_clone()?);
        let mut wr = sock;
        let mut hdr = [0u8; proto::REQUEST_LEN];
        let mut buf: Vec<u8> = Vec::new();
        loop {
            match rd.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(e),
            }
            let magic = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
            if magic != proto::REQUEST_MAGIC {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("bad request magic {magic:#x}")));
            }
            let ty = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
            let cookie: [u8; 8] = hdr[8..16].try_into().unwrap();
            let from = u64::from_be_bytes(hdr[16..24].try_into().unwrap());
            let len = u32::from_be_bytes(hdr[24..28].try_into().unwrap()) as u64;
            let cmd = ty & 0xffff;
            self.stats.requests.fetch_add(1, Ordering::Relaxed);

            // A write's data follows its header; take it off the socket first.
            if cmd == proto::CMD_WRITE {
                buf.resize(len as usize, 0);
                rd.read_exact(&mut buf)?;
            }
            self.wait_while_stalled();

            let in_range = from.checked_add(len).is_some_and(|end| end <= self.store.size);
            let result: io::Result<()> = match cmd {
                proto::CMD_READ if in_range => {
                    buf.resize(proto::REPLY_LEN + len as usize, 0);
                    match self.store.file.read_exact_at(&mut buf[proto::REPLY_LEN..], from) {
                        Ok(()) => {
                            buf[..proto::REPLY_LEN].copy_from_slice(&proto::reply_header(&cookie, 0));
                            wr.write_all(&buf)?;
                            self.stats.reads.fetch_add(1, Ordering::Relaxed);
                            self.stats.read_bytes.fetch_add(len, Ordering::Relaxed);
                            continue;
                        }
                        Err(e) => Err(e),
                    }
                }
                proto::CMD_WRITE if in_range => {
                    let r = self.store.file.write_all_at(&buf, from).and_then(|()| {
                        if ty & proto::CMD_FLAG_FUA != 0 {
                            self.stats.fua_writes.fetch_add(1, Ordering::Relaxed);
                            self.store.file.sync_data()
                        } else {
                            Ok(())
                        }
                    });
                    if r.is_ok() {
                        self.stats.writes.fetch_add(1, Ordering::Relaxed);
                        self.stats.write_bytes.fetch_add(len, Ordering::Relaxed);
                    }
                    r
                }
                proto::CMD_FLUSH => {
                    self.stats.flushes.fetch_add(1, Ordering::Relaxed);
                    self.store.file.sync_data()
                }
                proto::CMD_TRIM if in_range => {
                    self.stats.trims.fetch_add(1, Ordering::Relaxed);
                    self.stats.trim_bytes.fetch_add(len, Ordering::Relaxed);
                    self.store.trim(from, len)
                }
                proto::CMD_DISC => return Ok(()),
                _ => {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    wr.write_all(&proto::reply_header(&cookie, proto::EINVAL))?;
                    continue;
                }
            };
            let error = match result {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("request {cmd} at {from}+{len} failed: {e}");
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    proto::EIO
                }
            };
            wr.write_all(&proto::reply_header(&cookie, error))?;
        }
    }
}

struct Args {
    cmd: String,
    opts: HashMap<String, String>,
}

impl Args {
    fn parse() -> Result<Args, String> {
        let mut it = std::env::args().skip(1);
        let cmd = it.next().ok_or("missing command: attach, reattach or detach")?;
        let mut opts = HashMap::new();
        while let Some(k) = it.next() {
            let key = k.strip_prefix("--").ok_or(format!("unexpected argument {k}"))?.to_string();
            let v = it.next().ok_or(format!("--{key} needs a value"))?;
            opts.insert(key, v);
        }
        Ok(Args { cmd, opts })
    }

    fn str(&self, k: &str) -> Result<&str, String> {
        self.opts.get(k).map(|s| s.as_str()).ok_or(format!("missing --{k}"))
    }

    fn num(&self, k: &str, default: Option<u64>) -> Result<u64, String> {
        match self.opts.get(k) {
            Some(v) => parse_size(v).ok_or(format!("--{k}: not a number: {v}")),
            None => default.ok_or(format!("missing --{k}")),
        }
    }
}

/// A number with an optional K, M, G or T suffix (powers of 1024).
fn parse_size(s: &str) -> Option<u64> {
    let (n, mul) = match s.chars().last()? {
        'K' | 'k' => (&s[..s.len() - 1], 1u64 << 10),
        'M' | 'm' => (&s[..s.len() - 1], 1 << 20),
        'G' | 'g' => (&s[..s.len() - 1], 1 << 30),
        'T' | 't' => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    n.parse::<u64>().ok()?.checked_mul(mul)
}

fn open_store(path: &str, size: Option<u64>) -> io::Result<Store> {
    let file = OpenOptions::new().read(true).write(true).create(size.is_some()).truncate(false).open(path)?;
    let len = file.metadata()?.len();
    let size = match size {
        Some(s) => {
            if len < s {
                file.set_len(s)?;
            }
            s
        }
        None => len,
    };
    if size == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the store is empty; give --size"));
    }
    Ok(Store { file, size })
}

fn stats_writer(path: PathBuf, stats: Arc<Stats>, done: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    thread::spawn(move || loop {
        let finished = done.load(Ordering::Relaxed);
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, stats.render()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
        if finished {
            return;
        }
        thread::sleep(Duration::from_millis(500));
    })
}

/// Serves the server ends until every connection is closed.
fn serve(store: Store, servers: Vec<UnixStream>, a: &Args) -> io::Result<()> {
    let stats = Arc::new(Stats::default());
    let done = Arc::new(AtomicBool::new(false));
    let writer = a.opts.get("stats").map(|p| stats_writer(PathBuf::from(p), stats.clone(), done.clone()));
    let serve =
        Arc::new(Serve { store: Arc::new(store), stats: stats.clone(), stall_file: a.opts.get("stall-file").map(PathBuf::from) });
    let threads: Vec<_> = servers
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            let serve = serve.clone();
            thread::spawn(move || {
                if let Err(e) = serve.connection(s) {
                    eprintln!("connection {i}: {e}");
                }
            })
        })
        .collect();
    for t in threads {
        let _ = t.join();
    }
    done.store(true, Ordering::Relaxed);
    if let Some(w) = writer {
        let _ = w.join();
    }
    println!("all connections closed");
    print!("{}", stats.render());
    Ok(())
}

fn socket_pairs(n: u64) -> io::Result<(Vec<UnixStream>, Vec<UnixStream>)> {
    let mut kernel = Vec::new();
    let mut server = Vec::new();
    for _ in 0..n.max(1) {
        let (k, s) = UnixStream::pair()?;
        kernel.push(k);
        server.push(s);
    }
    Ok((kernel, server))
}

#[cfg(target_os = "linux")]
fn run(a: &Args) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    fn e(what: &'static str) -> impl Fn(io::Error) -> String {
        move |err| format!("{what}: {err}")
    }
    match a.cmd.as_str() {
        "attach" => {
            let size = a.num("size", None)?;
            let conns = a.num("conns", Some(1))?;
            let store = open_store(a.str("store")?, Some(size)).map_err(e("store"))?;
            let (kernel, servers) = socket_pairs(conns).map_err(e("socketpair"))?;
            let fds: Vec<_> = kernel.iter().map(|s| s.as_raw_fd()).collect();
            let mut flags = proto::FLAG_HAS_FLAGS | proto::FLAG_SEND_FLUSH | proto::FLAG_SEND_FUA | proto::FLAG_SEND_TRIM;
            if conns > 1 {
                flags |= proto::FLAG_CAN_MULTI_CONN;
            }
            let index = nbdnl::connect(&nbdnl::Connect {
                index: a.opts.get("index").map(|v| v.parse().map_err(|_| "--index: not a number")).transpose()?,
                size,
                block: a.num("block", Some(512))?,
                timeout: a.num("timeout", Some(0))?,
                dead_timeout: a.num("dead-timeout", Some(120))?,
                server_flags: flags,
                backend: a.str("backend")?,
                fds: &fds,
            })
            .map_err(e("NBD connect"))?;
            drop(kernel); // the kernel holds its own references now
            println!("attached index={index} device=/dev/nbd{index} conns={}", fds.len());
            let _ = io::stdout().flush();
            serve(store, servers, a).map_err(e("serve"))
        }
        "reattach" => {
            let index: u32 = a.str("index")?.parse().map_err(|_| "--index: not a number")?;
            let store = open_store(a.str("store")?, None).map_err(e("store"))?;
            let (kernel, servers) = socket_pairs(a.num("conns", Some(1))?).map_err(e("socketpair"))?;
            let fds: Vec<_> = kernel.iter().map(|s| s.as_raw_fd()).collect();
            nbdnl::reconfigure(index, a.str("backend")?, &fds).map_err(e("NBD reconfigure"))?;
            drop(kernel);
            println!("reattached index={index} device=/dev/nbd{index} conns={}", fds.len());
            let _ = io::stdout().flush();
            serve(store, servers, a).map_err(e("serve"))
        }
        "family" => {
            // Diagnostic: resolve a generic netlink family, such as nlctrl or nbd.
            let mut s = genl::Socket::open().map_err(e("netlink socket"))?;
            let name = a.str("name")?;
            let id = s.family(name).map_err(e("resolve family"))?;
            println!("family {name} id={id}");
            Ok(())
        }
        "detach" => {
            let index: u32 = a.str("index")?.parse().map_err(|_| "--index: not a number")?;
            nbdnl::disconnect(index).map_err(e("NBD disconnect"))?;
            println!("detached index={index}");
            Ok(())
        }
        other => Err(format!("unknown command {other}")),
    }
}

#[cfg(not(target_os = "linux"))]
fn run(_: &Args) -> Result<(), String> {
    Err("nbd-proof runs on Linux only".into())
}

fn main() {
    let result = Args::parse().and_then(|a| run(&a));
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(cmd: u32, cookie: u64, from: u64, len: u32) -> [u8; proto::REQUEST_LEN] {
        let mut r = [0u8; proto::REQUEST_LEN];
        r[0..4].copy_from_slice(&proto::REQUEST_MAGIC.to_be_bytes());
        r[4..8].copy_from_slice(&cmd.to_be_bytes());
        r[8..16].copy_from_slice(&cookie.to_be_bytes());
        r[16..24].copy_from_slice(&from.to_be_bytes());
        r[24..28].copy_from_slice(&len.to_be_bytes());
        r
    }

    fn reply(s: &mut UnixStream) -> (u32, u64) {
        let mut r = [0u8; proto::REPLY_LEN];
        s.read_exact(&mut r).unwrap();
        assert_eq!(u32::from_be_bytes(r[0..4].try_into().unwrap()), proto::REPLY_MAGIC);
        (u32::from_be_bytes(r[4..8].try_into().unwrap()), u64::from_be_bytes(r[8..16].try_into().unwrap()))
    }

    fn temp_store(name: &str, size: u64) -> (Store, PathBuf) {
        let path = std::env::temp_dir().join(format!("nbd-proof-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (open_store(path.to_str().unwrap(), Some(size)).unwrap(), path)
    }

    #[test]
    fn serves_read_write_flush_trim_and_disc() {
        let (store, path) = temp_store("rw", 1 << 20);
        let stats = Arc::new(Stats::default());
        let serve = Serve { store: Arc::new(store), stats: stats.clone(), stall_file: None };
        let (mut k, s) = UnixStream::pair().unwrap();
        let t = thread::spawn(move || serve.connection(s));

        let data: Vec<u8> = (0..8192u32).map(|i| (i * 7 + 3) as u8).collect();
        k.write_all(&request(proto::CMD_WRITE | proto::CMD_FLAG_FUA, 11, 4096, 8192)).unwrap();
        k.write_all(&data).unwrap();
        assert_eq!(reply(&mut k), (0, 11));

        k.write_all(&request(proto::CMD_READ, 12, 4096, 8192)).unwrap();
        assert_eq!(reply(&mut k), (0, 12));
        let mut back = vec![0u8; 8192];
        k.read_exact(&mut back).unwrap();
        assert_eq!(back, data);

        k.write_all(&request(proto::CMD_FLUSH, 13, 0, 0)).unwrap();
        assert_eq!(reply(&mut k), (0, 13));

        k.write_all(&request(proto::CMD_TRIM, 14, 4096, 4096)).unwrap();
        assert_eq!(reply(&mut k), (0, 14));
        k.write_all(&request(proto::CMD_READ, 15, 4096, 8192)).unwrap();
        assert_eq!(reply(&mut k), (0, 15));
        k.read_exact(&mut back).unwrap();
        assert!(back[..4096].iter().all(|&b| b == 0), "trimmed range reads as zeros");
        assert_eq!(&back[4096..], &data[4096..]);

        // Out of range and unknown commands get EINVAL, the connection stays.
        k.write_all(&request(proto::CMD_READ, 16, (1 << 20) - 512, 1024)).unwrap();
        assert_eq!(reply(&mut k), (proto::EINVAL, 16));
        k.write_all(&request(9, 17, 0, 0)).unwrap();
        assert_eq!(reply(&mut k), (proto::EINVAL, 17));

        k.write_all(&request(proto::CMD_DISC, 18, 0, 0)).unwrap();
        t.join().unwrap().unwrap();
        assert_eq!(stats.writes.load(Ordering::Relaxed), 1);
        assert_eq!(stats.fua_writes.load(Ordering::Relaxed), 1);
        assert_eq!(stats.flushes.load(Ordering::Relaxed), 1);
        assert_eq!(stats.trims.load(Ordering::Relaxed), 1);
        assert_eq!(stats.errors.load(Ordering::Relaxed), 2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn stall_file_holds_requests() {
        let (store, path) = temp_store("stall", 1 << 16);
        let stall = std::env::temp_dir().join(format!("nbd-proof-test-{}-stallflag", std::process::id()));
        std::fs::write(&stall, b"").unwrap();
        let stats = Arc::new(Stats::default());
        let serve = Serve { store: Arc::new(store), stats: stats.clone(), stall_file: Some(stall.clone()) };
        let (mut k, s) = UnixStream::pair().unwrap();
        let t = thread::spawn(move || serve.connection(s));
        let start = Instant::now();
        k.write_all(&request(proto::CMD_FLUSH, 1, 0, 0)).unwrap();
        let remover = {
            let stall = stall.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                std::fs::remove_file(stall).unwrap();
            })
        };
        assert_eq!(reply(&mut k), (0, 1));
        assert!(start.elapsed() >= Duration::from_millis(250));
        remover.join().unwrap();
        drop(k);
        t.join().unwrap().unwrap();
        assert_eq!(stats.stalled_requests.load(Ordering::Relaxed), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512"), Some(512));
        assert_eq!(parse_size("4K"), Some(4096));
        assert_eq!(parse_size("2G"), Some(2 << 30));
        assert_eq!(parse_size("x"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn connect_message_layout() {
        let fds = [7, 9];
        let m = nbdnl::connect_msg(
            0x1234,
            &nbdnl::Connect {
                index: Some(3),
                size: 1 << 30,
                block: 512,
                timeout: 0,
                dead_timeout: 120,
                server_flags: 0x2d,
                backend: "proof",
                fds: &fds,
            },
        );
        let b = m.bytes();
        assert_eq!(u16::from_ne_bytes([b[4], b[5]]), 0x1234);
        assert_eq!(b[16], 1, "NBD_CMD_CONNECT");
        let attrs = genl::parse_attrs(&b[20..]);
        let get = |ty: u16| attrs.iter().find(|(t, _)| *t == ty).map(|(_, d)| d.clone()).unwrap();
        assert_eq!(u32::from_ne_bytes(get(1)[..4].try_into().unwrap()), 3);
        assert_eq!(u64::from_ne_bytes(get(2)[..8].try_into().unwrap()), 1 << 30);
        assert_eq!(u64::from_ne_bytes(get(8)[..8].try_into().unwrap()), 120);
        assert_eq!(get(10), b"proof\0");
        // Sockets: two SOCK_ITEMs, each with one SOCK_FD.
        let items = genl::parse_attrs(&get(7));
        assert_eq!(items.len(), 2);
        let fd: Vec<u32> = items
            .iter()
            .map(|(t, d)| {
                assert_eq!(*t, 1);
                let inner = genl::parse_attrs(d);
                assert_eq!(inner[0].0, 1);
                u32::from_ne_bytes(inner[0].1[..4].try_into().unwrap())
            })
            .collect();
        assert_eq!(fd, vec![7, 9]);
    }
}
