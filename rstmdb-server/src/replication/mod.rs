//! WAL streaming replication.
//!
//! This module implements primary-replica replication via WAL entry streaming.
//! The primary streams WAL entries to connected replicas. In async mode, writes
//! return immediately; in sync mode, the primary waits for ACKs from replicas.

mod cursor;
pub mod lag_monitor;
pub mod manager;
pub mod protocol;
pub mod replica_client;

pub use cursor::{cursor_compaction_floor, ReplicationCursor};
pub use manager::ReplicationManager;
pub use protocol::{
    ReplicationMessage, SYNC_CODE_CURSOR_AHEAD_OF_PRIMARY, SYNC_CODE_OFFSET_TOO_OLD,
};
pub use replica_client::ReplicaClient;

/// Per-replica entry channel capacity.
const REPLICA_CHANNEL_CAPACITY: usize = 4096;

/// TCP read buffer size for replication connections.
const REPLICATION_READ_BUF_SIZE: usize = 8192;
