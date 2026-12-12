//! Generic netlink, just enough for the kernel's "nbd" family
//! (include/uapi/linux/nbd-netlink.h): connect, reconfigure, disconnect.
//! All three need CAP_SYS_ADMIN.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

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
pub(crate) struct Msg {
    buf: Vec<u8>,
}

impl Msg {
    pub(crate) fn new(family: u16, cmd: u8, version: u8) -> Msg {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_len, set when sent
        buf.extend_from_slice(&family.to_ne_bytes());
        buf.extend_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
        buf.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_seq, set when sent
        buf.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_pid: the kernel fills it
        buf.extend_from_slice(&[cmd, version, 0, 0]);
        Msg { buf }
    }

    pub(crate) fn put(&mut self, ty: u16, data: &[u8]) -> &mut Msg {
        self.buf.extend_from_slice(&((4 + data.len()) as u16).to_ne_bytes());
        self.buf.extend_from_slice(&ty.to_ne_bytes());
        self.buf.extend_from_slice(data);
        while self.buf.len() % 4 != 0 {
            self.buf.push(0);
        }
        self
    }

    pub(crate) fn put_u32(&mut self, ty: u16, v: u32) -> &mut Msg {
        self.put(ty, &v.to_ne_bytes())
    }

    pub(crate) fn put_u64(&mut self, ty: u16, v: u64) -> &mut Msg {
        self.put(ty, &v.to_ne_bytes())
    }

    pub(crate) fn put_str(&mut self, ty: u16, s: &str) -> &mut Msg {
        let mut d = s.as_bytes().to_vec();
        d.push(0);
        self.put(ty, &d)
    }

    /// Starts a nested attribute; pass the result to `end_nest`.
    pub(crate) fn begin_nest(&mut self, ty: u16) -> usize {
        let at = self.buf.len();
        self.buf.extend_from_slice(&0u16.to_ne_bytes());
        self.buf.extend_from_slice(&(ty | NLA_F_NESTED).to_ne_bytes());
        at
    }

    pub(crate) fn end_nest(&mut self, at: usize) {
        let len = (self.buf.len() - at) as u16;
        self.buf[at..at + 2].copy_from_slice(&len.to_ne_bytes());
    }
}

type Attrs = Vec<(u16, Vec<u8>)>;

fn parse_attrs(mut b: &[u8]) -> Attrs {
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

struct Socket {
    fd: OwnedFd,
    seq: u32,
}

impl Socket {
    fn open() -> io::Result<Socket> {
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
    fn request(&mut self, mut msg: Msg) -> io::Result<Vec<Attrs>> {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let len = msg.buf.len() as u32;
        msg.buf[0..4].copy_from_slice(&len.to_ne_bytes());
        msg.buf[8..12].copy_from_slice(&seq.to_ne_bytes());
        // SAFETY: the buffer is valid for its length.
        if unsafe { send(self.fd.as_raw_fd(), msg.buf.as_ptr(), msg.buf.len(), 0) } < 0 {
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
                let word = |at: usize| u32::from_ne_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]);
                let mlen = word(off) as usize;
                let mtype = u16::from_ne_bytes([buf[off + 4], buf[off + 5]]);
                let mseq = word(off + 8);
                if mlen < 16 || off + mlen > n {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "bad netlink message"));
                }
                if mseq == seq {
                    match mtype {
                        NLMSG_ERROR if mlen >= 20 => {
                            let err = word(off + 16) as i32;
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

    /// Resolves a generic netlink family by name.
    fn family(&mut self, name: &str) -> io::Result<u16> {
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

/// What a new device is given.
pub(crate) struct Connect<'a> {
    pub size: u64,
    pub block: u64,
    /// Seconds before a request counts as lost; 0 keeps the block layer's
    /// timer and never drops the connection for a slow request.
    pub timeout: u64,
    /// Seconds requests wait for a new connection once the old one died.
    pub dead_timeout: u64,
    pub server_flags: u64,
    pub backend: &'a str,
    pub fd: RawFd,
}

/// The nbd family, loading the module if the kernel has it but has not
/// loaded it.
fn open() -> io::Result<(Socket, u16)> {
    let mut s = Socket::open()?;
    match s.family("nbd") {
        Ok(f) => return Ok((s, f)),
        Err(e) if e.kind() != io::ErrorKind::NotFound && e.raw_os_error() != Some(2) => return Err(e),
        Err(_) => {}
    }
    let loaded = std::process::Command::new("modprobe")
        .arg("nbd")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|st| st.success());
    if loaded {
        iscsi_target::info!("loaded the kernel's nbd module");
        if let Ok(f) = s.family("nbd") {
            return Ok((s, f));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "the kernel has no nbd driver (modprobe nbd failed; some distributions ship it in a separate package, \
         such as linux-modules-extra)",
    ))
}

fn put_socket(m: &mut Msg, fd: RawFd) {
    let socks = m.begin_nest(ATTR_SOCKETS);
    let item = m.begin_nest(SOCK_ITEM);
    m.put_u32(SOCK_FD, fd as u32);
    m.end_nest(item);
    m.end_nest(socks);
}

fn denied(e: io::Error, what: &str) -> io::Error {
    if e.raw_os_error() == Some(1) {
        io::Error::new(io::ErrorKind::PermissionDenied, format!("{what} needs root (CAP_SYS_ADMIN)"))
    } else {
        io::Error::new(e.kind(), format!("{what} failed: {e}"))
    }
}

/// Binds a free device (the kernel picks or makes one) to the socket;
/// returns its index.
pub(crate) fn connect(c: &Connect) -> io::Result<u32> {
    let (mut s, family) = open()?;
    let mut m = Msg::new(family, CMD_CONNECT, VERSION);
    m.put_u64(ATTR_SIZE_BYTES, c.size)
        .put_u64(ATTR_BLOCK_SIZE_BYTES, c.block)
        .put_u64(ATTR_TIMEOUT, c.timeout)
        .put_u64(ATTR_DEAD_CONN_TIMEOUT, c.dead_timeout)
        .put_u64(ATTR_SERVER_FLAGS, c.server_flags)
        .put_u64(ATTR_CLIENT_FLAGS, 0)
        .put_str(ATTR_BACKEND_IDENTIFIER, c.backend);
    put_socket(&mut m, c.fd);
    for attrs in s.request(m).map_err(|e| denied(e, "attaching an NBD device"))? {
        for (ty, data) in attrs {
            if ty == ATTR_INDEX && data.len() >= 4 {
                return Ok(u32::from_ne_bytes([data[0], data[1], data[2], data[3]]));
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "the kernel did not say which NBD device it bound"))
}

/// Gives a device whose connection died a new one. The kernel answers
/// success also when it found no dead connection to replace (another
/// process still serves the device); it then lets go of the socket, which
/// the caller sees as the other end closing.
pub(crate) fn reconfigure(index: u32, backend: &str, fd: RawFd) -> io::Result<()> {
    let (mut s, family) = open()?;
    let mut m = Msg::new(family, CMD_RECONFIGURE, VERSION);
    m.put_u32(ATTR_INDEX, index).put_str(ATTR_BACKEND_IDENTIFIER, backend);
    put_socket(&mut m, fd);
    s.request(m).map(|_| ()).map_err(|e| denied(e, &format!("re-attaching /dev/nbd{index}")))
}

/// Unbinds a device: the kernel fails what is still in flight and closes
/// the connection.
pub(crate) fn disconnect(index: u32) -> io::Result<()> {
    let (mut s, family) = open()?;
    let mut m = Msg::new(family, CMD_DISCONNECT, VERSION);
    m.put_u32(ATTR_INDEX, index);
    s.request(m).map(|_| ()).map_err(|e| denied(e, &format!("detaching /dev/nbd{index}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_nest_and_parse() {
        let mut m = Msg::new(30, CMD_CONNECT, VERSION);
        m.put_u64(ATTR_SIZE_BYTES, 1 << 30).put_str(ATTR_BACKEND_IDENTIFIER, "nasdisk:x");
        put_socket(&mut m, 7);
        let attrs = parse_attrs(&m.buf[20..]);
        assert_eq!(attrs.len(), 3);
        assert_eq!(attrs[0], (ATTR_SIZE_BYTES, (1u64 << 30).to_ne_bytes().to_vec()));
        assert_eq!(attrs[1], (ATTR_BACKEND_IDENTIFIER, b"nasdisk:x\0".to_vec()));
        let (ty, nested) = &attrs[2];
        assert_eq!(*ty, ATTR_SOCKETS);
        let items = parse_attrs(nested);
        assert_eq!(items.len(), 1);
        assert_eq!(parse_attrs(&items[0].1), vec![(SOCK_FD, 7u32.to_ne_bytes().to_vec())]);
    }
}
