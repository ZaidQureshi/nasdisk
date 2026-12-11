//! The block device behind a logical unit.

use crate::scsi::Sense;
use std::fmt;
use std::io;

/// What a failed [`BlockDevice`] request reports to the initiator instead
/// of the command's medium error. A device wraps it in the request's
/// `io::Error` with [`DeviceFailure::error`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceFailure {
    /// The device cannot serve the request now and expects to soon: NOT
    /// READY, LOGICAL UNIT NOT READY, OPERATION IN PROGRESS (02/04/07).
    /// Windows retries such a command after 10 s, a few times.
    NotReadyRetry,
    /// The device cannot serve requests and does not know when it will:
    /// NOT READY, LOGICAL UNIT NOT READY, CAUSE NOT REPORTABLE (02/04/00).
    /// Windows fails the command at once.
    NotReady,
    /// The device itself failed: HARDWARE ERROR, INTERNAL TARGET FAILURE
    /// (04/44/00). Windows does not retry it.
    Hardware,
}

#[derive(Debug)]
struct Failure {
    failure: DeviceFailure,
    msg: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Failure {}

impl DeviceFailure {
    /// An error that reports this failure, with `msg` for the logs.
    pub fn error(self, msg: impl Into<String>) -> io::Error {
        let kind = match self {
            DeviceFailure::NotReadyRetry => io::ErrorKind::TimedOut,
            DeviceFailure::NotReady => io::ErrorKind::NotConnected,
            DeviceFailure::Hardware => io::ErrorKind::Other,
        };
        io::Error::new(kind, Failure { failure: self, msg: msg.into() })
    }

    /// The failure an error asks to report, if any.
    pub fn of(e: &io::Error) -> Option<DeviceFailure> {
        e.get_ref()?.downcast_ref::<Failure>().map(|f| f.failure)
    }

    pub fn sense(self) -> Sense {
        match self {
            DeviceFailure::NotReadyRetry => Sense::NOT_READY_IN_PROGRESS,
            DeviceFailure::NotReady => Sense::NOT_READY,
            DeviceFailure::Hardware => Sense::INTERNAL_TARGET_FAILURE,
        }
    }
}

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

    /// The optimal unmap granularity in logical blocks: UNMAPs of whole
    /// granules, aligned to LBA 0, free the most space. The physical block
    /// by default.
    fn optimal_unmap_blocks(&self) -> u32 {
        1 << self.physical_exponent()
    }

    fn read_only(&self) -> bool {
        false
    }
}
