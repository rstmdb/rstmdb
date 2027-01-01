//! I/O fail points of the snapshot store (#30). Armed and evaluated like the
//! WAL's, see [`rstmdb_wal::failpoint`]; without the `failpoints` feature
//! they compile to nothing.

/// Writing the temp file of an atomic write (supports `partial`).
pub const ATOMIC_WRITE: &str = "storage::atomic_write::write";
/// Fsync of the temp file of an atomic write.
pub const ATOMIC_SYNC: &str = "storage::atomic_write::sync";
/// Renaming the temp file over the target (index.json, machines.json, .snap).
pub const ATOMIC_RENAME: &str = "storage::atomic_write::rename";
/// Removing a snapshot file (or machines.json).
pub const REMOVE: &str = "storage::remove";

/// Every snapshot-store point, for tests that sweep them.
pub const ALL: &[&str] = &[ATOMIC_WRITE, ATOMIC_SYNC, ATOMIC_RENAME, REMOVE];
