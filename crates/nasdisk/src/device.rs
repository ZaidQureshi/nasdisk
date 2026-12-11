//! The cache engine as the iSCSI target's block device: a 512e disk with
//! 4 KiB physical sectors and 64 KiB unmap granules.

use iscsi_target::{BlockDevice, DeviceFailure};
use nasdisk_engine::{fault_of, Engine, Fault};
use std::io;
use std::sync::Arc;

const LOGICAL: u64 = 512;

/// The NAS volume's block size (the zvol's volblocksize): a TRIM of whole
/// blocks frees them on the NAS, a TRIM of part of one only zeroes it.
const UNMAP_GRANULE: u64 = 64 << 10;

pub struct EngineDevice(pub Arc<Engine>);

/// Gives an engine fault the sense data the initiator should see: NOT
/// READY while the NAS is away (Windows retries), NOT READY that it does
/// not retry once the NAS has been away long or is fenced, HARDWARE ERROR
/// when the cache device failed.
fn sense(r: io::Result<()>) -> io::Result<()> {
    r.map_err(|e| match fault_of(&e) {
        Some(Fault::NasWaiting) => DeviceFailure::NotReadyRetry.error(e.to_string()),
        Some(Fault::NasDown) => DeviceFailure::NotReady.error(e.to_string()),
        Some(Fault::CacheDevice) => DeviceFailure::Hardware.error(e.to_string()),
        None => e,
    })
}

impl BlockDevice for EngineDevice {
    fn block_size(&self) -> u32 {
        LOGICAL as u32
    }

    fn physical_exponent(&self) -> u8 {
        3
    }

    fn num_blocks(&self) -> u64 {
        self.0.virtual_size() / LOGICAL
    }

    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        sense(self.0.read(lba * LOGICAL, buf))
    }

    fn write(&self, lba: u64, buf: &[u8], fua: bool) -> io::Result<()> {
        sense(self.0.write(lba * LOGICAL, buf, fua))
    }

    fn flush(&self) -> io::Result<()> {
        sense(self.0.flush())
    }

    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
        sense(self.0.unmap(lba * LOGICAL, blocks * LOGICAL))
    }

    fn optimal_unmap_blocks(&self) -> u32 {
        (UNMAP_GRANULE / LOGICAL) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasdisk_engine::fault_error;

    #[test]
    fn engine_faults_become_sense_data() {
        let cases = [
            (Fault::NasWaiting, DeviceFailure::NotReadyRetry),
            (Fault::NasDown, DeviceFailure::NotReady),
            (Fault::CacheDevice, DeviceFailure::Hardware),
        ];
        for (fault, failure) in cases {
            let e = sense(Err(fault_error(fault, "x"))).unwrap_err();
            assert_eq!(DeviceFailure::of(&e), Some(failure));
        }
        let e = sense(Err(io::Error::other("bad block"))).unwrap_err();
        assert_eq!(DeviceFailure::of(&e), None);
        assert_eq!(e.to_string(), "bad block");
    }
}
