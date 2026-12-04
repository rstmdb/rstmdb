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
    /// A sweeper that only purges memory (replica mode). `retention_secs == 0`
    /// disables it.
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

        let _held = self.gate.as_ref().map(|g| g.lock());
        let purged = self.engine.purge_tombstones(cutoff);

        // Any snapshot for an instance the engine no longer holds is stale:
        // the tombstone was just purged, or an earlier pass purged it and
        // failed to delete the file, or a FLUSH_ALL cleared the engine.
        // One batched delete keeps a mass expiry to a single index write
        // while the compaction gate is held.
        let mut snapshots_removed = 0;
        if let Some(store) = &self.store {
            let orphans: Vec<String> = store
                .list_snapshots()
                .into_iter()
                .filter(|meta| !self.engine.contains_instance(&meta.instance_id))
                .map(|meta| meta.snapshot_id)
                .collect();
            if !orphans.is_empty() {
                match store.delete_snapshots(&orphans) {
                    Ok(removed) => snapshots_removed = removed,
                    Err(e) => tracing::warn!(
                        "Tombstone sweep: failed to write snapshot index while deleting {} stale snapshots (retried next sweep): {}",
                        orphans.len(),
                        e
                    ),
                }
            }
        }

        if let Some(metrics) = &self.metrics {
            metrics.tombstones_purged_total.inc_by(purged as f64);
        }
        if purged > 0 || snapshots_removed > 0 {
            tracing::info!(
                "Tombstone sweep: purged {} tombstones, removed {} snapshots",
                purged,
                snapshots_removed
            );
        }

        SweepResult {
            purged,
            snapshots_removed,
        }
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

    #[test]
    fn restart_with_wal_resurrects_tombstone_then_repurges() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = engine_with_tombstone(tmp.path());
        let store = open_store(tmp.path());
        let at = deleted_at(&engine, "a");
        let result = sweeper(&engine, &store, 1).sweep_once(at + 1000);
        assert_eq!(result.purged, 1);

        drop(engine);
        drop(store);
        let reopen_time = rstmdb_core::now_ms();
        let engine = Arc::new(reopen(tmp.path()));
        let store = open_store(tmp.path());
        assert!(engine.contains_instance("a"));
        let resurrected = instance(&engine, "a");
        assert!(resurrected.is_deleted());
        let at = resurrected.deleted_at.unwrap();
        assert!(at >= reopen_time, "replay must restamp deleted_at");

        let sweeper = sweeper(&engine, &store, 1);
        assert_eq!(sweeper.sweep_once(reopen_time - 1), SweepResult::default());
        assert!(engine.contains_instance("a"));
        assert_eq!(sweeper.sweep_once(at + 1000).purged, 1);
        assert!(!engine.contains_instance("a"));
    }

    #[test]
    fn sweep_updates_metrics() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (engine, store, at) = tombstone_with_snapshot(tmp.path());
        let metrics = Arc::new(Metrics::new().unwrap());

        let result = sweeper(&engine, &store, 1)
            .with_metrics(metrics.clone())
            .sweep_once(at + 1001);
        assert_eq!(result.purged, 1);
        assert_eq!(metrics.tombstones_purged_total.get(), 1.0);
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

        let result = sweeper(&engine, &store, 1).sweep_once(rstmdb_core::now_ms() + 1001);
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
}
