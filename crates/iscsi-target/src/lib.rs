//! A small user-mode iSCSI target (RFC 7143) that serves one block device as
//! LUN 0.
//!
//! nasdisk listens on 127.0.0.1 so that the Windows inbox iSCSI initiator can
//! mount a disk whose blocks come from user mode, with no third-party kernel
//! driver. The target supports what that initiator and Linux use: one
//! connection per session, ErrorRecoveryLevel 0, no digests, immediate and
//! unsolicited data, and the SCSI commands in [`scsi`].

pub mod logging;

pub mod conn;
pub mod device;
pub mod exec;
pub mod params;
pub mod pdu;
pub mod scsi;
pub mod text;

use std::net::TcpListener;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;

pub use device::BlockDevice;

/// Static configuration of a target.
#[derive(Clone, Debug)]
pub struct TargetConfig {
    /// iSCSI qualified name of the target.
    pub iqn: String,
    /// Alias shown by initiators.
    pub alias: Option<String>,
    /// INQUIRY vendor (8 characters), product (16) and revision (4).
    pub vendor: String,
    pub product: String,
    pub revision: String,
    /// Unit serial number; also the source of the device identifier.
    pub serial: String,
    /// Negotiation preferences.
    pub prefs: params::Prefs,
    /// How many commands the initiator may have outstanding (CmdSN window).
    pub cmd_window: u32,
    /// Threads that execute READ, WRITE and the other media commands. With
    /// 0 they run on the thread that reads the connection.
    pub workers: usize,
}

impl TargetConfig {
    pub fn new(iqn: impl Into<String>, serial: impl Into<String>) -> Self {
        TargetConfig {
            iqn: iqn.into(),
            alias: None,
            vendor: "NASDISK".into(),
            product: "nasdisk".into(),
            revision: "0001".into(),
            serial: serial.into(),
            prefs: params::Prefs::default(),
            cmd_window: 128,
            workers: 8,
        }
    }
}

/// A target with one logical unit.
pub struct Target {
    pub config: TargetConfig,
    pub lun: scsi::LogicalUnit,
    pub(crate) workers: Option<exec::Pool>,
    next_tsih: AtomicU16,
}

impl Target {
    pub fn new(config: TargetConfig, device: Arc<dyn BlockDevice>) -> Arc<Self> {
        let id = scsi::Identity {
            vendor: config.vendor.clone(),
            product: config.product.clone(),
            revision: config.revision.clone(),
            serial: config.serial.clone(),
        };
        let workers = (config.workers > 0).then(|| exec::Pool::new(config.workers, "iscsi-exec"));
        Arc::new(Target { lun: scsi::LogicalUnit::new(device, &id), config, workers, next_tsih: AtomicU16::new(1) })
    }

    /// A new nonzero target session identifying handle.
    pub fn alloc_tsih(&self) -> u16 {
        loop {
            let t = self.next_tsih.fetch_add(1, Ordering::Relaxed);
            if t != 0 {
                return t;
            }
        }
    }

    /// The largest Expected Data Transfer Length a valid command can carry.
    pub fn max_edtl(&self) -> usize {
        let bs = self.lun.device().block_size() as usize;
        (self.lun.max_transfer_blocks as usize * bs).max(1 << 20)
    }
}

/// Accepts connections until the listener fails, one thread per connection.
pub fn serve(listener: TcpListener, target: Arc<Target>) -> std::io::Result<()> {
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                warn!("accept failed: {}", e);
                continue;
            }
        };
        let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
        debug!("connection from {}", peer);
        let target = target.clone();
        std::thread::Builder::new().name("iscsi-conn".into()).spawn(move || {
            if let Err(e) = conn::run(stream, target) {
                info!("{}: connection ended: {}", peer, e);
            }
        })?;
    }
    Ok(())
}
