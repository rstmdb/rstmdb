//! Automatic compaction manager.

use crate::config::CompactionConfig;
use rstmdb_core::instance::InstanceSnapshot;
use rstmdb_core::StateMachineEngine;
use rstmdb_storage::{SnapshotStore, StorageError};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Which instances a snapshot pass writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotMode {
    /// Instances with no snapshot or whose state advanced since the last one.
    Changed,
    /// Only instances that have no snapshot yet.
    MissingOnly,
}

/// Outcome of [`snapshot_and_compact`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SnapshotPass {
    pub snapshots_created: usize,
    pub segments_deleted: usize,
    /// Offset segments were compacted before (`None`: empty WAL).
    pub boundary: Option<u64>,
    /// The boundary the pass would have used without the replica floor, when
    /// the floor lowered it.
    pub held_back_by_replica_from: Option<u64>,
}

/// Snapshots a pass holds in memory before writing them (and syncing the
/// WAL they cover once for all of them).
const SNAPSHOT_CHUNK: usize = 256;

/// Lowest WAL offset any connected replica still needs, with the id of the
/// replica holding it; `None` when no replica is connected. See
/// `ReplicationManager::compaction_floor_source`.
pub type ReplicaFloorSource = Arc<dyn Fn() -> Option<(String, u64)> + Send + Sync>;

/// Lowest offset of this node's own WAL its replication cursor still needs
/// (replica only); see `replication::cursor::cursor_compaction_floor`.
pub type CursorFloorSource = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// Persists durable state, then deletes WAL segments recovery no longer needs.
///
/// Order matters for crash safety:
/// 1. the WAL head is taken once in-flight writes have reached memory,
/// 2. all machine definitions are written to the snapshot store,
/// 3. instances are snapshotted — soft-deleted ones as tombstones, each with
///    its idempotency cache,
/// 4. only if every write succeeded, segments entirely before the boundary
///    are deleted.
///
/// The boundary starts at the head from step 1 (entries after it may be in no
/// snapshot) and is lowered to:
/// - the snapshot offset of every instance whose snapshot is older than its
///   in-memory state (a `MissingOnly` pass leaves those), since recovery
///   replays its entries after that offset;
/// - the offset of every store snapshot whose id the scan did not visit,
///   for the same reason;
/// - the last FLUSH_ALL marker while the store still holds a snapshot or
///   machines.json at or before it, since only the marker tells recovery to
///   ignore them;
/// - `replica_floor()`, evaluated right before deleting, so segments a
///   replica still has to read are kept.
///
/// An instance whose snapshot is current does not hold the boundary back, so
/// idle instances and tombstones no longer pin the WAL.
///
/// Any failure aborts the pass before step 4, so nothing that recovery needs
/// is ever removed from the WAL.
pub fn snapshot_and_compact(
    engine: &StateMachineEngine,
    store: &SnapshotStore,
    mode: SnapshotMode,
    replica_floor: impl Fn() -> Option<u64>,
) -> Result<SnapshotPass, StorageError> {
    snapshot_and_compact_with(engine, store, mode, replica_floor, || {})
}

/// [`snapshot_and_compact`] with a hook run after machines are persisted and
/// before instances are snapshotted, so tests can write to the WAL mid-pass.
fn snapshot_and_compact_with(
    engine: &StateMachineEngine,
    store: &SnapshotStore,
    mode: SnapshotMode,
    replica_floor: impl Fn() -> Option<u64>,
    after_machines: impl FnOnce(),
) -> Result<SnapshotPass, StorageError> {
    // Fail closed before touching the snapshot store or WAL segments.
    engine.wal().check_writable()?;

    let mut pass = SnapshotPass::default();

    // WAL head before anything is persisted, once every write already in the
    // WAL is also in memory (so step 2 and 3 see it). Entries appended during
    // the pass (a PUT_MACHINE after machines.json is written, a
    // CREATE_INSTANCE the instance scan already passed) are in no snapshot, so
    // they must survive even if every snapshot taken below is later.
    let head = engine.quiesced_wal_head();
    // A snapshot must not be durable ahead of the WAL entries it covers:
    // after a power loss the WAL would restart below its offset, and new
    // entries landing there would later be skipped as covered. Sync once
    // now; an instance written after this is synced again before its
    // snapshot (below).
    engine.wal().sync()?;
    let mut synced_below = head.unwrap_or(0);

    store.save_machines(&engine.machine_records()?, head.unwrap_or(0))?;
    after_machines();

    // No WAL head means an empty WAL: nothing to compact.
    let mut boundary = head;
    let mut lower = |offset: u64| boundary = boundary.map(|b| b.min(offset));

    // Snapshots are staged in chunks and committed together at the end: one
    // index write and one directory sync per pass, and one WAL sync per
    // chunk rather than per instance. Until the commit no staged snapshot is
    // visible, so a failure anywhere leaves the store as it was.
    let mut batch = store.batch();
    let mut chunk: Vec<InstanceSnapshot> = Vec::with_capacity(SNAPSHOT_CHUNK);
    let mut stage_chunk = |chunk: &mut Vec<InstanceSnapshot>| -> Result<(), StorageError> {
        let newest = chunk.iter().map(|s| s.wal_offset).max();
        if newest.is_some_and(|o| o >= synced_below) {
            engine.wal().sync()?;
            synced_below = engine.wal().latest_offset().map_or(0, |o| o.as_u64());
        }
        batch.stage_all(chunk)?;
        chunk.clear();
        Ok(())
    };

    let mut visited = std::collections::HashSet::new();
    for (instance, idempotency) in engine.instances_for_snapshot() {
        visited.insert(instance.id.clone());
        // Offset covered by the snapshot this instance has after this pass.
        let covered = match (store.get_snapshot_meta(&instance.id), mode) {
            (Some(meta), SnapshotMode::Changed) if instance.local_offset() <= meta.wal_offset => {
                meta.wal_offset
            }
            (Some(meta), SnapshotMode::MissingOnly) => meta.wal_offset,
            _ => {
                let snapshot_id = format!("snap-{}", uuid::Uuid::new_v4());
                let snapshot = InstanceSnapshot::from_instance(&instance, snapshot_id)
                    .with_idempotency(idempotency);
                let offset = snapshot.wal_offset;
                chunk.push(snapshot);
                if chunk.len() >= SNAPSHOT_CHUNK {
                    stage_chunk(&mut chunk)?;
                }
                pass.snapshots_created += 1;
                offset
            }
        };
        // Recovery replays this instance's entries after `covered`; if the
        // snapshot trails memory, those entries are its only durable record.
        if covered < instance.local_offset() {
            lower(covered);
        }
    }
    stage_chunk(&mut chunk)?;
    batch.commit()?;

    // A store snapshot the scan did not visit (its id left memory, or the
    // scan raced a write that swapped the map entry) is what recovery loads
    // for that id, replaying the entries after it; keep them.
    for meta in store.list_snapshots() {
        if !visited.contains(&meta.instance_id) {
            lower(meta.wal_offset);
        }
    }

    if let Some(flush) = engine.last_flush_offset() {
        // `<= Some(flush)` would be wrong: None (no file) orders before Some.
        let stale_files = store.min_wal_offset().is_some_and(|m| m <= flush)
            || store.machines_wal_offset().is_some_and(|m| m <= flush);
        if stale_files {
            lower(flush);
        }
    }

    if let Some(floor) = replica_floor() {
        if let Some(b) = boundary.filter(|b| floor < *b) {
            pass.held_back_by_replica_from = Some(b);
            boundary = Some(floor);
        }
    }

    pass.boundary = boundary;
    if let Some(before) = boundary {
        pass.segments_deleted = engine
            .wal()
            .compact_before(rstmdb_wal::WalOffset::from_u64(before))?;
    }

    Ok(pass)
}

/// [`snapshot_and_compact`] bounded by the connected replicas `replicas`
/// reports (none if `None`). Warns, naming the replica, when that kept WAL
/// segments the pass would otherwise have deleted.
pub fn snapshot_and_compact_for_replicas(
    engine: &StateMachineEngine,
    store: &SnapshotStore,
    mode: SnapshotMode,
    replicas: Option<&ReplicaFloorSource>,
) -> Result<SnapshotPass, StorageError> {
    let holder = std::cell::Cell::new(None);
    let pass = snapshot_and_compact(engine, store, mode, || {
        let (replica_id, floor) = replicas.and_then(|source| source())?;
        holder.set(Some(replica_id));
        Some(floor)
    })?;
    let (Some(boundary), Some(replica_id)) = (pass.held_back_by_replica_from, holder.take()) else {
        return Ok(pass);
    };
    // The boundary was lowered to the floor; a floor in the same segment as
    // the boundary it replaced kept nothing extra.
    let floor = pass.boundary.unwrap_or_default();
    let segment = |o: u64| rstmdb_wal::WalOffset::from_u64(o).segment_id();
    if segment(floor) < segment(boundary) {
        tracing::warn!(
            "Compaction kept WAL segments from offset {} for replica {}, the slowest \
             connected replica; without it the boundary would be {}",
            floor,
            replica_id,
            boundary
        );
    } else {
        tracing::debug!(
            "Replica {} lowered the compaction boundary from {} to {} within one segment",
            replica_id,
            boundary,
            floor
        );
    }
    Ok(pass)
}

/// Manages automatic WAL compaction.
pub struct CompactionManager {
    engine: Arc<StateMachineEngine>,
    snapshot_store: Arc<SnapshotStore>,
    config: CompactionConfig,
    events_since_compact: AtomicU64,
    last_compact: parking_lot::Mutex<Instant>,
    shutdown: AtomicBool,
    notify: Notify,
    compaction_gate: std::sync::OnceLock<Arc<parking_lot::Mutex<()>>>,
    replica_floor: std::sync::OnceLock<ReplicaFloorSource>,
    cursor_floor: std::sync::OnceLock<CursorFloorSource>,
}

impl CompactionManager {
    /// Creates a new compaction manager.
    pub fn new(
        engine: Arc<StateMachineEngine>,
        snapshot_store: Arc<SnapshotStore>,
        config: CompactionConfig,
    ) -> Self {
        Self {
            engine,
            snapshot_store,
            config,
            events_since_compact: AtomicU64::new(0),
            last_compact: parking_lot::Mutex::new(Instant::now()),
            shutdown: AtomicBool::new(false),
            notify: Notify::new(),
            compaction_gate: std::sync::OnceLock::new(),
            replica_floor: std::sync::OnceLock::new(),
            cursor_floor: std::sync::OnceLock::new(),
        }
    }

    /// Keeps WAL segments connected replicas still need: every pass stops
    /// at the offset `floor` reports (primary only). Set once.
    pub fn set_replica_floor(&self, floor: ReplicaFloorSource) {
        let _ = self.replica_floor.set(floor);
    }

    /// Keeps the WAL records a replica's stored replication cursor resumes
    /// from: every pass stops at the offset `floor` reports (replica only).
    /// Set once.
    pub fn set_cursor_floor(&self, floor: CursorFloorSource) {
        let _ = self.cursor_floor.set(floor);
    }

    /// Shares a mutex with hot-backup staging so the two never overlap:
    /// staging holds the gate while copying WAL segments/snapshots, and
    /// compaction holds it while mutating them.
    pub fn set_compaction_gate(&self, gate: Arc<parking_lot::Mutex<()>>) {
        let _ = self.compaction_gate.set(gate);
    }

    /// Records that an event occurred (for event-based compaction).
    pub fn record_event(&self) {
        if self.config.is_disabled() {
            return;
        }

        let count = self.events_since_compact.fetch_add(1, Ordering::Relaxed) + 1;

        // Check if we should trigger compaction
        if self.config.events_threshold > 0 && count >= self.config.events_threshold {
            self.notify.notify_one();
        }
    }

    /// Checks if compaction should run based on current conditions.
    fn should_compact(&self) -> bool {
        if self.config.is_disabled() || self.engine.wal().is_detached() {
            return false;
        }

        // Check minimum interval
        let last = *self.last_compact.lock();
        if last.elapsed() < self.config.min_interval() {
            return false;
        }

        // Check events threshold
        if self.config.events_threshold > 0 {
            let events = self.events_since_compact.load(Ordering::Relaxed);
            if events >= self.config.events_threshold {
                return true;
            }
        }

        // Check size threshold
        if self.config.size_threshold() > 0 {
            let wal_size = self.engine.wal().total_size();
            if wal_size >= self.config.size_threshold() {
                return true;
            }
        }

        false
    }

    /// Runs compaction.
    fn run_compaction(&self) -> CompactionResult {
        // Hold the shared gate (if any) for the duration of the compaction
        // pass so hot-backup staging can't observe a WAL/snapshot mid-mutate.
        let _held = self.compaction_gate.get().map(|g| g.lock());

        let mut result = CompactionResult::default();

        let outcome = match self.cursor_floor.get() {
            Some(floor) => snapshot_and_compact(
                &self.engine,
                &self.snapshot_store,
                SnapshotMode::Changed,
                || floor(),
            ),
            None => snapshot_and_compact_for_replicas(
                &self.engine,
                &self.snapshot_store,
                SnapshotMode::Changed,
                self.replica_floor.get(),
            ),
        };
        match outcome {
            Ok(pass) => {
                result.snapshots_created = pass.snapshots_created;
                result.segments_deleted = pass.segments_deleted;
            }
            Err(e) => {
                // Nothing was deleted from the WAL; retry on the next trigger.
                tracing::error!("Compaction aborted, WAL left intact: {}", e);
            }
        }

        // Reset counters
        self.events_since_compact.store(0, Ordering::Relaxed);
        *self.last_compact.lock() = Instant::now();

        result
    }

    /// Runs the compaction loop (call from a background task).
    pub async fn run(&self) {
        if self.config.is_disabled() {
            tracing::info!("Automatic compaction is disabled");
            return;
        }

        tracing::info!(
            "Compaction manager started (events_threshold={}, size_threshold_mb={})",
            self.config.events_threshold,
            self.config.size_threshold_mb
        );

        let check_interval = Duration::from_secs(10);

        loop {
            // Wait for notification or timeout
            tokio::select! {
                _ = self.notify.notified() => {}
                _ = tokio::time::sleep(check_interval) => {}
            }

            if self.shutdown.load(Ordering::Relaxed) {
                break;
            }

            if self.should_compact() {
                tracing::debug!("Starting automatic compaction");
                // A pass can take seconds (one fsync per snapshot): keep
                // this worker's other tasks running meanwhile.
                let result = crate::blocking::off_runtime(|| self.run_compaction());
                tracing::info!(
                    "Auto-compaction complete: {} snapshots, {} segments deleted",
                    result.snapshots_created,
                    result.segments_deleted
                );
            }
        }

        tracing::info!("Compaction manager stopped");
    }

    /// Test-only wrapper around the private sync compaction pass.
    #[cfg(test)]
    pub fn run_once_for_test(&self) {
        self.run_compaction();
    }

    /// Signals the compaction manager to shut down.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.notify.notify_one();
    }

    /// Returns compaction statistics.
    pub fn stats(&self) -> CompactionStats {
        CompactionStats {
            events_since_compact: self.events_since_compact.load(Ordering::Relaxed),
            last_compact: self.last_compact.lock().elapsed(),
        }
    }
}

/// Result of a compaction run.
#[derive(Debug, Default)]
pub struct CompactionResult {
    pub snapshots_created: usize,
    pub segments_deleted: usize,
}

/// Compaction statistics.
#[derive(Debug)]
pub struct CompactionStats {
    pub events_since_compact: u64,
    pub last_compact: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{machine, reopen, small_wal};
    use rstmdb_storage::SnapshotStore;
    use rstmdb_wal::{FsyncPolicy, WalConfig};

    fn build_manager(tmp: &std::path::Path) -> CompactionManager {
        let engine = Arc::new(
            StateMachineEngine::new(
                WalConfig::new(tmp.join("wal")).with_fsync_policy(FsyncPolicy::EveryWrite),
            )
            .unwrap(),
        );
        let snapshot_store = Arc::new(SnapshotStore::open(tmp.join("snapshots")).unwrap());
        CompactionManager::new(engine, snapshot_store, CompactionConfig::default())
    }

    /// A pass writes the snapshot index once however many instances it
    /// snapshots: one write per instance made a pass quadratic, and a first
    /// pass over a few thousand instances took minutes.
    #[test]
    fn pass_writes_the_snapshot_index_once() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        engine.put_machine("m", 1, &machine()).unwrap();
        for i in 0..50 {
            engine
                .create_instance(&format!("i-{i}"), "m", 1, serde_json::json!({}), None)
                .unwrap();
        }
        let before = store.index_writes();
        let pass = snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert_eq!(pass.snapshots_created, 50);
        assert_eq!(store.index_writes() - before, 1);
        assert_eq!(store.snapshot_count(), 50);

        // A second pass with nothing changed writes nothing.
        let pass = snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert_eq!(pass.snapshots_created, 0);
        assert_eq!(store.index_writes() - before, 1);
    }

    /// Regression: before durable recovery, compaction deleted WAL segments
    /// that held machine definitions and instances, and a restart lost them.
    #[test]
    fn compaction_then_restart_preserves_state_and_idempotency() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let definition = json!({
            "states": ["a", "b"],
            "initial": "a",
            "transitions": [
                {"from": "a", "event": "GO", "to": "b"},
                {"from": ["a", "b"], "event": "TOUCH", "to": "a"}
            ]
        });

        let first_pay_offset;
        {
            let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
            let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
            engine.put_machine("m", 1, &definition).unwrap();
            engine
                .create_instance("keep", "m", 1, json!({"x": 1}), Some("create-keep"))
                .unwrap();
            engine
                .create_instance("gone", "m", 1, json!({}), None)
                .unwrap();
            engine
                .create_instance("hot", "m", 1, json!({}), None)
                .unwrap();
            first_pay_offset = engine
                .apply_event(
                    "keep",
                    "GO",
                    json!({"paid": true}),
                    None,
                    None,
                    Some("e-1"),
                    Some("pay"),
                )
                .unwrap()
                .wal_offset;
            // Roll many segments so the early ones become deletable.
            let blob = "x".repeat(1500);
            for i in 0..40 {
                engine
                    .apply_event(
                        "hot",
                        "TOUCH",
                        json!({"blob": blob, "i": i}),
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
            }
            // Advance every instance past the early segments.
            engine.delete_instance("gone", None).unwrap();
            engine
                .apply_event("keep", "TOUCH", json!({}), None, None, None, None)
                .unwrap();

            let pass =
                snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
            assert!(
                pass.segments_deleted > 0,
                "test must actually delete segments"
            );
        }

        // Restart: recover from the snapshot store + remaining WAL.
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        let recovery = store.load_recovery_state().unwrap();
        let engine =
            StateMachineEngine::new_with_recovery(small_wal(tmp.path()), recovery).unwrap();

        assert!(
            engine.get_machine("m", 1).is_ok(),
            "machine definition lost"
        );
        let keep = engine.get_instance("keep").unwrap();
        assert_eq!(keep.state, "a");
        assert_eq!(keep.ctx, json!({"x": 1, "paid": true}));
        assert_eq!(engine.get_instance("hot").unwrap().state, "a");
        assert!(
            engine.get_instance("gone").is_err(),
            "deleted instance resurrected"
        );

        let retry = engine
            .apply_event(
                "keep",
                "GO",
                json!({"paid": true}),
                None,
                None,
                None,
                Some("pay"),
            )
            .unwrap();
        assert!(!retry.applied);
        assert_eq!(retry.wal_offset, first_pay_offset);
        assert!(engine
            .create_instance("keep", "m", 1, json!({"x": 1}), Some("create-keep"))
            .is_ok());
    }

    /// FLUSH_ALL, new data, compaction, restart: only the new data exists.
    #[test]
    fn flush_then_compaction_then_restart_keeps_new_data() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let def = json!({"states": ["a"], "initial": "a", "transitions": []});
        {
            let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
            let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
            engine.put_machine("old", 1, &def).unwrap();
            engine
                .create_instance("gone", "old", 1, json!({}), None)
                .unwrap();
            snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();

            engine.flush_all().unwrap();
            store.clear().unwrap();

            engine.put_machine("new", 1, &def).unwrap();
            engine
                .create_instance("x", "new", 1, json!({"v": 1}), None)
                .unwrap();
            snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        }

        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        let engine = StateMachineEngine::new_with_recovery(
            small_wal(tmp.path()),
            store.load_recovery_state().unwrap(),
        )
        .unwrap();
        assert_eq!(engine.list_instance_ids(), vec!["x".to_string()]);
        assert!(engine.get_machine("new", 1).is_ok());
        assert!(engine.get_machine("old", 1).is_err());
    }

    /// Crash after the FlushAll marker but before the store was cleared:
    /// recovery ignores the stale store, discard_before removes it, and a
    /// second restart gives the same result.
    #[test]
    fn crash_before_store_clear_recovers_flushed_state_twice() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let def = json!({"states": ["a"], "initial": "a", "transitions": []});
        {
            let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
            let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
            engine.put_machine("old", 1, &def).unwrap();
            engine
                .create_instance("gone", "old", 1, json!({}), None)
                .unwrap();
            snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
            engine.flush_all().unwrap();
            // "Crash": store.clear() never runs.
        }

        for restart in 0..2 {
            let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
            let engine = StateMachineEngine::new_with_recovery(
                small_wal(tmp.path()),
                store.load_recovery_state().unwrap(),
            )
            .unwrap();
            assert_eq!(engine.instance_count(), 0, "restart {restart}");
            assert!(engine.get_machine("old", 1).is_err(), "restart {restart}");

            let f = engine.last_flush_offset().expect("marker must be found");
            store.discard_before(f).unwrap();
            assert_eq!(store.snapshot_count(), 0, "restart {restart}");
            assert!(
                store.load_machines().unwrap().is_empty(),
                "restart {restart}"
            );
        }
    }

    /// Regression: WAL entries written while a pass runs are in neither
    /// machines.json nor any snapshot, so compaction must not delete them even
    /// if every snapshot ends up in a later segment.
    #[test]
    fn compaction_keeps_entries_written_during_the_pass() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let definition = json!({
            "states": ["a"],
            "initial": "a",
            "transitions": [{"from": "a", "event": "TOUCH", "to": "a"}]
        });
        let touch_many = |engine: &StateMachineEngine| {
            let blob = "x".repeat(1500);
            for i in 0..20 {
                engine
                    .apply_event(
                        "hot",
                        "TOUCH",
                        json!({"blob": blob, "i": i}),
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
            }
        };

        {
            let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
            let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
            engine.put_machine("m", 1, &definition).unwrap();
            engine
                .create_instance("hot", "m", 1, json!({}), None)
                .unwrap();
            // History before the pass, so there is something to compact.
            touch_many(&engine);

            let pass = snapshot_and_compact_with(
                &engine,
                &store,
                SnapshotMode::Changed,
                || None,
                || {
                    // Lands after machines.json was written...
                    engine.put_machine("late", 1, &definition).unwrap();
                    // ...and every snapshot taken next is several segments later.
                    touch_many(&engine);
                },
            )
            .unwrap();
            assert!(
                pass.segments_deleted > 0,
                "test must actually delete segments"
            );
        }

        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        let recovery = store.load_recovery_state().unwrap();
        let engine =
            StateMachineEngine::new_with_recovery(small_wal(tmp.path()), recovery).unwrap();
        assert!(
            engine.get_machine("late", 1).is_ok(),
            "machine registered during compaction was lost"
        );
    }

    // ---- Compaction boundary (#32) -----------------------------------------

    /// Everything recovery must reproduce for one instance.
    #[derive(Debug, PartialEq)]
    struct InstanceView {
        machine: String,
        version: u32,
        state: String,
        ctx: serde_json::Value,
        deleted: bool,
        last_wal_offset: u64,
        last_event_id: Option<String>,
        create_idempotency_key: Option<String>,
        create_request_hash: Option<String>,
        idempotency: Vec<rstmdb_core::IdempotencyRecord>,
    }

    type EngineView = (
        std::collections::BTreeMap<String, InstanceView>,
        Vec<rstmdb_core::MachineRecord>,
    );

    fn engine_view(engine: &StateMachineEngine) -> EngineView {
        let instances = engine
            .instances_for_snapshot()
            .into_iter()
            .map(|(i, idempotency)| {
                let deleted = i.is_deleted();
                (
                    i.id,
                    InstanceView {
                        machine: i.machine,
                        version: i.version,
                        state: i.state,
                        ctx: i.ctx,
                        deleted,
                        last_wal_offset: i.last_wal_offset,
                        last_event_id: i.last_event_id,
                        create_idempotency_key: i.create_idempotency_key,
                        create_request_hash: i.create_request_hash,
                        idempotency,
                    },
                )
            })
            .collect();
        (instances, engine.machine_records().unwrap())
    }

    /// A snapshot must never be durable ahead of the WAL entries it covers:
    /// after a power loss the WAL would restart below the snapshot's offset,
    /// and later entries at those offsets would be skipped as covered.
    #[test]
    fn snapshots_are_written_only_after_the_wal_is_synced() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StateMachineEngine::new(
            WalConfig::new(tmp.path().join("wal")).with_fsync_policy(FsyncPolicy::Never),
        )
        .unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("x", "m", 1, serde_json::json!({}), None)
            .unwrap();
        let before = engine.wal().stats().fsyncs;
        let pass = snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert_eq!(pass.snapshots_created, 1);
        assert!(
            engine.wal().stats().fsyncs > before,
            "snapshot persisted while the WAL entries it covers were unsynced"
        );
    }

    /// Passes that fail on the index write must not leave the in-memory
    /// snapshot index ahead of disk: a later pass would trust it, snapshot
    /// nothing, and compact away the WAL that the on-disk index still needs.
    #[test]
    fn failed_index_save_does_not_let_compaction_lose_state() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("x", "m", 1, serde_json::json!({}), None)
            .unwrap();
        engine
            .create_instance("busy", "m", 1, serde_json::json!({}), None)
            .unwrap();
        snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();

        // x changes once, then another instance rolls many segments.
        engine
            .apply_event(
                "x",
                "GO",
                serde_json::json!({"paid": true}),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        touch(&engine, "busy", 600, "t");

        // index.json cannot be replaced; the bytes on disk stay the old index.
        let index = tmp.path().join("snapshots/index.json");
        let on_disk_index = std::fs::read(&index).unwrap();
        std::fs::remove_file(&index).unwrap();
        std::fs::create_dir(&index).unwrap();
        std::fs::write(index.join("blocker"), b"x").unwrap();
        for _ in 0..5 {
            assert!(
                snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).is_err(),
                "a pass must keep failing while the index cannot be written"
            );
        }
        std::fs::remove_dir_all(&index).unwrap();
        std::fs::write(&index, &on_disk_index).unwrap();

        let before = engine.get_instance("x").unwrap();
        drop(store);
        drop(engine);
        let after = reopen(tmp.path()).get_instance("x").unwrap();
        assert_eq!(before.state, after.state);
        assert_eq!(before.ctx, after.ctx);
    }

    /// Drops `engine`, restarts from the same WAL dir + snapshot store, and
    /// checks the recovered engine equals the one that was dropped.
    fn assert_restart_equals(dir: &std::path::Path, engine: StateMachineEngine) {
        let before = engine_view(&engine);
        drop(engine);
        let after = engine_view(&reopen(dir));
        assert_eq!(before, after, "restart changed engine state");
    }

    fn touch(engine: &StateMachineEngine, id: &str, n: usize, tag: &str) {
        for i in 0..n {
            // Every 100th event carries an idempotency key, so snapshots and
            // replay both have idempotency records to restore.
            let key = (i % 100 == 0).then(|| format!("{tag}-{i}"));
            engine
                .apply_event(
                    id,
                    "TOUCH",
                    serde_json::json!({"i": i, "tag": tag}),
                    None,
                    None,
                    None,
                    key.as_deref(),
                )
                .unwrap();
        }
    }

    fn segment_of(offset: u64) -> rstmdb_wal::SegmentId {
        rstmdb_wal::WalOffset::from_u64(offset).segment_id()
    }

    fn first_segment(engine: &StateMachineEngine) -> rstmdb_wal::SegmentId {
        engine.wal().segment_ids()[0]
    }

    fn wal_entries(engine: &StateMachineEngine) -> Vec<(u64, rstmdb_wal::WalEntry)> {
        engine
            .wal()
            .read_from(rstmdb_wal::WalOffset::from_u64(0), None)
            .unwrap()
            .into_iter()
            .map(|(_, offset, entry)| (offset.as_u64(), entry))
            .collect()
    }

    /// A primary WAL with smaller segments than the replica's, so the same
    /// entry has different offsets on each.
    fn primary_wal(dir: &std::path::Path) -> WalConfig {
        WalConfig::new(dir.join("wal"))
            .with_segment_size(1024)
            .with_fsync_policy(FsyncPolicy::Never)
    }

    /// Applies `primary`'s entries after offset `from` to `replica` as the
    /// replication client does (the primary's offsets in memory, the
    /// replica's own WAL on disk). Returns the last primary offset applied.
    fn replicate(primary: &StateMachineEngine, replica: &StateMachineEngine, from: u64) -> u64 {
        let mut last = from;
        let entries = primary
            .wal()
            .read_from(rstmdb_wal::WalOffset::from_u64(from), None)
            .unwrap();
        for (_, offset, entry) in entries {
            let offset = offset.as_u64();
            if from > 0 && offset <= from {
                continue;
            }
            replica.apply_replicated_entry(offset, entry).unwrap();
            last = offset;
        }
        last
    }

    /// A replica compacts its own WAL (#58). Its instances carry the
    /// primary's offsets in memory, but its snapshots must record offsets
    /// in its own WAL: recovery skips the local entries up to a snapshot's
    /// offset, so a primary offset there dropped later entries on restart.
    #[test]
    fn replica_compaction_then_restart_keeps_later_entries() {
        let p_dir = tempfile::TempDir::new().unwrap();
        let r_dir = tempfile::TempDir::new().unwrap();
        let primary = StateMachineEngine::new(primary_wal(p_dir.path())).unwrap();
        let replica = StateMachineEngine::new(small_wal(r_dir.path())).unwrap();
        let store = SnapshotStore::open(r_dir.path().join("snapshots")).unwrap();

        primary.put_machine("m", 1, &machine()).unwrap();
        primary
            .create_instance("x", "m", 1, serde_json::json!({}), None)
            .unwrap();
        touch(&primary, "x", 50, "before");
        let at = replicate(&primary, &replica, 0);
        assert_ne!(
            replica.get_instance("x").unwrap().last_wal_offset,
            replica.wal().latest_offset().unwrap().as_u64(),
            "test needs primary and replica offsets to differ"
        );
        let pass = snapshot_and_compact(&replica, &store, SnapshotMode::Changed, || None).unwrap();
        assert_eq!(pass.snapshots_created, 1);

        touch(&primary, "x", 50, "after");
        replicate(&primary, &replica, at);
        let before = replica.get_instance("x").unwrap();
        assert_eq!(before.ctx["tag"], "after");
        drop(store);
        drop(replica);
        let after = reopen(r_dir.path()).get_instance("x").unwrap();
        assert_eq!((before.state, before.ctx), (after.state, after.ctx));
    }

    /// A replica compacting after a replicated FLUSH_ALL must keep the
    /// flush marker while its store still holds older snapshots, exactly as
    /// the primary does: only the marker tells recovery to ignore them.
    #[test]
    fn replica_compaction_keeps_a_replicated_flush() {
        let p_dir = tempfile::TempDir::new().unwrap();
        let r_dir = tempfile::TempDir::new().unwrap();
        let primary = StateMachineEngine::new(primary_wal(p_dir.path())).unwrap();
        let replica = StateMachineEngine::new(small_wal(r_dir.path())).unwrap();
        let store = SnapshotStore::open(r_dir.path().join("snapshots")).unwrap();

        primary.put_machine("m", 1, &machine()).unwrap();
        primary
            .create_instance("x", "m", 1, serde_json::json!({}), None)
            .unwrap();
        touch(&primary, "x", 50, "before");
        let at = replicate(&primary, &replica, 0);
        snapshot_and_compact(&replica, &store, SnapshotMode::Changed, || None).unwrap();

        primary.flush_all().unwrap();
        primary.put_machine("m", 1, &machine()).unwrap();
        primary
            .create_instance("y", "m", 1, serde_json::json!({}), None)
            .unwrap();
        touch(&primary, "y", 300, "after");
        replicate(&primary, &replica, at);
        snapshot_and_compact(&replica, &store, SnapshotMode::Changed, || None).unwrap();

        drop(store);
        drop(replica);
        let after = reopen(r_dir.path());
        assert!(
            after.get_instance("x").is_err(),
            "flushed instance came back"
        );
        assert_eq!(after.get_instance("y").unwrap().ctx["tag"], "after");
    }

    /// A replica's automatic pass keeps the segment holding its stored
    /// replication cursor's local record, and everything after it: a
    /// restart resumes from that record (#58).
    #[test]
    fn replica_pass_keeps_the_cursor_record() {
        use crate::replication::{cursor_compaction_floor, ReplicationCursor};

        let p_dir = tempfile::TempDir::new().unwrap();
        let r_dir = tempfile::TempDir::new().unwrap();
        let primary = StateMachineEngine::new(primary_wal(p_dir.path())).unwrap();
        let replica = Arc::new(StateMachineEngine::new(small_wal(r_dir.path())).unwrap());
        let store = Arc::new(SnapshotStore::open(r_dir.path().join("snapshots")).unwrap());
        primary.put_machine("m", 1, &machine()).unwrap();
        primary
            .create_instance("busy", "m", 1, serde_json::json!({}), None)
            .unwrap();
        touch(&primary, "busy", 300, "early");
        let at = replicate(&primary, &replica, 0);
        let (local_sequence, local_offset) = {
            let (seq, offset, _) = replica
                .wal()
                .read_from(rstmdb_wal::WalOffset::from_u64(0), None)
                .unwrap()
                .pop()
                .unwrap();
            (seq, offset.as_u64())
        };
        touch(&primary, "busy", 700, "late");
        replicate(&primary, &replica, at);
        assert!(segment_of(local_offset) > first_segment(&replica));

        let wal_dir = replica.wal().dir().to_path_buf();
        ReplicationCursor {
            primary_offset: at,
            local_sequence,
            local_offset,
        }
        .store(&wal_dir)
        .unwrap();
        let mgr = CompactionManager::new(replica.clone(), store, CompactionConfig::default());
        mgr.set_cursor_floor(Arc::new(move || cursor_compaction_floor(&wal_dir)));
        mgr.run_once_for_test();
        assert_eq!(first_segment(&replica), segment_of(local_offset));
    }

    /// Without a readable cursor record to resume from, a replica's pass
    /// deletes nothing: an unreadable cursor could name any record.
    #[test]
    fn unreadable_cursor_keeps_the_whole_wal() {
        use crate::replication::{cursor_compaction_floor, ReplicationCursor};
        let tmp = tempfile::TempDir::new().unwrap();
        assert_eq!(cursor_compaction_floor(tmp.path()), None);
        std::fs::write(ReplicationCursor::path(tmp.path()), b"not json").unwrap();
        assert_eq!(cursor_compaction_floor(tmp.path()), Some(0));
    }

    /// Regression (#32): an instance that never changes kept the oldest
    /// snapshot offset, and that minimum pinned every WAL segment forever.
    #[test]
    fn idle_instance_no_longer_pins_wal() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("idle", "m", 1, json!({"idle": true}), Some("c-idle"))
            .unwrap();
        engine
            .create_instance("busy", "m", 1, json!({}), None)
            .unwrap();
        touch(&engine, "busy", 2000, "busy");

        let pass = snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert!(
            pass.segments_deleted > 0,
            "idle instance still pins the WAL"
        );
        drop(store);
        assert_restart_equals(tmp.path(), engine);
    }

    /// Regression (#32): a soft-deleted instance's tombstone never advances,
    /// so it pinned the WAL the same way an idle instance did.
    #[test]
    fn tombstone_no_longer_pins_wal() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("gone", "m", 1, json!({}), None)
            .unwrap();
        engine
            .create_instance("busy", "m", 1, json!({}), None)
            .unwrap();
        engine.delete_instance("gone", None).unwrap();
        touch(&engine, "busy", 2000, "busy");

        let pass = snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert!(pass.segments_deleted > 0, "tombstone still pins the WAL");
        drop(store);
        assert_restart_equals(tmp.path(), engine);
    }

    /// A MissingOnly pass leaves an instance's older snapshot in place; the
    /// entries after it are its only record, so the boundary stops there.
    #[test]
    fn missing_only_pass_stops_at_stale_snapshot() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("a", "m", 1, json!({}), None)
            .unwrap();
        snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        let a_snapshot = store.get_snapshot_meta("a").unwrap().wal_offset;

        engine
            .create_instance("b", "m", 1, json!({}), None)
            .unwrap();
        touch(&engine, "b", 500, "b1");
        let a_change = engine
            .apply_event(
                "a",
                "GO",
                json!({"moved": true}),
                None,
                None,
                None,
                Some("go"),
            )
            .unwrap()
            .wal_offset;
        touch(&engine, "b", 500, "b2");

        snapshot_and_compact(&engine, &store, SnapshotMode::MissingOnly, || None).unwrap();
        assert_eq!(
            store.get_snapshot_meta("a").unwrap().wal_offset,
            a_snapshot,
            "MissingOnly must not refresh a's snapshot"
        );
        assert!(
            first_segment(&engine) <= segment_of(a_snapshot),
            "boundary passed a's stale snapshot"
        );
        assert!(
            wal_entries(&engine).iter().any(|(off, _)| *off == a_change),
            "a's change after its snapshot was compacted away"
        );
        drop(store);
        assert_restart_equals(tmp.path(), engine);
    }

    /// Writes landing mid-pass (after machines.json, before the instance
    /// scan) are in no snapshot yet; they must survive compaction.
    #[test]
    fn write_racing_pass_survives_compaction_and_restart() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("busy", "m", 1, json!({}), None)
            .unwrap();
        touch(&engine, "busy", 1000, "before");

        let pass = snapshot_and_compact_with(
            &engine,
            &store,
            SnapshotMode::Changed,
            || None,
            || {
                engine.put_machine("late", 1, &machine()).unwrap();
                engine
                    .create_instance("late-i", "late", 1, json!({"late": true}), Some("c-late"))
                    .unwrap();
                touch(&engine, "busy", 500, "during");
            },
        )
        .unwrap();
        assert!(pass.segments_deleted > 0, "test must delete segments");

        drop(store);
        let before = engine_view(&engine);
        drop(engine);
        let engine = reopen(tmp.path());
        assert!(
            engine.get_machine("late", 1).is_ok(),
            "mid-pass machine lost"
        );
        assert_eq!(
            engine.get_instance("late-i").unwrap().ctx,
            json!({"late": true}),
            "mid-pass instance lost"
        );
        assert_eq!(before, engine_view(&engine));
    }

    /// While the store still holds files from before a FLUSH_ALL, the marker
    /// is what tells recovery to ignore them, so its segment must survive.
    #[test]
    fn flush_marker_kept_while_stale_files_exist() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        engine.put_machine("old", 1, &machine()).unwrap();
        engine
            .create_instance("gone", "old", 1, json!({}), None)
            .unwrap();
        snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();

        let flush = engine.flush_all().unwrap().wal_offset;
        assert_eq!(engine.last_flush_offset(), Some(flush));
        // No store.clear(): "gone"'s snapshot is now stale.

        engine.put_machine("new", 1, &machine()).unwrap();
        engine
            .create_instance("x", "new", 1, json!({}), None)
            .unwrap();
        touch(&engine, "x", 1000, "x");

        snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert!(
            first_segment(&engine) <= segment_of(flush),
            "FlushAll marker compacted while a stale snapshot exists"
        );
        assert!(wal_entries(&engine)
            .iter()
            .any(|(off, e)| *off == flush && matches!(e, rstmdb_wal::WalEntry::FlushAll { .. })));

        // Once the stale files are gone, the marker is no longer needed.
        store.clear().unwrap();
        let pass = snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert!(pass.segments_deleted > 0);
        assert!(first_segment(&engine) > segment_of(flush));

        drop(store);
        let after_clear = engine_view(&engine);
        assert!(!after_clear.0.contains_key("gone"));
        assert_restart_equals(tmp.path(), engine);
    }

    /// Regression: a snapshot whose instance the scan did not visit (e.g. a
    /// recreate swapped the map entry mid-scan) still lowers the boundary to
    /// its offset; recovery would load it and replay the entries after it.
    #[test]
    fn unvisited_store_snapshot_limits_boundary() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("busy", "m", 1, json!({}), None)
            .unwrap();
        touch(&engine, "busy", 300, "early");
        let ghost_offset = engine
            .apply_event(
                "busy",
                "TOUCH",
                json!({"ghost": true}),
                None,
                None,
                None,
                None,
            )
            .unwrap()
            .wal_offset;
        touch(&engine, "busy", 700, "late");
        assert!(segment_of(ghost_offset) > first_segment(&engine));

        // A snapshot for an id that is not in engine memory.
        let ghost = rstmdb_core::Instance::new("ghost", "m", 1, "a", json!({}), ghost_offset);
        store
            .create_snapshot(&InstanceSnapshot::from_instance(&ghost, "snap-ghost"))
            .unwrap();

        let pass = snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap();
        assert!(pass.segments_deleted > 0, "segments before the ghost go");
        assert_eq!(
            first_segment(&engine),
            segment_of(ghost_offset),
            "boundary passed a snapshot the scan did not visit"
        );
    }

    /// A replica floor keeps the segment a replica still has to read.
    #[test]
    fn replica_floor_limits_boundary() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StateMachineEngine::new(small_wal(tmp.path())).unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("busy", "m", 1, json!({}), None)
            .unwrap();
        touch(&engine, "busy", 300, "early");
        let floor = engine
            .apply_event(
                "busy",
                "TOUCH",
                json!({"floor": true}),
                None,
                None,
                None,
                None,
            )
            .unwrap()
            .wal_offset;
        touch(&engine, "busy", 700, "late");
        assert!(segment_of(floor) > first_segment(&engine));

        let pass =
            snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || Some(floor)).unwrap();
        assert!(pass.segments_deleted > 0, "segments before the floor go");
        assert_eq!(first_segment(&engine), segment_of(floor));
        assert!(wal_entries(&engine).iter().any(|(off, _)| *off == floor));

        drop(store);
        assert_restart_equals(tmp.path(), engine);
    }

    /// The automatic pass reads the floor set with `set_replica_floor` and
    /// reports when it held the boundary back.
    #[test]
    fn manager_pass_uses_replica_floor() {
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let engine = Arc::new(StateMachineEngine::new(small_wal(tmp.path())).unwrap());
        let store = Arc::new(SnapshotStore::open(tmp.path().join("snapshots")).unwrap());
        engine.put_machine("m", 1, &machine()).unwrap();
        engine
            .create_instance("busy", "m", 1, json!({}), None)
            .unwrap();
        touch(&engine, "busy", 300, "early");
        let floor = engine
            .apply_event(
                "busy",
                "TOUCH",
                json!({"floor": true}),
                None,
                None,
                None,
                None,
            )
            .unwrap()
            .wal_offset;
        touch(&engine, "busy", 700, "late");
        assert!(segment_of(floor) > first_segment(&engine));

        let reads = Arc::new(AtomicU64::new(0));
        let mgr =
            CompactionManager::new(engine.clone(), store.clone(), CompactionConfig::default());
        let counter = reads.clone();
        mgr.set_replica_floor(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            Some(("replica-1".to_string(), floor))
        }));
        mgr.run_once_for_test();
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        assert_eq!(first_segment(&engine), segment_of(floor));

        // The same pass reports the boundary it would otherwise have used.
        let source: ReplicaFloorSource = Arc::new(move || Some(("replica-1".to_string(), floor)));
        let pass = snapshot_and_compact_for_replicas(
            &engine,
            &store,
            SnapshotMode::Changed,
            Some(&source),
        )
        .unwrap();
        assert_eq!(pass.boundary, Some(floor));
        assert!(pass.held_back_by_replica_from.unwrap() > floor);
    }

    #[test]
    fn compaction_respects_gate() {
        use std::sync::atomic::AtomicBool;

        let tmp = tempfile::TempDir::new().unwrap();
        let mgr = build_manager(tmp.path());

        let gate = Arc::new(parking_lot::Mutex::new(()));
        mgr.set_compaction_gate(gate.clone());

        // Hold the gate before spawning the compaction thread.
        let held = gate.lock();

        let started = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let started2 = started.clone();
        let done2 = done.clone();

        std::thread::scope(|s| {
            s.spawn(|| {
                started2.store(true, Ordering::SeqCst);
                mgr.run_once_for_test();
                done2.store(true, Ordering::SeqCst);
            });

            // Give the spawned thread time to start and block on the gate.
            std::thread::sleep(Duration::from_millis(50));
            assert!(
                started.load(Ordering::SeqCst),
                "compaction thread never started"
            );
            assert!(
                !done.load(Ordering::SeqCst),
                "compaction ran to completion while the gate was held"
            );

            drop(held);
        });

        assert!(
            done.load(Ordering::SeqCst),
            "compaction did not complete after the gate was released"
        );
    }

    #[test]
    fn snapshot_and_compact_refuses_when_wal_detached() {
        use rstmdb_wal::WalError;
        use serde_json::json;

        let tmp = tempfile::TempDir::new().unwrap();
        let engine = Arc::new(StateMachineEngine::new(small_wal(tmp.path())).unwrap());
        let store = Arc::new(SnapshotStore::open(tmp.path().join("snapshots")).unwrap());
        engine
            .put_machine(
                "m",
                1,
                &json!({
                    "states": ["a"],
                    "initial": "a",
                    "transitions": []
                }),
            )
            .unwrap();
        engine
            .create_instance("i-1", "m", 1, json!({}), None)
            .unwrap();

        let wal_dir = tmp.path().join("wal");
        let seg_name = rstmdb_wal::segment::segment_filename(engine.wal().segment_ids()[0]);
        std::fs::remove_file(wal_dir.join(&seg_name)).unwrap();

        let err =
            snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None).unwrap_err();
        assert!(matches!(
            err,
            StorageError::Wal(WalError::SegmentDetached { .. })
        ));
        assert!(store.get_snapshot_meta("i-1").is_none());

        let config = CompactionConfig {
            events_threshold: 1,
            min_interval_secs: 0,
            ..CompactionConfig::default()
        };
        let mgr = CompactionManager::new(engine, store, config);
        assert!(!mgr.should_compact());
    }
}
