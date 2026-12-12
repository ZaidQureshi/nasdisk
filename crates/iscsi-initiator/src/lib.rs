//! A small user-mode iSCSI initiator (RFC 7143) for one LUN of one target.
//!
//! nasdisk uses it on Linux and macOS to reach the NAS volume without the
//! operating system's initiator (macOS has none). It does what that needs
//! and no more: one session with one connection, ErrorRecoveryLevel 0, no
//! digests, one-way CHAP, and the SCSI commands of [`scsi`].
//!
//! Failures are handled the simple way ERL 0 allows: any error ends the
//! connection, every command still waiting fails, and the owner logs in
//! again. A new login with the same initiator name and ISID reinstates the
//! session (RFC 7143, 6.3.5): the target ends the old session and its tasks
//! before it accepts the new one, so a write that was given up on can never
//! land after a write sent in the new session. The owner should therefore
//! keep one ISID for the life of its volume ([`isid_from_seed`]).
//!
//! The crate uses only the standard library.

pub mod scsi;
mod session;

pub use scsi::{Disk, DiskInfo, ScsiError, Sense};
pub use session::{
    discover, isid_from_seed, login_status, random_isid, AsyncEvent, CommandError, Completion, Dir, DiscoveredTarget,
    LoginError, LoginOptions, Negotiated, Session, Stats,
};
