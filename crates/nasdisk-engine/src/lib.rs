//! The nasdisk cache engine: an SSD cache in front of a network block device
//! (a TrueNAS zvol shared over iSCSI).
//!
//! The NAS volume starts with a small header ([`format::ImageHeader`]); the
//! virtual disk Windows sees begins 1 MiB in. The cache device (a partition
//! or a preallocated file) holds a superblock, two areas for the saved cache
//! map, an optional write log ([`log`]), and 256 KiB line slots. See
//! [`engine`] for how reads, writes and restarts work.
//!
//! The crate uses only the standard library (and the workspace's aligned-buf
//! crate).

pub use aligned_buf as align;
pub mod crc32c;
mod dirty;
pub mod engine;
pub mod format;
mod index;
pub mod link;
pub mod log;
#[cfg(test)]
mod sim;
pub mod storage;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod win;

pub use engine::{
    create_cache, create_cache_with_log, discard_cache, format_image, pending_log, release_image, set_warning_sink,
    DiscardReport, Engine, ImageParams, LogStats, OpenReport, Options, PendingLog, Stats, Step,
};
pub use format::Uuid;
pub use index::IndexStats;
pub use link::{fault_error, fault_of, Fault, FixedNas, LinkState, LinkStatus, NasDevice};
pub use storage::{FileStorage, IoMode, MemStorage, Storage};
