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

pub use cursor::ReplicationCursor;
pub use manager::ReplicationManager;
pub use protocol::{
    ReplicationMessage, SYNC_CODE_CURSOR_AHEAD_OF_PRIMARY, SYNC_CODE_OFFSET_TOO_OLD,
};
pub use replica_client::ReplicaClient;

/// Per-replica entry channel capacity.
const REPLICA_CHANNEL_CAPACITY: usize = 4096;

/// TCP read buffer size for replication connections.
const REPLICATION_READ_BUF_SIZE: usize = 8192;

/// Refuses a replica start whose snapshot store covers WAL history the local
/// WAL no longer holds.
///
/// Replicas do not load snapshots: they rebuild state by replaying their whole
/// WAL, because their in-memory offsets come from the primary and snapshot
/// coverage by local offset is meaningless there. A replica's own snapshot
/// store stays empty (compaction is off on replicas), so data in it means the
/// data dir came from elsewhere: a primary backup restored into a replica, or
/// a primary demoted to replica. If the WAL still starts at its first record,
/// replay rebuilds everything and the snapshots are redundant. If it does not,
/// the snapshots hold state the replica would silently drop, so it must not
/// start.
pub fn check_replica_data_dir(
    snapshots: &rstmdb_storage::SnapshotStore,
    wal: &rstmdb_wal::Wal,
) -> Result<(), String> {
    let snapshot_count = snapshots.snapshot_count();
    let machine_count = snapshots
        .load_machines()
        .map_err(|e| format!("cannot read the snapshot store: {}", e))?
        .len();
    if snapshot_count == 0 && machine_count == 0 {
        return Ok(());
    }
    let earliest = wal
        .earliest_sequence()
        .map_err(|e| format!("cannot read the local WAL: {}", e))?;
    if earliest == Some(1) {
        tracing::warn!(
            "Replica data dir holds {} instance snapshot(s) and {} machine(s); replicas \
             replay the full WAL instead, which still starts at its first record",
            snapshot_count,
            machine_count
        );
        return Ok(());
    }
    Err(format!(
        "refusing to start as a replica: the snapshot store holds {} instance snapshot(s) \
         and {} machine(s), but the local WAL no longer starts at its first record \
         (earliest sequence {}). Replicas rebuild state from the WAL alone and do not load \
         snapshots, so the history those snapshots cover would be silently lost. This data \
         dir comes from a primary that compacted its WAL (a restored primary backup, or a \
         demoted primary). A replica can only be rebuilt from a primary backup whose WAL \
         still starts at sequence 1; snapshot-based replica startup is not supported yet",
        snapshot_count,
        machine_count,
        earliest.map_or_else(|| "none, the WAL is empty".to_string(), |s| s.to_string())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstmdb_core::StateMachineEngine;
    use rstmdb_storage::SnapshotStore;
    use rstmdb_wal::{FsyncPolicy, WalConfig, WalOffset};
    use serde_json::json;
    use tempfile::TempDir;

    /// A primary-like data dir: machines saved to the snapshot store and
    /// enough instances to span several WAL segments.
    fn primary_dir(dir: &std::path::Path) -> (StateMachineEngine, SnapshotStore) {
        let engine = StateMachineEngine::new(
            WalConfig::new(dir.join("wal"))
                .with_segment_size(4096)
                .with_fsync_policy(FsyncPolicy::Never),
        )
        .unwrap();
        engine
            .put_machine(
                "m",
                1,
                &json!({"states": ["a", "b"], "initial": "a",
                        "transitions": [{"from": "a", "event": "GO", "to": "b"}]}),
            )
            .unwrap();
        for i in 0..200 {
            engine
                .create_instance(&format!("i-{i}"), "m", 1, json!({ "i": i }), None)
                .unwrap();
        }
        let store = SnapshotStore::open(dir.join("snapshots")).unwrap();
        store
            .save_machines(&engine.machine_records().unwrap(), 0)
            .unwrap();
        (engine, store)
    }

    #[test]
    fn empty_snapshot_store_starts() {
        let dir = TempDir::new().unwrap();
        let engine = StateMachineEngine::new(WalConfig::new(dir.path().join("wal"))).unwrap();
        let store = SnapshotStore::open(dir.path().join("snapshots")).unwrap();
        assert!(check_replica_data_dir(&store, engine.wal()).is_ok());
    }

    #[test]
    fn snapshots_with_complete_wal_start() {
        let dir = TempDir::new().unwrap();
        let (engine, store) = primary_dir(dir.path());
        assert_eq!(engine.wal().earliest_sequence().unwrap(), Some(1));
        assert!(check_replica_data_dir(&store, engine.wal()).is_ok());
    }

    #[test]
    fn snapshots_with_compacted_wal_refuse_to_start() {
        let dir = TempDir::new().unwrap();
        let (engine, store) = primary_dir(dir.path());
        let segments = engine.wal().segment_ids();
        assert!(
            segments.len() >= 3,
            "need several segments, got {:?}",
            segments
        );
        engine
            .wal()
            .compact_before(WalOffset::new(segments[2], 0))
            .unwrap();
        let err = check_replica_data_dir(&store, engine.wal()).unwrap_err();
        assert!(err.contains("refusing to start as a replica"), "{err}");
    }
}
