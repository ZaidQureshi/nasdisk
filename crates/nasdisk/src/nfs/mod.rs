//! The macOS frontend: the served disk becomes a raw disk image that macOS
//! attaches with its own disk image driver, read and written through its
//! own NFS client from a small NFSv3 server inside serve, on a Unix socket
//! that only root can open. No kernel extension, and no network port.
//!
//! The server and the reading of the disk tools' answers are plain code,
//! built and tested everywhere; the mount and the disk image are macOS's.

#[cfg(target_os = "macos")]
mod iokit;
#[cfg(target_os = "macos")]
mod mac;
mod parse;
pub(crate) mod plist;
pub(crate) mod server;
mod xdr;

#[cfg(target_os = "macos")]
pub(crate) use mac::{mounts, Nfs};
