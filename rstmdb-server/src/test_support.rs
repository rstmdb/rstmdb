//! Helpers shared by the server crate's unit tests.

use rstmdb_core::StateMachineEngine;
use rstmdb_storage::SnapshotStore;
use rstmdb_wal::{FsyncPolicy, WalConfig};
use std::path::Path;

/// WAL under `dir/wal` with tiny segments, so tests roll many of them.
pub(crate) fn small_wal(dir: &Path) -> WalConfig {
    WalConfig::new(dir.join("wal"))
        .with_segment_size(4096)
        .with_fsync_policy(FsyncPolicy::EveryWrite)
}

/// Restarts an engine from `dir/snapshots` plus the WAL under `dir/wal`.
pub(crate) fn reopen(dir: &Path) -> StateMachineEngine {
    let store = SnapshotStore::open(dir.join("snapshots")).unwrap();
    StateMachineEngine::new_with_recovery(small_wal(dir), store.load_recovery_state().unwrap())
        .unwrap()
}

/// Two-state machine: `GO` moves a -> b, `TOUCH` returns to a from either.
pub(crate) fn machine() -> serde_json::Value {
    serde_json::json!({
        "states": ["a", "b"],
        "initial": "a",
        "transitions": [
            {"from": "a", "event": "GO", "to": "b"},
            {"from": ["a", "b"], "event": "TOUCH", "to": "a"}
        ]
    })
}
