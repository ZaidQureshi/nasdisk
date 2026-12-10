//! The nasdisk cache engine: an SSD cache in front of a network block device
//! (a TrueNAS zvol shared over iSCSI).
//!
//! The NAS volume starts with a small header ([`format::ImageHeader`]); the
//! virtual disk Windows sees begins 1 MiB in. The cache device (a partition
//! or a preallocated file) holds a superblock, two areas for the saved cache
//! map, and 256 KiB line slots. See [`engine`] for how reads, writes and
//! restarts work.
//!
//! The crate uses only the standard library.

pub mod align;
pub mod crc32c;
pub mod engine;
pub mod format;
mod index;
pub mod storage;
#[cfg(windows)]
pub mod win;

pub use engine::{create_cache, format_image, set_warning_sink, Engine, ImageParams, OpenReport, Options, Stats};
pub use format::Uuid;
pub use index::IndexStats;
pub use storage::{FileStorage, IoMode, MemStorage, Storage};
