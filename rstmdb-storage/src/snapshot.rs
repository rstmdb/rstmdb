//! Snapshot storage.

use crate::error::StorageError;
use crate::failpoint as fp;
use parking_lot::{Mutex, RwLock};
use rstmdb_core::instance::InstanceSnapshot;
use rstmdb_core::{MachineRecord, RecoveryState};
use rstmdb_wal::failpoint;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

/// Snapshot policy configuration.
#[derive(Debug, Clone)]
pub enum SnapshotPolicy {
    /// Never automatically snapshot.
    Never,
    /// Snapshot after N events.
    EveryNEvents(u64),
    /// Snapshot after N bytes of WAL.
    EveryNBytes(u64),
}

impl Default for SnapshotPolicy {
    fn default() -> Self {
        Self::EveryNEvents(1000)
    }
}

/// Snapshot metadata stored alongside the snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub snapshot_id: String,
    pub instance_id: String,
    pub wal_offset: u64,
    pub created_at: i64,
    pub size_bytes: u64,
    pub checksum: String,
}

/// Snapshot store for persisting instance snapshots.
pub struct SnapshotStore {
    dir: PathBuf,
    /// In-memory index of snapshots by instance_id -> latest snapshot_id.
    index: RwLock<HashMap<String, SnapshotMeta>>,
    /// Serializes mutations so index.json / machines.json writes never race.
    write_lock: Mutex<()>,
    /// Successful index.json writes since open.
    index_writes: std::sync::atomic::AtomicU64,
}

const INDEX_FILE: &str = "index.json";
const MACHINES_FILE: &str = "machines.json";

/// On-disk `machines.json`: definitions plus the WAL head they reflect.
#[derive(Debug, Serialize, Deserialize)]
struct MachinesFile {
    wal_offset: u64,
    machines: Vec<MachineRecord>,
}

/// Accepts the current format and the older bare array.
#[derive(Deserialize)]
#[serde(untagged)]
enum MachinesOnDisk {
    Current(MachinesFile),
    Legacy(Vec<MachineRecord>),
}

/// Removes `path`; a missing file is not an error.
fn remove_if_exists(path: &Path) -> Result<(), StorageError> {
    failpoint::check(fp::REMOVE)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Writes `data` to `path` atomically: temp file, fsync, rename, fsync dir.
/// A crash leaves either the old or the new file, never a torn one.
fn atomic_write(path: &Path, data: &[u8]) -> Result<(), StorageError> {
    write_synced(path, data)?;
    sync_dir(path.parent().unwrap_or_else(|| Path::new(".")));
    Ok(())
}

/// [`atomic_write`] without the directory fsync: the rename is durable only
/// after the caller syncs the directory, so many files can share one sync.
fn write_synced(path: &Path, data: &[u8]) -> Result<(), StorageError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{}.tmp-{}", file_name, uuid::Uuid::new_v4()));
    let written = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp)?;
        failpoint::write_all(fp::ATOMIC_WRITE, &mut file, data)?;
        failpoint::check(fp::ATOMIC_SYNC)?;
        file.sync_all()
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = failpoint::check(fp::ATOMIC_RENAME).and_then(|()| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}

impl SnapshotStore {
    /// Opens or creates a snapshot store at the given directory.
    ///
    /// # Examples
    ///
    /// ```
    /// use rstmdb_storage::SnapshotStore;
    ///
    /// let dir = tempfile::TempDir::new().unwrap();
    /// let store = SnapshotStore::open(dir.path()).unwrap();
    /// assert_eq!(store.snapshot_count(), 0);
    /// ```
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;

        let store = Self {
            dir,
            index: RwLock::new(HashMap::new()),
            write_lock: Mutex::new(()),
            index_writes: std::sync::atomic::AtomicU64::new(0),
        };

        // Load existing snapshot index
        store.load_index()?;

        Ok(store)
    }

    /// Loads the snapshot index from disk.
    fn load_index(&self) -> Result<(), StorageError> {
        let index_path = self.dir.join(INDEX_FILE);
        if !index_path.exists() {
            return Ok(());
        }

        let file = File::open(&index_path)?;
        let reader = BufReader::new(file);
        let index: HashMap<String, SnapshotMeta> = serde_json::from_reader(reader)?;
        *self.index.write() = index;

        Ok(())
    }

    /// Saves the snapshot index to disk.
    fn save_index(&self) -> Result<(), StorageError> {
        let data = serde_json::to_vec_pretty(&*self.index.read())?;
        atomic_write(&self.dir.join(INDEX_FILE), &data)?;
        self.index_writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Successful `index.json` writes since the store was opened. Each one
    /// rewrites the whole index, so this shows how often bulk operations
    /// (compaction, tombstone sweeps) pay that cost.
    pub fn index_writes(&self) -> u64 {
        self.index_writes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Creates a snapshot for an instance and persists it to disk.
    ///
    /// An existing snapshot of the instance at a higher WAL offset is kept:
    /// the call returns its metadata and writes nothing.
    ///
    /// # Examples
    ///
    /// ```
    /// use rstmdb_storage::SnapshotStore;
    /// use rstmdb_core::instance::InstanceSnapshot;
    /// use rstmdb_core::Instance;
    /// use serde_json::json;
    ///
    /// let dir = tempfile::TempDir::new().unwrap();
    /// let store = SnapshotStore::open(dir.path()).unwrap();
    ///
    /// let instance = Instance::new("i1", "order", 1, "created", json!({}), 0);
    /// let snapshot = InstanceSnapshot::from_instance(&instance, "snap-001");
    /// let meta = store.create_snapshot(&snapshot).unwrap();
    ///
    /// assert_eq!(meta.instance_id, "i1");
    /// assert_eq!(store.snapshot_count(), 1);
    /// ```
    pub fn create_snapshot(
        &self,
        snapshot: &InstanceSnapshot,
    ) -> Result<SnapshotMeta, StorageError> {
        let mut batch = self.batch();
        batch.stage(snapshot)?;
        let mut metas = batch.commit()?;
        Ok(metas.pop().expect("one staged snapshot"))
    }

    /// Starts a batch of snapshots that become visible together, at the cost
    /// of one index write and one directory sync for the whole batch (see
    /// [`SnapshotBatch`]).
    pub fn batch(&self) -> SnapshotBatch<'_> {
        SnapshotBatch {
            store: self,
            staged: Vec::new(),
        }
    }

    /// Loads a snapshot by ID.
    pub fn load_snapshot(&self, snapshot_id: &str) -> Result<InstanceSnapshot, StorageError> {
        let snapshot_path = self.snapshot_path(snapshot_id);
        if !snapshot_path.exists() {
            return Err(StorageError::SnapshotNotFound(snapshot_id.to_string()));
        }

        let mut file = File::open(&snapshot_path)?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;

        // Verify checksum
        let index = self.index.read();
        if let Some(meta) = index.values().find(|m| m.snapshot_id == snapshot_id) {
            let actual_checksum = format!("{:08x}", crc32c::crc32c(&data));
            if actual_checksum != meta.checksum {
                return Err(StorageError::Corruption(format!(
                    "snapshot {} checksum mismatch",
                    snapshot_id
                )));
            }
        }
        drop(index);

        let snapshot: InstanceSnapshot = serde_json::from_slice(&data)?;
        Ok(snapshot)
    }

    /// Gets the latest snapshot for an instance.
    pub fn get_latest_snapshot(
        &self,
        instance_id: &str,
    ) -> Result<Option<InstanceSnapshot>, StorageError> {
        let snapshot_id = {
            let index = self.index.read();
            index.get(instance_id).map(|m| m.snapshot_id.clone())
        };

        if let Some(sid) = snapshot_id {
            let snapshot = self.load_snapshot(&sid)?;
            Ok(Some(snapshot))
        } else {
            Ok(None)
        }
    }

    /// Gets snapshot metadata for an instance.
    pub fn get_snapshot_meta(&self, instance_id: &str) -> Option<SnapshotMeta> {
        self.index.read().get(instance_id).cloned()
    }

    /// Lists all snapshot metadata.
    pub fn list_snapshots(&self) -> Vec<SnapshotMeta> {
        self.index.read().values().cloned().collect()
    }

    /// Deletes a snapshot. See [`SnapshotStore::delete_snapshots`].
    pub fn delete_snapshot(&self, snapshot_id: &str) -> Result<(), StorageError> {
        self.delete_snapshots(std::slice::from_ref(&snapshot_id.to_string()))
            .map(|_| ())
    }

    /// Deletes a batch of snapshots with a single index write. Returns how
    /// many index entries were removed; unknown ids are ignored.
    ///
    /// The index is written first, so a crash (or a failed index write) never
    /// leaves the index pointing at a missing file: on failure the in-memory
    /// entries are restored and the error returned. Once the index is durable
    /// the entries are gone, so file removal is best-effort: a file that
    /// cannot be removed is logged and left behind as garbage, and the call
    /// still returns Ok.
    pub fn delete_snapshots(&self, snapshot_ids: &[String]) -> Result<usize, StorageError> {
        let _guard = self.write_lock.lock();
        let ids: HashSet<&str> = snapshot_ids.iter().map(String::as_str).collect();
        let removed: Vec<(String, SnapshotMeta)> = {
            let mut index = self.index.write();
            let keys: Vec<String> = index
                .iter()
                .filter(|(_, meta)| ids.contains(meta.snapshot_id.as_str()))
                .map(|(key, _)| key.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| index.remove_entry(&key))
                .collect()
        };
        if !removed.is_empty() {
            if let Err(e) = self.save_index() {
                self.index.write().extend(removed);
                return Err(e);
            }
        }
        // Remove every requested file, indexed or not: an unindexed one is
        // garbage from an earlier interrupted delete. The index no longer
        // references these files, so a failure must not abort the rest.
        for id in &ids {
            // Indexed ids are generated by the store; anything else may come
            // from a caller and must not name a path outside the directory.
            if !is_plain_file_stem(id) {
                tracing::warn!("Not deleting snapshot with unsafe id {:?}", id);
                continue;
            }
            let path = self.snapshot_path(id);
            if let Err(e) = remove_if_exists(&path) {
                tracing::warn!(
                    "Failed to remove deleted snapshot file {}: {}",
                    path.display(),
                    e
                );
            }
        }
        sync_dir(&self.dir);
        Ok(removed.len())
    }

    /// Removes every snapshot and machines.json (FLUSH_ALL).
    ///
    /// The empty index is written first, so once this returns Ok — or crashes
    /// after that point — no snapshot is reachable; a leftover `.snap` file is
    /// only garbage.
    pub fn clear(&self) -> Result<(), StorageError> {
        let _guard = self.write_lock.lock();
        let removed = std::mem::take(&mut *self.index.write());
        if let Err(e) = self.save_index() {
            *self.index.write() = removed;
            return Err(e);
        }
        remove_if_exists(&self.dir.join(MACHINES_FILE))?;
        for meta in removed.values() {
            remove_if_exists(&self.snapshot_path(&meta.snapshot_id))?;
        }
        sync_dir(&self.dir);
        Ok(())
    }

    /// Drops state older than a FLUSH_ALL marker at `wal_offset`: snapshots
    /// and a machines.json whose offset is at or before it (a WAL head taken
    /// right before the flush equals the marker offset). Returns the number of
    /// snapshots discarded. Idempotent.
    pub fn discard_before(&self, wal_offset: u64) -> Result<usize, StorageError> {
        let _guard = self.write_lock.lock();
        let stale: Vec<SnapshotMeta> = self
            .index
            .read()
            .values()
            .filter(|meta| meta.wal_offset <= wal_offset)
            .cloned()
            .collect();
        if !stale.is_empty() {
            {
                let mut index = self.index.write();
                for meta in &stale {
                    index.remove(&meta.instance_id);
                }
            }
            self.save_index()?;
            for meta in &stale {
                remove_if_exists(&self.snapshot_path(&meta.snapshot_id))?;
            }
        }
        if let Some(file) = self.read_machines_file()? {
            if file.wal_offset <= wal_offset {
                remove_if_exists(&self.dir.join(MACHINES_FILE))?;
            }
        }
        sync_dir(&self.dir);
        Ok(stale.len())
    }

    /// Returns the minimum WAL offset across all snapshots.
    ///
    /// This is the oldest point in the WAL that is still needed for recovery.
    /// WAL segments before this offset can be safely deleted.
    ///
    /// Returns None if there are no snapshots.
    pub fn min_wal_offset(&self) -> Option<u64> {
        let index = self.index.read();
        index.values().map(|meta| meta.wal_offset).min()
    }

    /// Returns the number of snapshots stored.
    pub fn snapshot_count(&self) -> usize {
        self.index.read().len()
    }

    /// Returns instance IDs that don't have a snapshot.
    pub fn instances_without_snapshots(&self, all_instance_ids: &[String]) -> Vec<String> {
        let index = self.index.read();
        all_instance_ids
            .iter()
            .filter(|id| !index.contains_key(*id))
            .cloned()
            .collect()
    }

    /// Persists all machine definitions (atomically replaces machines.json).
    ///
    /// `wal_offset` is the WAL head the definitions reflect; recovery ignores
    /// the file if a FLUSH_ALL marker was written after it.
    ///
    /// Must be called before WAL compaction so definitions whose PUT_MACHINE
    /// entries are compacted away can still be recovered.
    pub fn save_machines(
        &self,
        machines: &[MachineRecord],
        wal_offset: u64,
    ) -> Result<(), StorageError> {
        let _guard = self.write_lock.lock();
        let file = MachinesFile {
            wal_offset,
            machines: machines.to_vec(),
        };
        let data = serde_json::to_vec_pretty(&file)?;
        atomic_write(&self.dir.join(MACHINES_FILE), &data)
    }

    /// Loads persisted machine definitions (empty if none were saved).
    pub fn load_machines(&self) -> Result<Vec<MachineRecord>, StorageError> {
        Ok(self
            .read_machines_file()?
            .map(|f| f.machines)
            .unwrap_or_default())
    }

    /// WAL head recorded in machines.json, or None if there is no file.
    ///
    /// A file that cannot be read reports offset 0 (the oldest possible),
    /// so callers deciding whether it predates a FLUSH_ALL treat it as stale
    /// rather than trusting it.
    pub fn machines_wal_offset(&self) -> Option<u64> {
        match self.read_machines_file() {
            Ok(file) => file.map(|f| f.wal_offset),
            Err(e) => {
                tracing::warn!(
                    "cannot read {MACHINES_FILE}, treating it as predating any FLUSH_ALL: {e}"
                );
                Some(0)
            }
        }
    }

    fn read_machines_file(&self) -> Result<Option<MachinesFile>, StorageError> {
        let path = self.dir.join(MACHINES_FILE);
        if !path.exists() {
            return Ok(None);
        }
        let file = File::open(&path)?;
        Ok(Some(match serde_json::from_reader(BufReader::new(file))? {
            MachinesOnDisk::Current(f) => f,
            MachinesOnDisk::Legacy(machines) => MachinesFile {
                wal_offset: 0,
                machines,
            },
        }))
    }

    /// Loads everything needed to recover the engine: persisted machines and
    /// the latest snapshot of every indexed instance.
    ///
    /// Fails on any missing or corrupt snapshot rather than starting with
    /// silently missing instances.
    pub fn load_recovery_state(&self) -> Result<RecoveryState, StorageError> {
        let (machines, machines_wal_offset) = self
            .read_machines_file()?
            .map(|f| (f.machines, f.wal_offset))
            .unwrap_or_default();
        let metas: Vec<SnapshotMeta> = self.index.read().values().cloned().collect();
        let mut snapshots = Vec::with_capacity(metas.len());
        for meta in metas {
            let snapshot = self.load_snapshot(&meta.snapshot_id)?;
            if snapshot.instance_id != meta.instance_id {
                return Err(StorageError::Corruption(format!(
                    "snapshot {} belongs to {}, indexed under {}",
                    meta.snapshot_id, snapshot.instance_id, meta.instance_id
                )));
            }
            snapshots.push(snapshot);
        }
        Ok(RecoveryState {
            machines,
            snapshots,
            machines_wal_offset,
        })
    }

    /// Writes a snapshot's file (fsynced, directory not synced) and returns
    /// its metadata; does not touch the index.
    fn write_snapshot_file(
        &self,
        snapshot: &InstanceSnapshot,
    ) -> Result<SnapshotMeta, StorageError> {
        let data = serde_json::to_vec_pretty(snapshot)?;
        let checksum = format!("{:08x}", crc32c::crc32c(&data));
        write_synced(&self.snapshot_path(&snapshot.snapshot_id), &data)?;
        Ok(SnapshotMeta {
            snapshot_id: snapshot.snapshot_id.clone(),
            instance_id: snapshot.instance_id.clone(),
            wal_offset: snapshot.wal_offset,
            created_at: snapshot.created_at,
            size_bytes: data.len() as u64,
            checksum,
        })
    }

    fn snapshot_path(&self, snapshot_id: &str) -> PathBuf {
        self.dir.join(format!("{}.snap", snapshot_id))
    }
}

/// True if `id` is usable as a file stem inside the store directory: not
/// empty, not `.`/`..`, and free of path separators and NUL.
/// Snapshots written to disk but not yet in the index: invisible to readers
/// and to recovery until [`SnapshotBatch::commit`]. Dropping the batch
/// without committing removes the staged files.
///
/// Each staged file is fsynced; commit then syncs the directory once and
/// writes the index once. That keeps a compaction pass linear in the number
/// of snapshots, where one index write per snapshot made it quadratic.
pub struct SnapshotBatch<'a> {
    store: &'a SnapshotStore,
    staged: Vec<SnapshotMeta>,
}

impl SnapshotBatch<'_> {
    /// Writes `snapshot` to its own file (fsynced). It is not visible until
    /// commit.
    pub fn stage(&mut self, snapshot: &InstanceSnapshot) -> Result<(), StorageError> {
        let meta = self.store.write_snapshot_file(snapshot)?;
        self.staged.push(meta);
        Ok(())
    }

    /// Stages several snapshots, writing their files in parallel: each
    /// needs its own fsync, and storage completes concurrent ones faster
    /// than the same number one after another. All are staged or, on error,
    /// none of them (files already written are removed).
    pub fn stage_all(&mut self, snapshots: &[InstanceSnapshot]) -> Result<(), StorageError> {
        const WRITERS: usize = 8;
        let per = snapshots.len().div_ceil(WRITERS).max(1);
        let store = self.store;
        let results: Vec<Result<Vec<SnapshotMeta>, StorageError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = snapshots
                .chunks(per)
                .map(|part| {
                    scope.spawn(move || {
                        let mut metas = Vec::with_capacity(part.len());
                        for snapshot in part {
                            match store.write_snapshot_file(snapshot) {
                                Ok(meta) => metas.push(meta),
                                Err(e) => {
                                    for m in &metas {
                                        let _ =
                                            fs::remove_file(store.snapshot_path(&m.snapshot_id));
                                    }
                                    return Err(e);
                                }
                            }
                        }
                        Ok(metas)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("snapshot writer panicked"))
                .collect()
        });
        let mut first_err = None;
        let mut written = Vec::new();
        for r in results {
            match r {
                Ok(metas) => written.extend(metas),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if let Some(e) = first_err {
            for m in &written {
                let _ = fs::remove_file(store.snapshot_path(&m.snapshot_id));
            }
            return Err(e);
        }
        self.staged.extend(written);
        Ok(())
    }

    /// Number of staged snapshots.
    pub fn len(&self) -> usize {
        self.staged.len()
    }

    /// Whether nothing is staged.
    pub fn is_empty(&self) -> bool {
        self.staged.is_empty()
    }

    /// Makes the staged snapshots durable and visible: one directory sync,
    /// then one index write. Returns, per staged snapshot in order, the
    /// snapshot the index holds for that instance afterwards.
    ///
    /// Never goes backwards: where the store already holds a snapshot of the
    /// instance at a higher WAL offset (a SNAPSHOT_INSTANCE that finished
    /// first), that one is kept and the staged file removed, since compaction
    /// may already have dropped the WAL the older one would need.
    ///
    /// On failure the index is left as it was and every staged file removed.
    /// Superseded snapshot files are removed only once the new index is
    /// durable.
    pub fn commit(mut self) -> Result<Vec<SnapshotMeta>, StorageError> {
        let staged = std::mem::take(&mut self.staged);
        let store = self.store;
        if staged.is_empty() {
            return Ok(Vec::new());
        }
        let _guard = store.write_lock.lock();
        // The staged renames must be durable before an index refers to them.
        sync_dir(&store.dir);

        let mut results = Vec::with_capacity(staged.len());
        let mut replaced: Vec<(String, Option<SnapshotMeta>)> = Vec::new();
        let mut refused: Vec<String> = Vec::new();
        {
            let mut index = store.index.write();
            for meta in &staged {
                if let Some(existing) = index.get(&meta.instance_id) {
                    if existing.wal_offset > meta.wal_offset {
                        tracing::debug!(
                            "Kept snapshot {} for instance {} at WAL offset {}; refused older {} at {}",
                            existing.snapshot_id,
                            meta.instance_id,
                            existing.wal_offset,
                            meta.snapshot_id,
                            meta.wal_offset
                        );
                        results.push(existing.clone());
                        refused.push(meta.snapshot_id.clone());
                        continue;
                    }
                }
                let previous = index.insert(meta.instance_id.clone(), meta.clone());
                replaced.push((meta.instance_id.clone(), previous));
                results.push(meta.clone());
            }
        }

        if !replaced.is_empty() {
            if let Err(e) = store.save_index() {
                // Keep the in-memory index equal to the one on disk:
                // compaction decides what WAL to delete from it.
                {
                    let mut index = store.index.write();
                    for (instance_id, previous) in replaced.into_iter().rev() {
                        match previous {
                            Some(prev) => index.insert(instance_id, prev),
                            None => index.remove(&instance_id),
                        };
                    }
                }
                for meta in &staged {
                    let _ = fs::remove_file(store.snapshot_path(&meta.snapshot_id));
                }
                return Err(e);
            }
        }

        for id in refused {
            let _ = fs::remove_file(store.snapshot_path(&id));
        }
        for (_, previous) in replaced {
            if let Some(prev) = previous {
                let current = store.index.read().get(&prev.instance_id).cloned();
                if current.is_none_or(|c| c.snapshot_id != prev.snapshot_id) {
                    let _ = fs::remove_file(store.snapshot_path(&prev.snapshot_id));
                }
            }
        }

        tracing::info!("Committed {} snapshot(s)", staged.len());
        Ok(results)
    }
}

impl Drop for SnapshotBatch<'_> {
    fn drop(&mut self) {
        for meta in &self.staged {
            let _ = fs::remove_file(self.store.snapshot_path(&meta.snapshot_id));
        }
    }
}

fn is_plain_file_stem(id: &str) -> bool {
    !id.is_empty() && id != "." && id != ".." && !id.contains(['/', '\\', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstmdb_core::instance::Instance;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn test_snapshot_roundtrip() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();

        let instance = Instance::new("i-1", "order", 1, "paid", json!({"amount": 100}), 5);
        let snapshot = InstanceSnapshot::from_instance(&instance, "snap-1");

        let meta = store.create_snapshot(&snapshot).unwrap();
        assert_eq!(meta.instance_id, "i-1");
        assert_eq!(meta.wal_offset, 5);

        let loaded = store.load_snapshot("snap-1").unwrap();
        assert_eq!(loaded.instance_id, "i-1");
        assert_eq!(loaded.state, "paid");
    }

    /// Replaces index.json with a non-empty directory so it cannot be
    /// rewritten (a stand-in for ENOSPC/EIO on the index write).
    fn block_index(dir: &std::path::Path) {
        let index = dir.join(INDEX_FILE);
        let _ = fs::remove_file(&index);
        fs::create_dir(&index).unwrap();
        fs::write(index.join("blocker"), b"x").unwrap();
    }

    /// A failed index write must leave the in-memory index as it was:
    /// compaction trusts it to match what is on disk.
    #[test]
    fn create_snapshot_rolls_back_when_index_write_fails() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let i1 = Instance::new("i-1", "order", 1, "a", json!({}), 5);
        store
            .create_snapshot(&InstanceSnapshot::from_instance(&i1, "snap-1"))
            .unwrap();

        block_index(dir.path());
        let newer = Instance::new("i-1", "order", 1, "b", json!({}), 9);
        assert!(store
            .create_snapshot(&InstanceSnapshot::from_instance(&newer, "snap-2"))
            .is_err());
        let fresh = Instance::new("i-2", "order", 1, "a", json!({}), 7);
        assert!(store
            .create_snapshot(&InstanceSnapshot::from_instance(&fresh, "snap-3"))
            .is_err());

        let meta = store.get_snapshot_meta("i-1").unwrap();
        assert_eq!((meta.snapshot_id.as_str(), meta.wal_offset), ("snap-1", 5));
        assert!(store.get_snapshot_meta("i-2").is_none());
        assert_eq!(store.min_wal_offset(), Some(5));
        assert!(dir.path().join("snap-1.snap").exists());
        assert!(!dir.path().join("snap-2.snap").exists());
        assert!(!dir.path().join("snap-3.snap").exists());
    }

    #[test]
    fn test_latest_snapshot() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();

        // Create multiple snapshots for same instance
        for i in 1..=3 {
            let instance = Instance::new(
                "i-1",
                "order",
                1,
                format!("state-{}", i),
                json!({}),
                i as u64,
            );
            let snapshot = InstanceSnapshot::from_instance(&instance, format!("snap-{}", i));
            store.create_snapshot(&snapshot).unwrap();
        }

        let latest = store.get_latest_snapshot("i-1").unwrap().unwrap();
        assert_eq!(latest.snapshot_id, "snap-3");
        assert_eq!(latest.state, "state-3");
    }

    #[test]
    fn test_superseded_snapshot_file_removed() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        for i in 1..=2 {
            let instance = Instance::new("i-1", "order", 1, "s", json!({}), i);
            store
                .create_snapshot(&InstanceSnapshot::from_instance(
                    &instance,
                    format!("snap-{}", i),
                ))
                .unwrap();
        }
        assert!(!dir.path().join("snap-1.snap").exists());
        assert!(dir.path().join("snap-2.snap").exists());
    }

    #[test]
    fn test_older_snapshot_never_replaces_newer() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let newer = Instance::new("i-1", "order", 1, "paid", json!({}), 20);
        store
            .create_snapshot(&InstanceSnapshot::from_instance(&newer, "snap-new"))
            .unwrap();

        // A snapshot taken earlier (lower offset) finishing later is refused
        // without error; the newer one is kept on disk and in the index.
        let older = Instance::new("i-1", "order", 1, "created", json!({}), 5);
        let meta = store
            .create_snapshot(&InstanceSnapshot::from_instance(&older, "snap-old"))
            .unwrap();
        assert_eq!(meta.snapshot_id, "snap-new");
        assert_eq!(meta.wal_offset, 20);
        assert_eq!(store.get_snapshot_meta("i-1").unwrap().wal_offset, 20);
        assert!(dir.path().join("snap-new.snap").exists());
        assert!(!dir.path().join("snap-old.snap").exists());

        let reopened = SnapshotStore::open(dir.path()).unwrap();
        let latest = reopened.get_latest_snapshot("i-1").unwrap().unwrap();
        assert_eq!(latest.snapshot_id, "snap-new");
        assert_eq!(latest.state, "paid");

        // Equal or higher offsets still replace it.
        let same = Instance::new("i-1", "order", 1, "shipped", json!({}), 20);
        let meta = store
            .create_snapshot(&InstanceSnapshot::from_instance(&same, "snap-same"))
            .unwrap();
        assert_eq!(meta.snapshot_id, "snap-same");
    }

    #[test]
    fn test_recovery_state_roundtrip() {
        let dir = TempDir::new().unwrap();
        {
            let store = SnapshotStore::open(dir.path()).unwrap();
            store
                .save_machines(
                    &[MachineRecord {
                        machine: "order".into(),
                        version: 1,
                        definition: json!({"states": ["a"], "initial": "a", "transitions": []}),
                        guard_syntax: rstmdb_wal::GUARD_SYNTAX_STRICT,
                    }],
                    0,
                )
                .unwrap();
            let mut instance = Instance::new("i-1", "order", 1, "a", json!({}), 9);
            instance.soft_delete(10);
            store
                .create_snapshot(&InstanceSnapshot::from_instance(&instance, "snap-x"))
                .unwrap();
        }
        // Reopen: index and machines come back from disk.
        let store = SnapshotStore::open(dir.path()).unwrap();
        let state = store.load_recovery_state().unwrap();
        assert_eq!(state.machines.len(), 1);
        assert_eq!(state.snapshots.len(), 1);
        assert!(state.snapshots[0].deleted);
    }

    fn record(name: &str) -> MachineRecord {
        MachineRecord {
            machine: name.into(),
            version: 1,
            definition: json!({"states": ["a"], "initial": "a", "transitions": []}),
            guard_syntax: rstmdb_wal::GUARD_SYNTAX_STRICT,
        }
    }

    #[test]
    fn test_machines_file_records_wal_offset() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        store.save_machines(&[record("order")], 77).unwrap();

        let state = SnapshotStore::open(dir.path())
            .unwrap()
            .load_recovery_state()
            .unwrap();
        assert_eq!(state.machines.len(), 1);
        assert_eq!(state.machines_wal_offset, 77);
    }

    #[test]
    fn test_legacy_machines_array_loads_with_offset_zero() {
        let dir = TempDir::new().unwrap();
        let legacy = serde_json::to_vec(&vec![record("order")]).unwrap();
        fs::write(dir.path().join(MACHINES_FILE), legacy).unwrap();

        let state = SnapshotStore::open(dir.path())
            .unwrap()
            .load_recovery_state()
            .unwrap();
        assert_eq!(state.machines.len(), 1);
        assert_eq!(state.machines_wal_offset, 0);
    }

    #[test]
    fn test_clear_removes_everything_durably() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        store.save_machines(&[record("order")], 5).unwrap();
        for (id, off) in [("i-1", 3), ("i-2", 9)] {
            let instance = Instance::new(id, "order", 1, "a", json!({}), off);
            store
                .create_snapshot(&InstanceSnapshot::from_instance(
                    &instance,
                    format!("snap-{id}"),
                ))
                .unwrap();
        }

        store.clear().unwrap();
        assert_eq!(store.snapshot_count(), 0);
        assert!(!dir.path().join(MACHINES_FILE).exists());
        assert!(!dir.path().join("snap-i-1.snap").exists());
        assert!(!dir.path().join("snap-i-2.snap").exists());

        let reopened = SnapshotStore::open(dir.path()).unwrap();
        let state = reopened.load_recovery_state().unwrap();
        assert!(state.machines.is_empty());
        assert!(state.snapshots.is_empty());
    }

    #[test]
    fn test_discard_before_keeps_newer_state() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        for (id, off) in [("old", 3), ("new", 20)] {
            let instance = Instance::new(id, "order", 1, "a", json!({}), off);
            store
                .create_snapshot(&InstanceSnapshot::from_instance(
                    &instance,
                    format!("snap-{id}"),
                ))
                .unwrap();
        }
        store.save_machines(&[record("order")], 25).unwrap();

        assert_eq!(store.discard_before(10).unwrap(), 1);
        assert!(store.get_snapshot_meta("old").is_none());
        assert!(store.get_snapshot_meta("new").is_some());
        assert!(!dir.path().join("snap-old.snap").exists());
        assert!(
            dir.path().join(MACHINES_FILE).exists(),
            "machines at 25 >= 10 must stay"
        );

        // Idempotent, and a machines.json written at the marker offset (head
        // captured right before the flush) is removed.
        store.save_machines(&[record("order")], 10).unwrap();
        assert_eq!(store.discard_before(10).unwrap(), 0);
        assert!(!dir.path().join(MACHINES_FILE).exists());

        let reopened = SnapshotStore::open(dir.path()).unwrap();
        assert_eq!(reopened.snapshot_count(), 1);
    }

    #[test]
    fn test_recovery_state_fails_on_corrupt_snapshot() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let instance = Instance::new("i-1", "order", 1, "a", json!({}), 9);
        store
            .create_snapshot(&InstanceSnapshot::from_instance(&instance, "snap-1"))
            .unwrap();
        fs::write(dir.path().join("snap-1.snap"), b"{garbage").unwrap();
        assert!(store.load_recovery_state().is_err());
    }

    #[test]
    fn test_min_wal_offset() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();

        // No snapshots
        assert!(store.min_wal_offset().is_none());

        // Create snapshots with different offsets
        for (i, offset) in [(1, 100u64), (2, 50), (3, 200)].iter() {
            let instance =
                Instance::new(format!("i-{}", i), "order", 1, "state", json!({}), *offset);
            let snapshot = InstanceSnapshot::from_instance(&instance, format!("snap-{}", i));
            store.create_snapshot(&snapshot).unwrap();
        }

        // Min should be 50
        assert_eq!(store.min_wal_offset(), Some(50));
    }

    #[test]
    fn test_snapshot_count() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();

        assert_eq!(store.snapshot_count(), 0);

        for i in 1..=3 {
            let instance = Instance::new(format!("i-{}", i), "order", 1, "state", json!({}), i);
            let snapshot = InstanceSnapshot::from_instance(&instance, format!("snap-{}", i));
            store.create_snapshot(&snapshot).unwrap();
        }

        assert_eq!(store.snapshot_count(), 3);
    }

    #[test]
    fn test_instances_without_snapshots() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();

        // Create snapshot for i-1 only
        let instance = Instance::new("i-1", "order", 1, "state", json!({}), 1);
        let snapshot = InstanceSnapshot::from_instance(&instance, "snap-1");
        store.create_snapshot(&snapshot).unwrap();

        let all_instances = vec!["i-1".to_string(), "i-2".to_string(), "i-3".to_string()];
        let without = store.instances_without_snapshots(&all_instances);

        assert_eq!(without.len(), 2);
        assert!(without.contains(&"i-2".to_string()));
        assert!(without.contains(&"i-3".to_string()));
    }

    fn snapshot_n(store: &SnapshotStore, n: usize) -> Vec<String> {
        (0..n)
            .map(|i| {
                let instance =
                    Instance::new(format!("i-{i}"), "order", 1, "s", json!({}), i as u64);
                let id = format!("snap-{i}");
                store
                    .create_snapshot(&InstanceSnapshot::from_instance(&instance, id.clone()))
                    .unwrap();
                id
            })
            .collect()
    }

    /// A snapshot id that is not a plain file name never reaches the file
    /// system: deleting "../x" must not remove a file outside the store.
    #[test]
    fn delete_snapshots_ignores_ids_that_are_not_file_names() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path().join("snaps")).unwrap();
        let ids = snapshot_n(&store, 1);
        let outside = dir.path().join("victim.snap");
        std::fs::write(&outside, b"keep").unwrap();

        let bad = [
            "../victim".to_string(),
            "a/b".to_string(),
            "a\\b".to_string(),
            "..".to_string(),
            String::new(),
        ];
        assert_eq!(store.delete_snapshots(&bad).unwrap(), 0);
        assert!(outside.exists(), "deleted a file outside the store");
        assert!(store.get_snapshot_meta("i-0").is_some());

        assert_eq!(store.delete_snapshots(&ids).unwrap(), 1);
    }

    #[test]
    fn delete_snapshots_removes_indexed_snapshots() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let ids = snapshot_n(&store, 10);

        let removed = store.delete_snapshots(&ids[..7]).unwrap();
        assert_eq!(removed, 7);
        assert_eq!(store.snapshot_count(), 3);
        for id in &ids[..7] {
            assert!(!dir.path().join(format!("{id}.snap")).exists());
        }
        // Unknown and already-deleted ids are ignored.
        assert_eq!(store.delete_snapshots(&ids[..7]).unwrap(), 0);
        assert_eq!(store.delete_snapshots(&["nope".to_string()]).unwrap(), 0);
        drop(store);

        let store = SnapshotStore::open(dir.path()).unwrap();
        let state = store.load_recovery_state().unwrap();
        let mut left: Vec<String> = state
            .snapshots
            .iter()
            .map(|s| s.snapshot_id.clone())
            .collect();
        left.sort();
        assert_eq!(left, ids[7..].to_vec());
    }

    #[test]
    fn delete_snapshot_delegates_to_batch() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let ids = snapshot_n(&store, 2);
        store.delete_snapshot(&ids[0]).unwrap();
        drop(store);
        let store = SnapshotStore::open(dir.path()).unwrap();
        assert_eq!(store.load_recovery_state().unwrap().snapshots.len(), 1);
        assert!(!dir.path().join(format!("{}.snap", ids[0])).exists());
    }

    #[test]
    fn leftover_snap_file_not_in_index_is_harmless() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let ids = snapshot_n(&store, 2);
        // A crash after the index write but before file removal leaves the
        // file behind with no index entry.
        let orphan = dir.path().join(format!("{}.snap", ids[0]));
        let bytes = fs::read(&orphan).unwrap();
        store.delete_snapshots(&ids[..1]).unwrap();
        fs::write(&orphan, bytes).unwrap();
        drop(store);

        let store = SnapshotStore::open(dir.path()).unwrap();
        let state = store.load_recovery_state().unwrap();
        assert_eq!(state.snapshots.len(), 1);
        assert_eq!(state.snapshots[0].snapshot_id, ids[1]);
    }

    /// The index is written before any file is removed: when that write
    /// fails, every file (and the in-memory index) is left as it was, so no
    /// indexed snapshot ever points at a missing file. The blocker works for
    /// privileged users too, unlike a read-only directory.
    #[test]
    fn delete_snapshots_restores_index_when_index_write_fails() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let ids = snapshot_n(&store, 3);
        let saved = fs::read(dir.path().join(INDEX_FILE)).unwrap();

        block_index(dir.path());
        assert!(store.delete_snapshots(&ids[..2]).is_err());
        assert_eq!(store.snapshot_count(), 3);
        for id in &ids {
            assert!(
                dir.path().join(format!("{id}.snap")).exists(),
                "{id}.snap removed before the index write succeeded"
            );
        }

        // Retried once the index is writable again, the delete goes through.
        fs::remove_dir_all(dir.path().join(INDEX_FILE)).unwrap();
        fs::write(dir.path().join(INDEX_FILE), saved).unwrap();
        assert_eq!(store.delete_snapshots(&ids[..2]).unwrap(), 2);
        drop(store);
        let store = SnapshotStore::open(dir.path()).unwrap();
        assert_eq!(store.load_recovery_state().unwrap().snapshots.len(), 1);
    }

    fn snap(id: &str, instance: &str, offset: u64) -> InstanceSnapshot {
        let i = Instance::new(instance, "order", 1, "a", json!({}), offset);
        InstanceSnapshot::from_instance(&i, id)
    }

    fn snap_files(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".snap"))
            .collect();
        names.sort();
        names
    }

    /// A compaction pass over many instances writes the index once, not once
    /// per snapshot (which made a pass quadratic in the instance count).
    #[test]
    fn batch_commit_writes_the_index_once() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let before = store.index_writes();
        let mut batch = store.batch();
        for n in 0..10 {
            batch
                .stage(&snap(&format!("snap-{n}"), &format!("i-{n}"), n + 1))
                .unwrap();
        }
        assert_eq!(batch.len(), 10);
        let metas = batch.commit().unwrap();
        assert_eq!(metas.len(), 10);
        assert_eq!(store.index_writes() - before, 1);
        assert_eq!(store.snapshot_count(), 10);
        assert_eq!(
            store.get_snapshot_meta("i-3").unwrap().snapshot_id,
            "snap-3"
        );
        assert_eq!(snap_files(dir.path()).len(), 10);
        // The index on disk has all of them.
        let reopened = SnapshotStore::open(dir.path()).unwrap();
        assert_eq!(reopened.snapshot_count(), 10);
    }

    /// Staged snapshots are invisible until commit, and a batch dropped
    /// without commit (an aborted pass) leaves no files behind.
    #[test]
    fn uncommitted_batch_leaves_nothing() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        {
            let mut batch = store.batch();
            batch.stage(&snap("snap-a", "i-a", 3)).unwrap();
            batch.stage(&snap("snap-b", "i-b", 4)).unwrap();
            assert!(store.get_snapshot_meta("i-a").is_none());
        }
        assert_eq!(store.snapshot_count(), 0);
        assert!(snap_files(dir.path()).is_empty());
    }

    /// Commit never replaces a newer snapshot (written meanwhile by
    /// SNAPSHOT_INSTANCE) with an older staged one; it reports the kept one.
    #[test]
    fn batch_commit_keeps_newer_existing_snapshot() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let mut batch = store.batch();
        batch.stage(&snap("snap-old", "i-1", 5)).unwrap();
        batch.stage(&snap("snap-x", "i-2", 6)).unwrap();
        store.create_snapshot(&snap("snap-new", "i-1", 9)).unwrap();
        let metas = batch.commit().unwrap();
        assert_eq!(metas[0].snapshot_id, "snap-new");
        assert_eq!(metas[1].snapshot_id, "snap-x");
        assert_eq!(store.get_snapshot_meta("i-1").unwrap().wal_offset, 9);
        assert_eq!(snap_files(dir.path()), vec!["snap-new.snap", "snap-x.snap"]);
    }

    /// A committed snapshot replaces the instance's previous one and removes
    /// its file, also when one batch stages the same instance twice.
    #[test]
    fn batch_commit_removes_superseded_files() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        store.create_snapshot(&snap("snap-1", "i-1", 1)).unwrap();
        let mut batch = store.batch();
        batch.stage(&snap("snap-2", "i-1", 2)).unwrap();
        batch.stage(&snap("snap-3", "i-1", 3)).unwrap();
        batch.commit().unwrap();
        assert_eq!(
            store.get_snapshot_meta("i-1").unwrap().snapshot_id,
            "snap-3"
        );
        assert_eq!(snap_files(dir.path()), vec!["snap-3.snap"]);
    }

    /// A failed index write leaves the index as it was and removes every
    /// staged file.
    #[test]
    fn batch_commit_rolls_back_when_index_write_fails() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        store.create_snapshot(&snap("snap-1", "i-1", 1)).unwrap();
        let mut batch = store.batch();
        batch.stage(&snap("snap-2", "i-1", 2)).unwrap();
        batch.stage(&snap("snap-3", "i-1", 3)).unwrap();
        batch.stage(&snap("snap-4", "i-2", 4)).unwrap();
        block_index(dir.path());
        assert!(batch.commit().is_err());
        assert_eq!(
            store.get_snapshot_meta("i-1").unwrap().snapshot_id,
            "snap-1"
        );
        assert!(store.get_snapshot_meta("i-2").is_none());
        assert_eq!(snap_files(dir.path()), vec!["snap-1.snap"]);
    }

    /// Deleting many snapshots costs one index write, not one per snapshot.
    #[test]
    fn delete_snapshots_writes_the_index_once() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let ids = snapshot_n(&store, 10);
        let before = store.index_writes();
        assert_eq!(store.delete_snapshots(&ids[..7]).unwrap(), 7);
        assert_eq!(store.index_writes() - before, 1);
        // Nothing indexed to remove: no write at all.
        assert_eq!(store.delete_snapshots(&ids[..7]).unwrap(), 0);
        assert_eq!(store.index_writes() - before, 1);
    }

    #[cfg(unix)]
    #[test]
    fn delete_snapshots_succeeds_when_file_removal_fails() {
        let dir = TempDir::new().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let ids = snapshot_n(&store, 3);

        // A non-empty directory in place of a .snap file makes remove_file
        // fail after the index write.
        let stuck = dir.path().join(format!("{}.snap", ids[1]));
        fs::remove_file(&stuck).unwrap();
        fs::create_dir(&stuck).unwrap();
        File::create(stuck.join("pin")).unwrap();
        // Some privileged setups can unlink directories; skip there.
        let probe = dir.path().join("probe-dir");
        fs::create_dir(&probe).unwrap();
        File::create(probe.join("pin")).unwrap();
        if fs::remove_file(&probe).is_ok() {
            return;
        }

        assert_eq!(store.delete_snapshots(&ids[..2]).unwrap(), 2);
        assert_eq!(store.snapshot_count(), 1);
        assert!(store.get_snapshot_meta("i-0").is_none());
        assert!(store.get_snapshot_meta("i-1").is_none());
        assert!(!dir.path().join(format!("{}.snap", ids[0])).exists());
        drop(store);
        let store = SnapshotStore::open(dir.path()).unwrap();
        let state = store.load_recovery_state().unwrap();
        assert_eq!(state.snapshots.len(), 1);
        assert_eq!(state.snapshots[0].instance_id, "i-2");
    }
}
