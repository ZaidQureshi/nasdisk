//! Which process owns the other end of a loopback TCP connection.
//!
//! The Microsoft iSCSI initiator runs in the kernel, so its connections
//! belong to the System process (PID 4). Accepting only those keeps other
//! local programs from talking to the target even if they learn the CHAP
//! secret.

use std::io;
use std::net::TcpStream;

/// The process ID that owns the remote end of an accepted IPv4 loopback
/// connection. Windows only; elsewhere it reports `Unsupported`.
pub fn remote_owner_pid(stream: &TcpStream) -> io::Result<u32> {
    imp::remote_owner_pid(stream)
}

#[cfg(not(windows))]
mod imp {
    use std::io;
    use std::net::TcpStream;

    pub fn remote_owner_pid(_: &TcpStream) -> io::Result<u32> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "connection owners can only be checked on Windows"))
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::io;
    use std::net::{SocketAddr, TcpStream};

    const AF_INET: u32 = 2;
    const TCP_TABLE_OWNER_PID_ALL: u32 = 5;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const ROW: usize = 24;

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            table: *mut c_void,
            size: *mut u32,
            order: i32,
            af: u32,
            class: u32,
            reserved: u32,
        ) -> u32;
    }

    pub fn remote_owner_pid(stream: &TcpStream) -> io::Result<u32> {
        let (SocketAddr::V4(local), SocketAddr::V4(peer)) = (stream.local_addr()?, stream.peer_addr()?) else {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "only IPv4 connections can be checked"));
        };
        let mut buf: Vec<u8> = Vec::new();
        let mut size = 0u32;
        for _ in 0..8 {
            buf.resize(size as usize + 4096, 0);
            size = buf.len() as u32;
            // SAFETY: buf is valid for `size` bytes.
            let r = unsafe {
                GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0)
            };
            match r {
                0 => {
                    // MIB_TCPTABLE_OWNER_PID: a count, then rows of state,
                    // local address, local port, remote address, remote port
                    // and owner PID. Addresses are in network order; ports
                    // are in network order in the low 16 bits.
                    let n = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
                    let fits = (size as usize).min(buf.len()).saturating_sub(4) / ROW;
                    for i in 0..n.min(fits) {
                        let r = &buf[4 + i * ROW..4 + (i + 1) * ROW];
                        let port = |at: usize| u16::from_be_bytes([r[at], r[at + 1]]);
                        let same_local = r[4..8] == peer.ip().octets() && port(8) == peer.port();
                        let same_remote = r[12..16] == local.ip().octets() && port(16) == local.port();
                        if same_local && same_remote {
                            return Ok(u32::from_le_bytes(r[20..24].try_into().unwrap()));
                        }
                    }
                    return Err(io::Error::new(io::ErrorKind::NotFound, "the connection is not in the TCP table"));
                }
                ERROR_INSUFFICIENT_BUFFER => continue,
                e => return Err(io::Error::from_raw_os_error(e as i32)),
            }
        }
        Err(io::Error::other("the TCP table kept growing"))
    }
}
