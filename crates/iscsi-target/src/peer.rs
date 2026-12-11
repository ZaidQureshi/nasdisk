//! Which process owns the other end of a loopback TCP connection.
//!
//! The Microsoft iSCSI initiator's connections belong to the process that
//! hosts its service, MSiSCSI (a svchost), or to the System process (PID 4)
//! when the kernel driver opens them itself. Accepting only those keeps
//! other local programs from talking to the target even if they learn the
//! CHAP secret.

use std::io;
use std::net::TcpStream;

/// The process ID that owns the remote end of an accepted IPv4 loopback
/// connection. Windows only; elsewhere it reports `Unsupported`.
pub fn remote_owner_pid(stream: &TcpStream) -> io::Result<u32> {
    imp::remote_owner_pid(stream)
}

/// The process ID of a running Windows service. Windows only; elsewhere it
/// reports `Unsupported`.
pub fn service_pid(name: &str) -> io::Result<u32> {
    imp::service_pid(name)
}

/// Decides whether a connection owned by process `pid` may proceed: it must
/// be one of `pids` or the current process of one of `services`. Returns
/// why it may, or why not.
pub fn check_owner(pid: u32, pids: &[u32], services: &[String]) -> Result<String, String> {
    check_owner_with(pid, pids, services, service_pid)
}

fn check_owner_with(
    pid: u32,
    pids: &[u32],
    services: &[String],
    lookup: impl Fn(&str) -> io::Result<u32>,
) -> Result<String, String> {
    if pids.contains(&pid) {
        return Ok(format!("process {} is allowed", pid));
    }
    let mut seen = Vec::new();
    for s in services {
        match lookup(s) {
            Ok(p) if p == pid => return Ok(format!("process {} runs the {} service", pid, s)),
            Ok(p) => seen.push(format!("{} runs as process {}", s, p)),
            Err(e) => seen.push(format!("{}: {}", s, e)),
        }
    }
    let mut why = format!("it belongs to process {}, which is not one of {:?}", pid, pids);
    if !seen.is_empty() {
        why += &format!(" and runs none of the allowed services ({})", seen.join("; "));
    }
    Err(why)
}

#[cfg(not(windows))]
mod imp {
    use std::io;
    use std::net::TcpStream;

    pub fn remote_owner_pid(_: &TcpStream) -> io::Result<u32> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "connection owners can only be checked on Windows"))
    }

    pub fn service_pid(_: &str) -> io::Result<u32> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "services exist only on Windows"))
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

    const SC_MANAGER_CONNECT: u32 = 0x1;
    const SERVICE_QUERY_STATUS: u32 = 0x4;
    const SC_STATUS_PROCESS_INFO: u32 = 0;

    /// SERVICE_STATUS_PROCESS.
    #[repr(C)]
    #[derive(Default)]
    struct ServiceStatusProcess {
        service_type: u32,
        current_state: u32,
        controls_accepted: u32,
        win32_exit_code: u32,
        service_exit_code: u32,
        check_point: u32,
        wait_hint: u32,
        process_id: u32,
        service_flags: u32,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenSCManagerW(machine: *const u16, database: *const u16, access: u32) -> *mut c_void;
        fn OpenServiceW(manager: *mut c_void, name: *const u16, access: u32) -> *mut c_void;
        fn QueryServiceStatusEx(service: *mut c_void, level: u32, buf: *mut u8, size: u32, needed: *mut u32) -> i32;
        fn CloseServiceHandle(handle: *mut c_void) -> i32;
    }

    pub fn service_pid(name: &str) -> io::Result<u32> {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: plain Win32 calls with valid arguments; every handle
        // opened is closed before returning.
        unsafe {
            let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return Err(io::Error::last_os_error());
            }
            let svc = OpenServiceW(scm, wide.as_ptr(), SERVICE_QUERY_STATUS);
            if svc.is_null() {
                let e = io::Error::last_os_error();
                CloseServiceHandle(scm);
                return Err(e);
            }
            let mut st = ServiceStatusProcess::default();
            let mut needed = 0u32;
            let ok = QueryServiceStatusEx(
                svc,
                SC_STATUS_PROCESS_INFO,
                (&mut st as *mut ServiceStatusProcess).cast(),
                std::mem::size_of::<ServiceStatusProcess>() as u32,
                &mut needed,
            );
            let e = io::Error::last_os_error();
            CloseServiceHandle(svc);
            CloseServiceHandle(scm);
            if ok == 0 {
                return Err(e);
            }
            if st.process_id == 0 {
                return Err(io::Error::new(io::ErrorKind::NotFound, "the service is not running"));
            }
            Ok(st.process_id)
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_are_checked_against_pids_and_services() {
        let services = vec!["MSiSCSI".to_string()];
        let lookup = |s: &str| if s == "MSiSCSI" { Ok(2804) } else { Err(io::Error::other("no such service")) };
        assert!(check_owner_with(4, &[4], &services, lookup).is_ok());
        let ok = check_owner_with(2804, &[4], &services, lookup).unwrap();
        assert!(ok.contains("MSiSCSI"), "{ok}");
        let err = check_owner_with(999, &[4], &services, lookup).unwrap_err();
        assert!(err.contains("process 999") && err.contains("MSiSCSI runs as process 2804"), "{err}");
        let stopped = |_: &str| Err(io::Error::new(io::ErrorKind::NotFound, "the service is not running"));
        let err = check_owner_with(2804, &[4], &services, stopped).unwrap_err();
        assert!(err.contains("not running"), "{err}");
        assert!(check_owner_with(2804, &[4], &[], lookup).is_err());
    }
}
