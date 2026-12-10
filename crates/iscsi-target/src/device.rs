//! The block device behind a logical unit.

use std::io;

/// A block device served as LUN 0. Addresses and lengths are in logical
/// blocks; buffers are always whole blocks.
pub trait BlockDevice: Send + Sync {
    /// Logical block size in bytes.
    fn block_size(&self) -> u32;

    /// log2(physical block size / logical block size): 3 for a 512e disk
    /// with 4 KiB physical sectors.
    fn physical_exponent(&self) -> u8 {
        0
    }

    /// Capacity in logical blocks.
    fn num_blocks(&self) -> u64;

    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()>;

    /// Writes `buf` at `lba`. With `fua` the data must be durable on return.
    fn write(&self, lba: u64, buf: &[u8], fua: bool) -> io::Result<()>;

    /// Makes every completed write durable.
    fn flush(&self) -> io::Result<()>;

    /// Deallocates blocks (SCSI UNMAP / Windows TRIM).
    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()>;

    /// Whether UNMAP is supported at all.
    fn supports_unmap(&self) -> bool {
        true
    }

    /// Whether reads of unmapped blocks are guaranteed to return zeros.
    fn unmap_reads_zero(&self) -> bool {
        false
    }

    fn read_only(&self) -> bool {
        false
    }
}
