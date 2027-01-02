//! Periodic purge of expired tombstones (soft-deleted instances).
//!
//! Every node runs a [`TombstoneSweeper`]: it drops tombstones older than
//! the effective `storage.tombstone_retention_secs` from memory. On a
//! primary or standalone node it also deletes snapshot files for instances
//! the engine no longer holds, so a later compaction pass can release the
//! WAL segments behind them and a restart does not bring the tombstone back.

use crate::metrics::Metrics;
use rstmdb_core::StateMachineEngine;
use rstmdb_storage::SnapshotStore;
use std::sync::Arc;
use std::time::Duration;

/// How often [`TombstoneSweeper::run`] sweeps.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Outcome of one [`TombstoneSweeper::sweep_once`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepResult {
    /// Tombstones removed from memory.
    pub purged: usize,
    /// Snapshot files deleted for instances the engine no longer holds.
    pub snapshots_removed: usize,
}

/// Purges tombstones once they are older than the retention window.
pub struct TombstoneSweeper {
    engine: Arc<StateMachineEngine>,
    store: Option<Arc<SnapshotStore>>,
    gate: Option<Arc<parking_lot::Mutex<()>>>,
    retention_secs: u64,
    metrics: Option<Arc<Metrics>>,
}

impl TombstoneSweeper {
    /// A sweeper that only purges memory (see [`Self::with_snapshot_store`]
    /// for the snapshot files too). `retention_secs == 0` disables it.
    pub fn new(engine: Arc<StateMachineEngine>, retention_secs: u64) -> Self {
        Self {
            engine,
            store: None,
            gate: None,
            retention_secs,
            metrics: None,
        }
    }

    /// Also delete snapshot files of purged instances, holding `gate` (the
    /// compaction gate) so a compaction pass or hot-backup staging never sees
    /// the store mid-change.
    pub fn with_snapshot_store(
        mut self,
        store: Arc<SnapshotStore>,
        gate: Arc<parking_lot::Mutex<()>>,
    ) -> Self {
        self.store = Some(store);
        self.gate = Some(gate);
        self
    }

    /// Count purged tombstones in `rstmdb_tombstones_purged_total`.
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// One sweep at wall-clock `now_ms`. No-op when retention is 0.
    pub fn sweep_once(&self, now_ms: i64) -> SweepResult {
        if self.retention_secs == 0 {
            return SweepResult::default();
        }
        let retention_ms =
            i64::try_from(self.retention_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let cutoff = now_ms.saturating_sub(retention_ms);

        let result = match (&self.store, &self.gate) {
            (Some(store), Some(gate)) => self.sweep_with_store(store, gate, cutoff),
            _ => SweepResult {
                purged: self.engine.purge_tombstones(cutoff),
                snapshots_removed: 0,
            },
        };

        if let Some(metrics) = &self.metrics {
            metrics.tombstones_purged_total.inc_by(result.purged as f64);
            if result.purged > 0 {
                // Don't leave the gauge stale until the next refresh.
                metrics.tombstones.set(self.engine.tombstone_count() as f64);
            }
        }
        if result.purged > 0 || result.snapshots_removed > 0 {
            tracing::info!(
                "Tombstone sweep: purged {} tombstones, removed {} snapshots",
                result.purged,
                result.snapshots_removed
            );
        }
        result
    }

    /// Primary/standalone sweep. The snapshot index drops expired tombstones
    /// (and any snapshot whose instance the engine no longer holds) *before*
    /// memory does: if the index write fails the tombstones stay, so an id is
    /// never reusable now yet resurrected from its snapshot after a restart.
    /// A crash between the two steps leaves exactly the purged state.
    fn sweep_with_store(
        &self,
        store: &SnapshotStore,
        gate: &parking_lot::Mutex<()>,
        cutoff: i64,
    ) -> SweepResult {
        // Like compaction: never rewrite the store once the WAL has detached
        // (the data dir may have been restored under a running server).
        if let Err(e) = self.engine.wal().check_writable() {
            tracing::warn!("Tombstone sweep skipped: {}", e);
            return SweepResult::default();
        }

        // Nothing to do (the usual case): don't take the compaction gate,
        // which would block COMPACT, SNAPSHOT_INSTANCE and BACKUP_BEGIN.
        if self.engine.expired_tombstones(cutoff).is_empty() && self.doomed(store, &[]).is_empty() {
            return SweepResult::default();
        }

        let _held = gate.lock();
        let expired = self.engine.expired_tombstones(cutoff);
        let doomed = self.doomed(store, &expired);

        // One batched delete keeps a mass expiry to a single index write
        // while the compaction gate is held.
        let mut snapshots_removed = 0;
        if !doomed.is_empty() {
            match store.delete_snapshots(&doomed) {
                Ok(removed) => snapshots_removed = removed,
                Err(e) => {
                    tracing::warn!(
                        "Tombstone sweep: failed to write snapshot index while deleting {} snapshots; \
                         keeping {} expired tombstones until the next sweep: {}",
                        doomed.len(),
                        expired.len(),
                        e
                    );
                    return SweepResult::default();
                }
            }
        }

        SweepResult {
            purged: self.engine.purge_tombstone_ids(&expired, cutoff),
            snapshots_removed,
        }
    }

    /// Snapshot ids to delete: those of `expired` tombstones, and any whose
    /// instance the engine no longer holds (an earlier sweep purged it and
    /// failed to delete the file, or a FLUSH_ALL cleared the engine).
    fn doomed(&self, store: &SnapshotStore, expired: &[String]) -> Vec<String> {
        let expired: std::collections::HashSet<&str> = expired.iter().map(String::as_str).collect();
        store
            .list_snapshots()
            .into_iter()
            .filter(|meta| {
                expired.contains(meta.instance_id.as_str())
                    || !self.engine.contains_instance(&meta.instance_id)
            })
            .map(|meta| meta.snapshot_id)
            .collect()
    }

    /// Sweeps every [`SWEEP_INTERVAL`] until `shutdown` fires.
    pub async fn run(self: Arc<Self>, mut shutdown: tokio::sync::broadcast::Receiver<()>) {
        let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    // The sweep takes locks and touches files; keep it off the
                    // async workers.
                    let sweeper = self.clone();
                    let swept = tokio::task::spawn_blocking(move || {
                        sweeper.sweep_once(rstmdb_core::now_ms())
                    })
                    .await;
                    if let Err(e) = swept {
                        tracing::error!("Tombstone sweep task failed: {}", e);
                    }
                }
                _ = shutdown.recv() => {
                    tracing::info!("Tombstone sweeper shutting down");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::{snapshot_and_compact, SnapshotMode};
    use crate::test_support::{machine, reopen, small_wal};
    use serde_json::json;
    use std::path::Path;

    fn open_store(dir: &Path) -> Arc<SnapshotStore> {
        Arc::new(SnapshotStore::open(dir.join("snapshots")).unwrap())
    }

    fn touch(engine: &StateMachineEngine, id: &str, n: usize) {
        for i in 0..n {
            engine
                .apply_event(id, "TOUCH", json!({"i": i}), None, None, None, None)
                .unwrap();
        }
    }

    /// Engine with machine `m` and instance `a`, created and then deleted.
    fn engine_with_tombstone(dir: &Path) -> Arc<StateMachineEngine> {
        let engine = Arc::new(StateMachineEngine::new(small_wal(dir)).unwrap());
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("a", "m", 1, json!({}), None)
            .unwrap();
        engine.delete_instance("a", None).unwrap();
        engine
    }

    fn instance(engine: &StateMachineEngine, id: &str) -> rstmdb_core::Instance {
        engine
            .instances_for_snapshot()
            .into_iter()
            .map(|(i, _)| i)
            .find(|i| i.id == id)
            .expect("instance present")
    }

    fn deleted_at(engine: &StateMachineEngine, id: &str) -> i64 {
        instance(engine, id)
            .deleted_at
            .expect("instance is deleted")
    }

    fn sweeper(
        engine: &Arc<StateMachineEngine>,
        store: &Arc<SnapshotStore>,
        retention_secs: u64,
    ) -> TombstoneSweeper {
        TombstoneSweeper::new(engine.clone(), retention_secs)
            .with_snapshot_store(store.clone(), Arc::new(parking_lot::Mutex::new(())))
    }

    /// Engine + store where `a` is a tombstone with a snapshot on disk.
    fn tombstone_with_snapshot(dir: &Path) -> (Arc<StateMachineEngine>, Arc<SnapshotStore>, i64) {
        let engine = engine_with_tombstone(dir);
        let store = open_store(dir);
        snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert!(store.get_snapshot_meta("a").is_some());
        let at = deleted_at(&engine, "a");
        (engine, store, at)
    }

    #[test]
    fn sweep_disabled_when_retention_zero() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = engine_with_tombstone(tmp.path());
        let store = open_store(tmp.path());

        let result = sweeper(&engine, &store, 0).sweep_once(i64::MAX);
        assert_eq!(result, SweepResult::default());
        assert!(engine.contains_instance("a"));
    }

    #[test]
    fn sweep_purges_and_removes_snapshot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (engine, store, at) = tombstone_with_snapshot(tmp.path());

        let result = sweeper(&engine, &store, 1).sweep_once(at + 1001);
        assert_eq!(
            result,
            SweepResult {
                purged: 1,
                snapshots_removed: 1
            }
        );
        assert!(!engine.contains_instance("a"));
        assert!(store.get_snapshot_meta("a").is_none());
    }

    #[test]
    fn sweep_before_window_keeps_everything() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (engine, store, at) = tombstone_with_snapshot(tmp.path());

        let result = sweeper(&engine, &store, 1).sweep_once(at + 999);
        assert_eq!(result, SweepResult::default());
        assert!(engine.contains_instance("a"));
        assert!(store.get_snapshot_meta("a").is_some());
    }

    #[test]
    fn sweep_with_huge_retention_does_not_panic() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (engine, store, _) = tombstone_with_snapshot(tmp.path());

        let result = sweeper(&engine, &store, u64::MAX).sweep_once(i64::MAX);
        assert_eq!(result, SweepResult::default());
        assert!(engine.contains_instance("a"));
    }

    #[test]
    fn sweep_after_flush_all_removes_stale_snapshots() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = Arc::new(StateMachineEngine::new(small_wal(tmp.path())).unwrap());
        let store = open_store(tmp.path());
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("b", "m", 1, json!({}), None)
            .unwrap();
        snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert!(store.get_snapshot_meta("b").is_some());
        engine.flush_all().unwrap();

        let result = sweeper(&engine, &store, 1).sweep_once(rstmdb_core::now_ms());
        assert_eq!(result.snapshots_removed, 1);
        assert_eq!(result.purged, 0);
        assert!(store.get_snapshot_meta("b").is_none());
    }

    #[test]
    fn restart_after_purge_and_compaction_does_not_resurrect() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = Arc::new(StateMachineEngine::new(small_wal(tmp.path())).unwrap());
        let store = open_store(tmp.path());
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("a", "m", 1, json!({}), None)
            .unwrap();
        let create_offset = instance(&engine, "a").last_wal_offset;
        engine.delete_instance("a", None).unwrap();
        engine
            .create_instance("busy", "m", 1, json!({}), None)
            .unwrap();
        touch(&engine, "busy", 2000);

        snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        let at = deleted_at(&engine, "a");
        let result = sweeper(&engine, &store, 1).sweep_once(at + 1001);
        assert_eq!(result.purged, 1);
        touch(&engine, "busy", 200);
        snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();

        let create_segment = rstmdb_wal::WalOffset::from_u64(create_offset).segment_id();
        assert!(
            engine.wal().segment_ids()[0] > create_segment,
            "segment holding a's create is still in the WAL"
        );

        drop(engine);
        drop(store);
        let engine = Arc::new(reopen(tmp.path()));
        assert!(!engine.contains_instance("a"));
        assert!(engine.contains_instance("busy"));
    }

    /// A purge is not durable until compaction drops the delete from the WAL,
    /// so a restart before that brings the tombstone back. It keeps its
    /// original delete time (carried by the WAL entry), so it is purged again
    /// on the next sweep rather than after a fresh retention window.
    #[test]
    fn restart_with_wal_resurrects_tombstone_with_original_delete_time() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = engine_with_tombstone(tmp.path());
        let store = open_store(tmp.path());
        let at = deleted_at(&engine, "a");
        let result = sweeper(&engine, &store, 1).sweep_once(at + 1000);
        assert_eq!(result.purged, 1);

        drop(engine);
        drop(store);
        let engine = Arc::new(reopen(tmp.path()));
        let store = open_store(tmp.path());
        assert!(engine.contains_instance("a"));
        let resurrected = instance(&engine, "a");
        assert!(resurrected.is_deleted());
        assert_eq!(
            resurrected.deleted_at,
            Some(at),
            "replay restarted the clock"
        );

        assert_eq!(sweeper(&engine, &store, 1).sweep_once(at + 1000).purged, 1);
        assert!(!engine.contains_instance("a"));
    }

    #[test]
    fn sweep_updates_metrics() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (engine, store, at) = tombstone_with_snapshot(tmp.path());
        let metrics = Arc::new(Metrics::new().unwrap());
        metrics.tombstones.set(1.0);

        let result = sweeper(&engine, &store, 1)
            .with_metrics(metrics.clone())
            .sweep_once(at + 1001);
        assert_eq!(result.purged, 1);
        assert_eq!(metrics.tombstones_purged_total.get(), 1.0);
        assert_eq!(
            metrics.tombstones.get(),
            0.0,
            "gauge stale until the next refresh"
        );
    }

    #[test]
    fn replica_sweep_without_store_purges_memory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = engine_with_tombstone(tmp.path());
        let at = deleted_at(&engine, "a");

        let result = TombstoneSweeper::new(engine.clone(), 1).sweep_once(at + 1001);
        assert_eq!(
            result,
            SweepResult {
                purged: 1,
                snapshots_removed: 0
            }
        );
        assert!(!engine.contains_instance("a"));
    }

    #[test]
    fn sweep_removes_many_orphans_in_one_batch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = Arc::new(StateMachineEngine::new(small_wal(tmp.path())).unwrap());
        let store = open_store(tmp.path());
        engine.put_machine("m", 1, &machine()).unwrap();
        for i in 0..50 {
            let id = format!("t{i}");
            engine
                .create_instance(&id, "m", 1, json!({}), None)
                .unwrap();
            engine.delete_instance(&id, None).unwrap();
        }
        engine
            .create_instance("live", "m", 1, json!({}), None)
            .unwrap();
        snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert_eq!(store.snapshot_count(), 51);

        let writes = store.index_writes();
        let result = sweeper(&engine, &store, 1).sweep_once(rstmdb_core::now_ms() + 1001);
        assert_eq!(
            store.index_writes() - writes,
            1,
            "one index write per sweep"
        );
        assert_eq!(
            result,
            SweepResult {
                purged: 50,
                snapshots_removed: 50
            }
        );
        assert_eq!(store.snapshot_count(), 1);
        assert!(store.get_snapshot_meta("live").is_some());

        drop(engine);
        drop(store);
        let store = open_store(tmp.path());
        let state = store.load_recovery_state().unwrap();
        assert_eq!(state.snapshots.len(), 1);
        assert_eq!(state.snapshots[0].instance_id, "live");
    }

    /// Bound for real-time waits on `run`; its next tick is 60s away, so
    /// finishing within this proves the behaviour under test.
    const RUN_WAIT: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn run_returns_after_shutdown() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = engine_with_tombstone(tmp.path());
        let store = open_store(tmp.path());
        let (tx, rx) = tokio::sync::broadcast::channel(1);
        let task = tokio::spawn(Arc::new(sweeper(&engine, &store, 3600)).run(rx));

        // Let the immediate first tick's sweep run, so shutdown arrives while
        // `run` waits for the next tick.
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(()).unwrap();
        tokio::time::timeout(RUN_WAIT, task)
            .await
            .expect("run did not stop after shutdown")
            .unwrap();
        // Retention is an hour: the sweep kept the tombstone.
        assert!(engine.contains_instance("a"));
    }

    #[tokio::test]
    async fn run_sweeps_on_first_tick() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (engine, store, at) = tombstone_with_snapshot(tmp.path());
        // Retention is 1s: wait until the tombstone is past it, so the first
        // tick (which fires immediately) must purge it.
        while rstmdb_core::now_ms() < at + 1000 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let (tx, rx) = tokio::sync::broadcast::channel(1);
        let task = tokio::spawn(Arc::new(sweeper(&engine, &store, 1)).run(rx));
        let deadline = tokio::time::Instant::now() + RUN_WAIT;
        while engine.contains_instance("a") || store.get_snapshot_meta("a").is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "first tick did not sweep"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        tx.send(()).unwrap();
        tokio::time::timeout(RUN_WAIT, task)
            .await
            .expect("run did not stop after shutdown")
            .unwrap();
    }

    /// Replaces snapshots/index.json with a non-empty directory so the index
    /// cannot be rewritten (a stand-in for ENOSPC/EIO). Returns an undo.
    fn block_index(dir: &Path) -> impl FnOnce() {
        let index = dir.join("snapshots/index.json");
        let bytes = std::fs::read(&index).unwrap();
        std::fs::remove_file(&index).unwrap();
        std::fs::create_dir(&index).unwrap();
        std::fs::write(index.join("blocker"), b"x").unwrap();
        move || {
            std::fs::remove_dir_all(&index).unwrap();
            std::fs::write(&index, bytes).unwrap();
        }
    }

    /// If the snapshot index cannot be written, the tombstone stays in
    /// memory: purging it would let the id be reused now, while a restart
    /// would bring the tombstone back from its snapshot.
    #[test]
    fn failed_index_write_keeps_tombstone_in_memory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (engine, store, at) = tombstone_with_snapshot(tmp.path());
        let sweeper = sweeper(&engine, &store, 1);

        let unblock = block_index(tmp.path());
        assert_eq!(sweeper.sweep_once(at + 1001), SweepResult::default());
        assert!(
            engine.contains_instance("a"),
            "purged with its snapshot still indexed"
        );
        assert!(store.get_snapshot_meta("a").is_some());

        unblock();
        assert_eq!(
            sweeper.sweep_once(at + 1001),
            SweepResult {
                purged: 1,
                snapshots_removed: 1
            }
        );
        assert!(!engine.contains_instance("a"));
        assert!(reopen(tmp.path()).get_instance("a").is_err());
    }

    /// Once the WAL has detached (its directory was replaced under a running
    /// server), the sweeper must not rewrite the snapshot store, as
    /// compaction and SNAPSHOT_INSTANCE already refuse to.
    #[test]
    fn sweep_leaves_store_alone_when_wal_detached() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (engine, store, at) = tombstone_with_snapshot(tmp.path());
        let index_before = std::fs::read(tmp.path().join("snapshots/index.json")).unwrap();

        let wal_dir = tmp.path().join("wal");
        std::fs::remove_dir_all(&wal_dir).unwrap();
        std::fs::create_dir(&wal_dir).unwrap();

        assert_eq!(
            sweeper(&engine, &store, 1).sweep_once(at + 1001),
            SweepResult::default()
        );
        assert!(store.get_snapshot_meta("a").is_some());
        assert_eq!(
            std::fs::read(tmp.path().join("snapshots/index.json")).unwrap(),
            index_before
        );
    }

    /// A sweep with nothing to purge must not take the compaction gate:
    /// it would block COMPACT, SNAPSHOT_INSTANCE and BACKUP_BEGIN every
    /// minute for nothing.
    #[test]
    fn idle_sweep_does_not_take_the_gate() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (engine, store, at) = tombstone_with_snapshot(tmp.path());
        let gate = Arc::new(parking_lot::Mutex::new(()));
        let sweeper =
            Arc::new(TombstoneSweeper::new(engine, 1).with_snapshot_store(store, gate.clone()));

        let held = gate.lock();
        let (tx, rx) = std::sync::mpsc::channel();
        let s = sweeper.clone();
        std::thread::spawn(move || tx.send(s.sweep_once(at + 999)).unwrap());
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        assert_eq!(
            result.expect("an idle sweep waited for the compaction gate"),
            SweepResult::default()
        );
    }
}
