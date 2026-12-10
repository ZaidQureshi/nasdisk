//! The cache engine as the iSCSI target's block device: a 512e disk with
//! 4 KiB physical sectors.

use iscsi_target::BlockDevice;
use nasdisk_engine::Engine;
use std::io;
use std::sync::Arc;

const LOGICAL: u64 = 512;

pub struct EngineDevice(pub Arc<Engine>);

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
        self.0.read(lba * LOGICAL, buf)
    }

    fn write(&self, lba: u64, buf: &[u8], fua: bool) -> io::Result<()> {
        self.0.write(lba * LOGICAL, buf, fua)
    }

    fn flush(&self) -> io::Result<()> {
        self.0.flush()
    }

    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
        self.0.unmap(lba * LOGICAL, blocks * LOGICAL)
    }
}
