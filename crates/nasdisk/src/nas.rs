//! The NAS volume as the engine reaches it: a device it can open again
//! when the disk goes away and comes back, and whose iSCSI login it can
//! tell apart from the next one.

use crate::admin::open_nas;
use crate::config::{Config, NasSource};
use nasdisk_engine::{FixedNas, NasDevice};
use std::sync::Arc;

/// The NAS volume the configuration names, opened once, and a description
/// of it for the log. `isid_seed` is the cache's ID: on Linux and macOS
/// every login of this cache uses the ISID made from it (see
/// [`crate::nas_iscsi`]).
pub(crate) fn nas_device(cfg: &Config, isid_seed: Option<&[u8]>) -> Result<(Arc<dyn NasDevice>, String), String> {
    match &cfg.nas {
        NasSource::Path { .. } => {
            let (nas, desc) = open_nas(cfg, false)?;
            Ok((Arc::new(FixedNas(nas)), desc))
        }
        #[cfg(windows)]
        NasSource::Serial(serial) => {
            let _ = isid_seed;
            let dev = windows::SerialDisk::new(serial.clone(), cfg.io);
            let desc = dev.open_first()?;
            Ok((Arc::new(dev), desc))
        }
        #[cfg(not(windows))]
        NasSource::Serial(serial) => {
            let dev = crate::nas_iscsi::IscsiNas::new(cfg, serial, isid_seed)?;
            let desc = dev.open_first()?;
            Ok((Arc::new(dev), desc))
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::admin::{fmt_size, open_serial_disk};
    use nasdisk_engine::{win, FileStorage, IoMode, Storage};
    use std::io;
    use std::sync::Mutex;

    /// The iSCSI disk with a given serial number. Opening it again finds
    /// it anew, since a disk that went away can come back under another
    /// number.
    pub(crate) struct SerialDisk {
        serial: String,
        io: IoMode,
        /// The first open's handle, handed to the engine's first open.
        first: Mutex<Option<FileStorage>>,
        /// Number of the disk as last opened.
        number: Mutex<Option<u32>>,
    }

    impl SerialDisk {
        pub(crate) fn new(serial: String, io: IoMode) -> SerialDisk {
            SerialDisk { serial, io, first: Mutex::new(None), number: Mutex::new(None) }
        }

        /// Opens the disk for the engine's first open and describes it.
        pub(crate) fn open_first(&self) -> Result<String, String> {
            let (f, d) = open_serial_disk(&self.serial, self.io, false)?;
            *self.number.lock().unwrap() = Some(d.number);
            *self.first.lock().unwrap() = Some(f);
            Ok(format!(
                "disk {} ({} {}, serial {}, {}, {}-byte sectors)",
                d.number,
                d.vendor,
                d.product,
                d.serial,
                fmt_size(d.size),
                d.sector
            ))
        }
    }

    impl NasDevice for SerialDisk {
        fn open(&self) -> io::Result<Arc<dyn Storage>> {
            if let Some(f) = self.first.lock().unwrap().take() {
                return Ok(Arc::new(f));
            }
            let (f, d) = open_serial_disk(&self.serial, self.io, false).map_err(io::Error::other)?;
            *self.number.lock().unwrap() = Some(d.number);
            iscsi_target::info!("opened the NAS volume again: disk {}", d.number);
            Ok(Arc::new(f))
        }

        fn connection(&self) -> Option<String> {
            let n = (*self.number.lock().unwrap())?;
            match win::iscsi_connection(n) {
                Ok(c) => c,
                Err(e) => {
                    iscsi_target::debug!("cannot read the NAS disk's iSCSI session: {e}");
                    None
                }
            }
        }
    }
}
