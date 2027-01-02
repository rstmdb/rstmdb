//! State machine engine - coordinates definitions, instances, and WAL.

use crate::definition::{MachineDefinition, State};
use crate::error::CoreError;
use crate::guard::{GuardEvaluator, GuardParseMode};
use crate::instance::{IdempotencyRecord, Instance, InstanceSnapshot};
use dashmap::DashMap;
use parking_lot::RwLock;
use rstmdb_wal::{Wal, WalConfig, WalEntry, GUARD_SYNTAX_LEGACY};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;

/// Result of applying an event.
#[derive(Debug, Clone)]
pub struct ApplyResult {
    pub from_state: String,
    pub to_state: String,
    pub ctx: Value,
    pub wal_offset: u64,
    pub sequence: u64,
    pub applied: bool,
}

#[derive(Debug, Clone)]
struct CachedApply {
    result: ApplyResult,
    request_hash: Option<String>,
}

/// Recursively sorts JSON object keys so semantically identical objects yield the
/// exact same serialized bytes regardless of map insertion order.
///
/// `serde_json::Map` uses `BTreeMap` by default today (without `preserve_order`),
/// so this explicit recursive sort is a safeguard in case `preserve_order` is ever
/// enabled anywhere in the workspace.
fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonical_value).collect()),
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, canonical_value(v))).collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn sha256_canonical(value: &Value) -> String {
    let encoded = serde_json::to_string(&canonical_value(value)).unwrap_or_default();
    let digest = Sha256::digest(encoded.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Deterministic SHA-256 fingerprint of an `APPLY_EVENT` request.
///
/// Hashes only `(event, canonical_json(payload))` — per-attempt metadata like
/// `event_id` is intentionally excluded so retries with fresh event IDs succeed.
/// Note: JSON numbers `10` and `10.0` serialize differently (`serde_json` integer
/// vs float) and therefore produce distinct fingerprints.
pub fn request_fingerprint(event: &str, payload: &Value) -> String {
    sha256_canonical(&serde_json::json!({
        "event": event,
        "payload": payload,
    }))
}

fn create_request_fingerprint(machine: &str, version: u32, initial_ctx: &Value) -> String {
    sha256_canonical(&serde_json::json!({
        "machine": machine,
        "version": version,
        "initial_ctx": initial_ctx,
    }))
}

/// Cached `APPLY_EVENT` results of one instance, keyed by idempotency key.
///
/// `order` holds the keys in insertion order, which is WAL order on every
/// path (live writes, replay, snapshot records in the order they were
/// written), so its front is always the oldest key.
#[derive(Debug, Default)]
struct IdempotencyScope {
    results: HashMap<String, CachedApply>,
    order: VecDeque<String>,
}

impl IdempotencyScope {
    fn get(&self, key: &str) -> Option<&CachedApply> {
        self.results.get(key)
    }

    /// Inserts a result, then evicts the oldest keys beyond `max`
    /// (0 = unlimited). Re-inserting a present key replaces its result and
    /// moves it to the newest position.
    fn insert(&mut self, key: String, entry: CachedApply, max: usize) {
        if self.results.insert(key.clone(), entry).is_some() {
            self.order.retain(|k| k != &key);
        }
        self.order.push_back(key);
        self.trim(max);
    }

    /// Keeps only the `max` newest keys (0 = unlimited).
    fn trim(&mut self, max: usize) {
        if max == 0 {
            return;
        }
        while self.order.len() > max {
            if let Some(oldest) = self.order.pop_front() {
                self.results.remove(&oldest);
            }
        }
    }
}

fn is_legacy_guard_syntax(v: &u8) -> bool {
    *v == GUARD_SYNTAX_LEGACY
}

/// A persisted machine definition, used to recover definitions whose
/// PUT_MACHINE WAL entries were removed by compaction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineRecord {
    pub machine: String,
    pub version: u32,
    pub definition: Value,
    /// Guard literal syntax version (`0` / omitted = legacy, `>= 1` = strict).
    #[serde(default, skip_serializing_if = "is_legacy_guard_syntax")]
    pub guard_syntax: u8,
}

/// Durable state loaded from outside the WAL (snapshot store) at startup.
///
/// Recovery restores machines and instance snapshots first, then replays the
/// remaining WAL, skipping instance entries already covered by a snapshot
/// (`entry offset <= snapshot.wal_offset`).
/// Engine settings that recovery must already honour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineOptions {
    /// Maximum idempotency keys kept per instance (0 = unlimited).
    pub max_idempotency_keys: usize,
}

#[derive(Debug, Clone, Default)]
pub struct RecoveryState {
    pub machines: Vec<MachineRecord>,
    pub snapshots: Vec<InstanceSnapshot>,
    /// WAL head when `machines` was written (0 for legacy files). Machines
    /// written before the last FLUSH_ALL marker are stale and ignored.
    pub machines_wal_offset: u64,
}

/// Outcome of [`StateMachineEngine::flush_all`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlushAllResult {
    pub instances_removed: usize,
    pub machines_removed: usize,
    /// Offset of the FlushAll marker in the WAL.
    pub wal_offset: u64,
}

/// The state machine engine.
pub struct StateMachineEngine {
    /// Machine definitions indexed by (name, version).
    definitions: DashMap<(String, u32), Arc<MachineDefinition>>,

    /// Instances indexed by ID.
    instances: DashMap<String, RwLock<Instance>>,

    /// Idempotency cache: instance_id -> (idempotency_key -> result).
    ///
    /// Rebuilt on startup from snapshots and WAL `idempotency_key`s, and
    /// persisted in instance snapshots, so it survives restarts and compaction.
    idempotency_cache: DashMap<String, IdempotencyScope>,

    /// Maximum idempotency keys kept per instance (0 = unlimited). The oldest
    /// key is evicted when a new one would exceed it.
    max_idempotency_keys: usize,

    /// Write-ahead log.
    wal: Arc<Wal>,

    /// Every write path must hold this gate (shared or exclusive) from its
    /// WAL append until the in-memory update is visible. FLUSH_ALL and atomic
    /// batches hold it exclusively, so no write straddles the FlushAll
    /// marker; [`Self::quiesced_wal_head`] takes it exclusively so that every
    /// entry before the head it returns is already in memory. A write path
    /// that skips the gate can have its entry before that head but missing
    /// from the snapshots of the pass, and compaction would then delete an
    /// entry recovery needs.
    write_gate: RwLock<()>,

    /// Whether to allow re-creating deleted instances with the same ID.
    allow_instance_recreate: bool,

    /// Offset of the last FlushAll marker: found in the WAL at recovery, or
    /// written by `flush_all` since.
    last_flush_offset: RwLock<Option<u64>>,
}

impl StateMachineEngine {
    /// Creates a new engine with the given WAL configuration.
    /// Replays WAL entries to restore state.
    ///
    /// # Examples
    ///
    /// ```
    /// use rstmdb_core::StateMachineEngine;
    /// use rstmdb_wal::{WalConfig, FsyncPolicy};
    ///
    /// let dir = tempfile::TempDir::new().unwrap();
    /// let config = WalConfig::new(dir.path())
    ///     .with_fsync_policy(FsyncPolicy::Never);
    /// let engine = StateMachineEngine::new(config).unwrap();
    /// assert_eq!(engine.instance_count(), 0);
    /// ```
    pub fn new(wal_config: WalConfig) -> Result<Self, CoreError> {
        Self::new_with_recovery(wal_config, RecoveryState::default())
    }

    /// Opens the WAL and recovers state from `recovery` (snapshots and
    /// persisted machine definitions) plus the remaining WAL entries.
    pub fn new_with_recovery(
        wal_config: WalConfig,
        recovery: RecoveryState,
    ) -> Result<Self, CoreError> {
        Self::new_with_options(wal_config, recovery, EngineOptions::default())
    }

    /// Like [`Self::new_with_recovery`], with `options` applied during
    /// recovery (so the idempotency key limit also bounds startup memory).
    pub fn new_with_options(
        wal_config: WalConfig,
        recovery: RecoveryState,
        options: EngineOptions,
    ) -> Result<Self, CoreError> {
        Self::recover_with_options(Arc::new(Wal::open(wal_config)?), recovery, options)
    }

    /// Creates an engine over an existing WAL and recovers state.
    pub fn recover(wal: Arc<Wal>, recovery: RecoveryState) -> Result<Self, CoreError> {
        Self::recover_with_options(wal, recovery, EngineOptions::default())
    }

    /// Creates an engine over an existing WAL and recovers state, applying
    /// `options` while replaying.
    pub fn recover_with_options(
        wal: Arc<Wal>,
        recovery: RecoveryState,
        options: EngineOptions,
    ) -> Result<Self, CoreError> {
        let mut engine = Self {
            definitions: DashMap::new(),
            instances: DashMap::new(),
            idempotency_cache: DashMap::new(),
            wal,
            write_gate: RwLock::new(()),
            allow_instance_recreate: true,
            max_idempotency_keys: options.max_idempotency_keys,
            last_flush_offset: RwLock::new(None),
        };

        let flush_offset = engine.restore(recovery)?;
        *engine.last_flush_offset.get_mut() = flush_offset;

        Ok(engine)
    }

    /// Sets whether re-creating deleted instances is allowed.
    pub fn with_allow_instance_recreate(mut self, allow: bool) -> Self {
        self.allow_instance_recreate = allow;
        self
    }

    /// Limits cached idempotency keys per instance to the `max` newest
    /// (0 = unlimited) and trims what recovery already loaded. Trimming to
    /// the newest keys gives the same set as evicting one by one during
    /// replay, because eviction always drops the oldest key.
    pub fn with_max_idempotency_keys(mut self, max: usize) -> Self {
        self.max_idempotency_keys = max;
        for mut scope in self.idempotency_cache.iter_mut() {
            scope.trim(max);
        }
        self
    }

    /// Maximum idempotency keys kept per instance (0 = unlimited).
    pub fn max_idempotency_keys(&self) -> usize {
        self.max_idempotency_keys
    }

    /// Creates a new engine with an existing WAL.
    /// Replays WAL entries to restore state.
    pub fn with_wal(wal: Arc<Wal>) -> Result<Self, CoreError> {
        Self::recover(wal, RecoveryState::default())
    }

    /// Restores persisted machines and snapshots, then replays the WAL.
    ///
    /// Everything before the last FlushAll marker (F) is gone: machines and
    /// snapshots persisted at or before F are ignored and only entries after
    /// F are replayed. Returns F.
    fn restore(&self, recovery: RecoveryState) -> Result<Option<u64>, CoreError> {
        use rstmdb_wal::WalOffset;

        // The WAL is streamed twice rather than read into memory: decoded, a
        // long log (a replica never compacts its own) needs several times its
        // size in memory. The first pass only reads record headers.
        let mut flush_offset = None;
        self.wal
            .scan_from(WalOffset::from_u64(0), |header, offset, _| {
                if header.entry_type == rstmdb_wal::WalEntryType::FlushAll {
                    flush_offset = Some(offset.as_u64());
                }
                Ok::<(), rstmdb_wal::WalError>(())
            })?;
        // WAL head positions are end offsets, so a head captured just before
        // the flush equals F: anything at or before F predates the flush.
        let before_flush = |offset: u64| flush_offset.is_some_and(|f| offset <= f);

        let machines = if before_flush(recovery.machines_wal_offset) {
            Vec::new()
        } else {
            recovery.machines
        };
        let machine_count = machines.len();
        for record in machines {
            let key = (record.machine.clone(), record.version);
            if !self.definitions.contains_key(&key) {
                let mode =
                    guard_parse_mode_for(&record.machine, record.version, record.guard_syntax)?;
                let def = MachineDefinition::from_json_with_mode(
                    &record.machine,
                    record.version,
                    &record.definition,
                    mode,
                )?;
                self.definitions.insert(key, Arc::new(def));
            }
        }

        let (snapshots, stale): (Vec<_>, Vec<_>) = recovery
            .snapshots
            .into_iter()
            .partition(|s| !before_flush(s.wal_offset));
        if !stale.is_empty() {
            tracing::info!(
                "Ignoring {} snapshots older than FLUSH_ALL at offset {}",
                stale.len(),
                flush_offset.unwrap_or(0)
            );
        }

        // Instance id -> WAL offset already reflected by its snapshot.
        let mut covered: HashMap<String, u64> = HashMap::new();
        let snapshot_count = snapshots.len();
        for snapshot in snapshots {
            covered.insert(snapshot.instance_id.clone(), snapshot.wal_offset);
            if !snapshot.idempotency.is_empty() {
                let mut scope = IdempotencyScope::default();
                for r in &snapshot.idempotency {
                    scope.insert(
                        r.key.clone(),
                        CachedApply {
                            result: ApplyResult {
                                from_state: r.from_state.clone(),
                                to_state: r.to_state.clone(),
                                ctx: r.ctx.clone(),
                                wal_offset: r.wal_offset,
                                sequence: r.sequence,
                                applied: true,
                            },
                            request_hash: r.request_hash.clone(),
                        },
                        self.max_idempotency_keys,
                    );
                }
                self.idempotency_cache
                    .insert(snapshot.instance_id.clone(), scope);
            }
            let mut instance = snapshot.to_instance();
            instance.ctx = normalize_ctx(instance.ctx).unwrap_or_else(empty_ctx);
            self.instances
                .insert(snapshot.instance_id.clone(), RwLock::new(instance));
        }

        let mut entry_count = 0usize;
        let mut skipped = 0usize;

        self.wal
            .scan_from(WalOffset::from_u64(0), |header, offset, payload| {
                entry_count += 1;
                let offset = offset.as_u64();
                if flush_offset.is_some_and(|f| offset <= f) {
                    return Ok(());
                }
                let entry: WalEntry =
                    serde_json::from_slice(&payload).map_err(rstmdb_wal::WalError::from)?;
                if let Some(id) = entry_instance_id(&entry) {
                    if covered
                        .get(id)
                        .is_some_and(|&snap_offset| offset <= snap_offset)
                    {
                        skipped += 1;
                        return Ok(());
                    }
                }
                self.replay_entry_at(header.sequence, offset, entry)
            })?;

        if entry_count > 0 || snapshot_count > 0 || machine_count > 0 {
            tracing::info!(
                "Recovery complete: {} persisted machines, {} snapshots, {} WAL entries ({} covered by snapshots); {} machines, {} instances",
                machine_count,
                snapshot_count,
                entry_count,
                skipped,
                self.definitions.len(),
                self.instances.len()
            );
        }

        Ok(flush_offset)
    }

    /// Replays a single WAL entry to restore in-memory state.
    /// This is used during WAL recovery and replication.
    pub fn replay_entry(&self, offset: u64, entry: WalEntry) -> Result<(), CoreError> {
        self.replay_entry_at(0, offset, entry)
    }

    fn replay_entry_at(
        &self,
        sequence: u64,
        offset: u64,
        entry: WalEntry,
    ) -> Result<(), CoreError> {
        match entry {
            WalEntry::PutMachine {
                machine,
                version,
                definition,
                guard_syntax,
                ..
            } => {
                // Skip if definition is empty (old format)
                if definition.is_null() {
                    tracing::warn!(
                        "Cannot replay PutMachine for {}:{} - no definition in WAL entry",
                        machine,
                        version
                    );
                    return Ok(());
                }

                let key = (machine.clone(), version);
                if !self.definitions.contains_key(&key) {
                    match guard_parse_mode_for(&machine, version, guard_syntax).and_then(|mode| {
                        MachineDefinition::from_json_with_mode(&machine, version, &definition, mode)
                    }) {
                        Ok(def) => {
                            self.definitions.insert(key, Arc::new(def));
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Failed to replay machine {}:{}: {}",
                                machine,
                                version,
                                e
                            );
                        }
                    }
                }
            }

            WalEntry::CreateInstance {
                instance_id,
                machine,
                version,
                initial_state,
                initial_ctx,
                idempotency_key,
            } => {
                let should_create = match self.instances.get(&instance_id) {
                    None => true,
                    Some(existing) => existing.read().is_deleted(),
                };
                if should_create {
                    // Older WALs may hold `null` contexts; heal them on replay.
                    let initial_ctx = normalize_ctx(initial_ctx).unwrap_or_else(empty_ctx);
                    let create_request_hash = idempotency_key
                        .as_ref()
                        .map(|_| create_request_fingerprint(&machine, version, &initial_ctx));
                    let mut instance = Instance::new(
                        instance_id.clone(),
                        machine,
                        version,
                        initial_state,
                        initial_ctx,
                        offset,
                    );
                    instance.create_idempotency_key = idempotency_key;
                    instance.create_request_hash = create_request_hash;
                    // A (re)created instance starts with a fresh idempotency scope.
                    self.idempotency_cache.remove(&instance_id);
                    self.instances
                        .insert(instance_id, parking_lot::RwLock::new(instance));
                }
            }

            WalEntry::ApplyEvent {
                instance_id,
                event,
                from_state,
                to_state,
                payload,
                ctx,
                event_id,
                idempotency_key,
            } => {
                if let Some(instance_lock) = self.instances.get(&instance_id) {
                    let mut instance = instance_lock.write();
                    if let Some(key) = idempotency_key {
                        let hash = request_fingerprint(&event, &payload);
                        self.idempotency_cache
                            .entry(instance_id.clone())
                            .or_default()
                            .insert(
                                key,
                                CachedApply {
                                    result: ApplyResult {
                                        from_state,
                                        to_state: to_state.clone(),
                                        ctx: ctx.clone(),
                                        wal_offset: offset,
                                        sequence,
                                        applied: true,
                                    },
                                    request_hash: Some(hash),
                                },
                                self.max_idempotency_keys,
                            );
                    }
                    instance.state = to_state;
                    instance.ctx = normalize_ctx(ctx).unwrap_or_else(empty_ctx);
                    instance.last_wal_offset = offset;
                    instance.local_wal_offset = None;
                    // Mirror apply_transition: an event without an ID clears it.
                    instance.last_event_id = event_id;
                }
            }

            WalEntry::DeleteInstance {
                instance_id,
                deleted_at,
                ..
            } => {
                if let Some(instance_lock) = self.instances.get(&instance_id) {
                    let mut instance = instance_lock.write();
                    if !instance.is_deleted() {
                        // Entries written before the field existed carry no
                        // time: use the replay time (errs late, never early).
                        instance.deleted_at =
                            Some(deleted_at.unwrap_or_else(crate::instance::now_ms));
                    }
                    instance.instance_state = crate::instance::InstanceState::Deleted;
                    instance.last_wal_offset = offset;
                    instance.local_wal_offset = None;
                }
            }

            WalEntry::FlushAll { .. } => self.clear_state(),

            WalEntry::Snapshot { .. } | WalEntry::Checkpoint { .. } => {
                // These don't affect in-memory state
            }
        }

        Ok(())
    }

    /// Applies a replicated WAL entry from a primary server.
    /// Appends the entry to the local WAL, then replays it using the primary's
    /// offset so the replica's in-memory `last_wal_offset` matches the primary's.
    ///
    /// **Restart caveat:** after a replica restart, `replay_wal()` uses local
    /// offsets during recovery, so in-memory offsets revert to local values
    /// until the replica catches up from the primary again. For cross-node
    /// comparisons, use the WAL `sequence` (which matches across nodes).
    ///
    /// Returns the replica's local `(sequence, offset)` after appending.
    pub fn apply_replicated_entry(
        &self,
        primary_offset: u64,
        entry: WalEntry,
    ) -> Result<(u64, u64), CoreError> {
        let _write = self.write_gate.read();
        let (sequence, local_offset) = self.wal.append(&entry)?;
        let local = local_offset.as_u64();
        let instance_id = entry_instance_id(&entry).map(str::to_string);
        let flush = matches!(entry, WalEntry::FlushAll { .. });
        // Use the primary's offset in memory so clients see consistent offsets
        // when reading from any node that's fully caught up. The local
        // sequence matches the primary's, so cached results keep it.
        self.replay_entry_at(sequence, primary_offset, entry)?;
        // Snapshots and compaction work on this node's own WAL (#58).
        if let Some(lock) = instance_id.and_then(|id| self.instances.get(&id)) {
            let mut instance = lock.write();
            if local != instance.last_wal_offset {
                instance.local_wal_offset = Some(local);
            }
        }
        if flush {
            *self.last_flush_offset.write() = Some(local);
        }
        Ok((sequence, local))
    }

    // =========================================================================
    // Machine Definition Management
    // =========================================================================

    /// Registers a machine definition.
    ///
    /// Returns `(checksum, created)` where `created` is `true` if this is a new definition.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rstmdb_core::StateMachineEngine;
    /// # use rstmdb_wal::{WalConfig, FsyncPolicy};
    /// # use serde_json::json;
    /// # let dir = tempfile::TempDir::new().unwrap();
    /// # let engine = StateMachineEngine::new(
    /// #     WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::Never)
    /// # ).unwrap();
    /// let (checksum, created) = engine.put_machine("order", 1, &json!({
    ///     "states": ["created", "paid"],
    ///     "initial": "created",
    ///     "transitions": [
    ///         {"from": "created", "event": "PAY", "to": "paid"}
    ///     ]
    /// })).unwrap();
    ///
    /// assert!(created);
    /// assert!(!checksum.is_empty());
    /// ```
    pub fn put_machine(
        &self,
        name: &str,
        version: u32,
        definition_json: &Value,
    ) -> Result<(String, bool), CoreError> {
        let _write = self.write_gate.read();
        self.put_machine_unlocked(name, version, definition_json)
    }

    fn put_machine_unlocked(
        &self,
        name: &str,
        version: u32,
        definition_json: &Value,
    ) -> Result<(String, bool), CoreError> {
        let key = (name.to_string(), version);

        let validated = {
            let existing = self.definitions.get(&key);
            validate_put_machine(
                name,
                version,
                definition_json,
                existing.as_deref().map(Arc::as_ref),
            )?
        };
        let definition = match validated {
            ValidatedPutMachine::AlreadyExists(checksum) => return Ok((checksum, false)),
            ValidatedPutMachine::Create(def) => def,
        };
        let checksum = definition.checksum.clone();
        let guard_syntax = definition.guard_syntax();

        // Write to WAL (include full definition for replay)
        let entry = WalEntry::PutMachine {
            machine: name.to_string(),
            version,
            definition_hash: checksum.clone(),
            definition: definition_json.clone(),
            guard_syntax,
        };
        self.wal.append(&entry)?;

        // Store
        self.definitions.insert(key, definition);

        Ok((checksum, true))
    }

    /// Gets a machine definition.
    pub fn get_machine(
        &self,
        name: &str,
        version: u32,
    ) -> Result<Arc<MachineDefinition>, CoreError> {
        self.definitions
            .get(&(name.to_string(), version))
            .map(|r| r.clone())
            .ok_or_else(|| CoreError::MachineVersionNotFound {
                machine: name.to_string(),
                version,
            })
    }

    /// Lists all machines and their versions.
    pub fn list_machines(&self) -> HashMap<String, Vec<u32>> {
        let mut result: HashMap<String, Vec<u32>> = HashMap::new();
        for entry in self.definitions.iter() {
            let (name, version) = entry.key();
            result.entry(name.clone()).or_default().push(*version);
        }
        for versions in result.values_mut() {
            versions.sort();
        }
        result
    }

    /// Gets all versions for a specific machine.
    pub fn get_machine_versions(&self, name: &str) -> Vec<u32> {
        let mut versions: Vec<u32> = self
            .definitions
            .iter()
            .filter_map(|entry| {
                let (n, v) = entry.key();
                if n == name {
                    Some(*v)
                } else {
                    None
                }
            })
            .collect();
        versions.sort();
        versions
    }

    // =========================================================================
    // Instance Management
    // =========================================================================

    /// Creates a new instance of a registered state machine.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rstmdb_core::StateMachineEngine;
    /// # use rstmdb_wal::{WalConfig, FsyncPolicy};
    /// # use serde_json::json;
    /// # let dir = tempfile::TempDir::new().unwrap();
    /// # let engine = StateMachineEngine::new(
    /// #     WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::Never)
    /// # ).unwrap();
    /// # engine.put_machine("order", 1, &json!({
    /// #     "states": ["created", "paid"],
    /// #     "initial": "created",
    /// #     "transitions": [{"from": "created", "event": "PAY", "to": "paid"}]
    /// # })).unwrap();
    /// let (instance, wal_offset) = engine.create_instance(
    ///     "order-001", "order", 1,
    ///     json!({"customer": "alice"}),
    ///     None,
    /// ).unwrap();
    ///
    /// assert_eq!(instance.state, "created");
    /// assert_eq!(instance.id, "order-001");
    /// ```
    pub fn create_instance(
        &self,
        instance_id: &str,
        machine: &str,
        version: u32,
        initial_ctx: Value,
        idempotency_key: Option<&str>,
    ) -> Result<(Instance, u64), CoreError> {
        let _write = self.write_gate.read();
        self.create_instance_unlocked(instance_id, machine, version, initial_ctx, idempotency_key)
    }

    fn create_instance_unlocked(
        &self,
        instance_id: &str,
        machine: &str,
        version: u32,
        initial_ctx: Value,
        idempotency_key: Option<&str>,
    ) -> Result<(Instance, u64), CoreError> {
        let validated = {
            let existing = self.instances.get(instance_id).map(|r| r.read().clone());
            let existing_state = existing.as_ref().map(|inst| ExistingInstanceMeta {
                machine: &inst.machine,
                version: inst.version,
                deleted: inst.is_deleted(),
                create_idempotency_key: inst.create_idempotency_key.as_deref(),
                create_request_hash: inst.create_request_hash.as_deref(),
            });
            match validate_create_instance(
                instance_id,
                machine,
                version,
                initial_ctx,
                idempotency_key,
                existing_state.as_ref(),
                self.allow_instance_recreate,
            )? {
                ValidatedCreateInstance::AlreadyCreated => {
                    let inst = existing.expect("AlreadyCreated requires existing instance");
                    let offset = inst.last_wal_offset;
                    return Ok((inst, offset));
                }
                ValidatedCreateInstance::Create {
                    initial_ctx,
                    create_hash,
                } => (initial_ctx, create_hash),
            }
        };
        let (initial_ctx, create_hash) = validated;

        // Get machine definition
        let definition = self.get_machine(machine, version)?;

        // Write to WAL
        let entry = WalEntry::CreateInstance {
            instance_id: instance_id.to_string(),
            machine: machine.to_string(),
            version,
            initial_state: definition.initial.as_str().to_string(),
            initial_ctx: initial_ctx.clone(),
            idempotency_key: idempotency_key.map(|s| s.to_string()),
        };
        let (sequence, offset) = self.wal.append(&entry)?;

        // Create instance
        let mut instance = Instance::new(
            instance_id,
            machine,
            version,
            definition.initial.as_str(),
            initial_ctx,
            offset.as_u64(),
        );
        instance.create_idempotency_key = idempotency_key.map(|s| s.to_string());
        instance.create_request_hash = create_hash;

        // A (re)created instance starts with a fresh idempotency scope.
        self.idempotency_cache.remove(instance_id);

        // Store. A recreate replaces the tombstone in one shard-locked insert,
        // so the id is never absent: a compaction scan that missed it would
        // not account for the tombstone's snapshot. If the append above
        // failed, the tombstone is still in place.
        self.instances
            .insert(instance_id.to_string(), RwLock::new(instance.clone()));

        Ok((instance, sequence))
    }

    /// Gets an instance by ID. Returns `InstanceNotFound` for deleted instances.
    pub fn get_instance(&self, instance_id: &str) -> Result<Instance, CoreError> {
        let instance = self
            .instances
            .get(instance_id)
            .map(|r| r.read().clone())
            .ok_or_else(|| CoreError::InstanceNotFound {
                instance_id: instance_id.to_string(),
            })?;

        if instance.is_deleted() {
            return Err(CoreError::InstanceNotFound {
                instance_id: instance_id.to_string(),
            });
        }

        Ok(instance)
    }

    /// Applies an event to an instance, triggering a state transition.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rstmdb_core::StateMachineEngine;
    /// # use rstmdb_wal::{WalConfig, FsyncPolicy};
    /// # use serde_json::json;
    /// # let dir = tempfile::TempDir::new().unwrap();
    /// # let engine = StateMachineEngine::new(
    /// #     WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::Never)
    /// # ).unwrap();
    /// # engine.put_machine("order", 1, &json!({
    /// #     "states": ["created", "paid"],
    /// #     "initial": "created",
    /// #     "transitions": [{"from": "created", "event": "PAY", "to": "paid"}]
    /// # })).unwrap();
    /// # engine.create_instance("order-001", "order", 1, json!({}), None).unwrap();
    /// let result = engine.apply_event(
    ///     "order-001", "PAY",
    ///     json!({"amount": 99.99}),
    ///     None, None, None, None,
    /// ).unwrap();
    ///
    /// assert_eq!(result.from_state, "created");
    /// assert_eq!(result.to_state, "paid");
    /// assert!(result.applied);
    /// ```
    #[allow(clippy::too_many_arguments)]
    pub fn apply_event(
        &self,
        instance_id: &str,
        event: &str,
        payload: Value,
        expected_state: Option<&str>,
        expected_wal_offset: Option<u64>,
        event_id: Option<&str>,
        idempotency_key: Option<&str>,
    ) -> Result<ApplyResult, CoreError> {
        let _write = self.write_gate.read();
        self.apply_event_unlocked(
            instance_id,
            event,
            payload,
            expected_state,
            expected_wal_offset,
            event_id,
            idempotency_key,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_event_unlocked(
        &self,
        instance_id: &str,
        event: &str,
        payload: Value,
        expected_state: Option<&str>,
        expected_wal_offset: Option<u64>,
        event_id: Option<&str>,
        idempotency_key: Option<&str>,
    ) -> Result<ApplyResult, CoreError> {
        // Get instance (with write lock for the duration)
        let instance_lock =
            self.instances
                .get(instance_id)
                .ok_or_else(|| CoreError::InstanceNotFound {
                    instance_id: instance_id.to_string(),
                })?;

        let mut instance = instance_lock.write();

        // Reject events on deleted instances before consulting the idempotency cache,
        // matching the wire path (`get_instance`) and atomic batch planning.
        if instance.is_deleted() {
            return Err(CoreError::InstanceNotFound {
                instance_id: instance_id.to_string(),
            });
        }

        // Check idempotency cache under the instance lock, so two concurrent
        // requests with the same key cannot both apply. A replay with the
        // same request returns `applied: false`; a different request with the
        // same key fails with `IdempotencyConflict`.
        let incoming_hash = idempotency_key.map(|_| request_fingerprint(event, &payload));
        if let (Some(key), Some(hash)) = (idempotency_key, incoming_hash.as_deref()) {
            if let Some(cached) = self
                .idempotency_cache
                .get(instance_id)
                .and_then(|m| m.get(key).cloned())
            {
                check_event_idempotency_hash(
                    instance_id,
                    key,
                    cached.request_hash.as_deref(),
                    hash,
                )?;
                return Ok(ApplyResult {
                    applied: false,
                    ..cached.result
                });
            }
        }

        // Check expected state and WAL offset
        check_expectations(
            &instance.state,
            instance.last_wal_offset,
            expected_state,
            expected_wal_offset,
        )?;

        // Get machine definition
        let definition = self.get_machine(&instance.machine, instance.version)?;

        // Look up transition and evaluate guard
        let to_state = resolve_transition(&definition, &instance.state, &instance.ctx, event)?;

        // Merge payload into context
        let new_ctx = merge_ctx(&instance.ctx, &payload);

        // Write to WAL
        let entry = WalEntry::ApplyEvent {
            instance_id: instance_id.to_string(),
            event: event.to_string(),
            from_state: instance.state.clone(),
            to_state: to_state.as_str().to_string(),
            payload: payload.clone(),
            ctx: new_ctx.clone(),
            event_id: event_id.map(|s| s.to_string()),
            idempotency_key: idempotency_key.map(|s| s.to_string()),
        };
        let (sequence, offset) = self.wal.append(&entry)?;

        // Build result
        let result = ApplyResult {
            from_state: instance.state.clone(),
            to_state: to_state.as_str().to_string(),
            ctx: new_ctx.clone(),
            wal_offset: offset.as_u64(),
            sequence,
            applied: true,
        };

        // Update instance
        instance.apply_transition(
            to_state.as_str(),
            new_ctx,
            event_id.map(|s| s.to_string()),
            offset.as_u64(),
        );

        // Cache idempotency
        if let Some(key) = idempotency_key {
            self.idempotency_cache
                .entry(instance_id.to_string())
                .or_default()
                .insert(
                    key.to_string(),
                    CachedApply {
                        result: result.clone(),
                        request_hash: incoming_hash,
                    },
                    self.max_idempotency_keys,
                );
        }

        Ok(result)
    }

    /// Deletes an instance (soft delete).
    ///
    /// After deletion, `get_instance` and `apply_event` return `InstanceNotFound`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rstmdb_core::StateMachineEngine;
    /// # use rstmdb_wal::{WalConfig, FsyncPolicy};
    /// # use serde_json::json;
    /// # let dir = tempfile::TempDir::new().unwrap();
    /// # let engine = StateMachineEngine::new(
    /// #     WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::Never)
    /// # ).unwrap();
    /// # engine.put_machine("order", 1, &json!({
    /// #     "states": ["created"], "initial": "created", "transitions": []
    /// # })).unwrap();
    /// # engine.create_instance("i1", "order", 1, json!({}), None).unwrap();
    /// engine.delete_instance("i1", None).unwrap();
    /// assert!(engine.get_instance("i1").is_err());
    /// ```
    pub fn delete_instance(
        &self,
        instance_id: &str,
        idempotency_key: Option<&str>,
    ) -> Result<u64, CoreError> {
        let _write = self.write_gate.read();
        self.delete_instance_unlocked(instance_id, idempotency_key)
    }

    fn delete_instance_unlocked(
        &self,
        instance_id: &str,
        idempotency_key: Option<&str>,
    ) -> Result<u64, CoreError> {
        let instance_lock =
            self.instances
                .get(instance_id)
                .ok_or_else(|| CoreError::InstanceNotFound {
                    instance_id: instance_id.to_string(),
                })?;

        let mut instance = instance_lock.write();

        if instance.is_deleted() {
            // Already deleted, idempotent success
            return Ok(instance.last_wal_offset);
        }

        // Write to WAL, with the delete time: replay and replicas keep it.
        let deleted_at = crate::instance::now_ms();
        let entry = WalEntry::DeleteInstance {
            instance_id: instance_id.to_string(),
            idempotency_key: idempotency_key.map(|s| s.to_string()),
            deleted_at: Some(deleted_at),
        };
        let (_, offset) = self.wal.append(&entry)?;

        // Update instance
        instance.soft_delete_at(offset.as_u64(), deleted_at);

        Ok(offset.as_u64())
    }

    /// Validates a batch of write operations up front, then applies them in order.
    ///
    /// Every operation is checked in order against the current engine state plus
    /// the effects of earlier operations in the same batch while the engine
    /// write gate is held exclusively. If any validation fails, [`BatchError::Rejected`]
    /// is returned without writing anything to the WAL or mutating engine state.
    /// Planned idempotency replays carry their captured outcome directly into
    /// commit so cache evictions triggered by earlier ops cannot invalidate them.
    ///
    /// This mode is not crash-atomic: each committed operation is written as its
    /// own WAL record, so a WAL I/O failure or process crash mid-commit can leave
    /// a committed prefix (reported via [`BatchError::CommitFailed`]), and
    /// replication streams entries as they are appended.
    pub fn apply_batch_atomic(&self, ops: &[BatchOp]) -> Result<Vec<BatchOpResult>, BatchError> {
        let _write = self.write_gate.write();

        let mut plan = BatchPlan::new(self);
        let mut planned_ops = Vec::with_capacity(ops.len());
        for (index, op) in ops.iter().enumerate() {
            let planned = plan
                .check(index, op)
                .map_err(|error| BatchError::Rejected { index, error })?;
            planned_ops.push(planned);
        }

        let mut results = Vec::with_capacity(ops.len());
        for (index, (op, planned)) in ops.iter().zip(planned_ops).enumerate() {
            let result = match planned {
                PlannedOp::Execute => self
                    .commit_batch_op(op)
                    .map_err(|error| BatchError::CommitFailed { index, error })?,
                PlannedOp::ReplayCachedApply {
                    result,
                    machine,
                    version,
                } => BatchOpResult::ApplyEvent {
                    result,
                    machine,
                    version,
                },
                PlannedOp::ReplayBatchApply { source_index } => match &results[source_index] {
                    BatchOpResult::ApplyEvent {
                        result,
                        machine,
                        version,
                    } => BatchOpResult::ApplyEvent {
                        result: ApplyResult {
                            applied: false,
                            ..result.clone()
                        },
                        machine: machine.clone(),
                        version: *version,
                    },
                    _ => unreachable!("ReplayBatchApply always references an ApplyEvent"),
                },
            };
            results.push(result);
        }
        Ok(results)
    }

    /// Applies one validated batch operation. The caller holds the write gate.
    fn commit_batch_op(&self, op: &BatchOp) -> Result<BatchOpResult, CoreError> {
        match op {
            BatchOp::PutMachine {
                machine,
                version,
                definition,
            } => {
                let (checksum, created) =
                    self.put_machine_unlocked(machine, *version, definition)?;
                Ok(BatchOpResult::PutMachine { checksum, created })
            }
            BatchOp::CreateInstance {
                instance_id,
                machine,
                version,
                initial_ctx,
                idempotency_key,
            } => {
                let (instance, sequence) = self.create_instance_unlocked(
                    instance_id,
                    machine,
                    *version,
                    initial_ctx.clone(),
                    idempotency_key.as_deref(),
                )?;
                Ok(BatchOpResult::CreateInstance { instance, sequence })
            }
            BatchOp::ApplyEvent {
                instance_id,
                event,
                payload,
                expected_state,
                expected_wal_offset,
                event_id,
                idempotency_key,
            } => {
                let (machine, version) = self
                    .instances
                    .get(instance_id)
                    .map(|r| {
                        let instance = r.read();
                        (instance.machine.clone(), instance.version)
                    })
                    .unwrap_or_default();
                let result = self.apply_event_unlocked(
                    instance_id,
                    event,
                    payload.clone(),
                    expected_state.as_deref(),
                    *expected_wal_offset,
                    event_id.as_deref(),
                    idempotency_key.as_deref(),
                )?;
                Ok(BatchOpResult::ApplyEvent {
                    result,
                    machine,
                    version,
                })
            }
            BatchOp::DeleteInstance {
                instance_id,
                idempotency_key,
            } => {
                let wal_offset =
                    self.delete_instance_unlocked(instance_id, idempotency_key.as_deref())?;
                Ok(BatchOpResult::DeleteInstance { wal_offset })
            }
        }
    }

    // =========================================================================
    // Administrative
    // =========================================================================

    /// Drops every machine, instance and idempotency record from memory.
    fn clear_state(&self) {
        self.instances.clear();
        self.definitions.clear();
        self.idempotency_cache.clear();
    }

    /// Clears all instances, machine definitions, and idempotency records.
    ///
    /// Durable: a FlushAll marker is appended and fsynced (regardless of the
    /// fsync policy), so recovery never brings the flushed data back. If the
    /// append fails nothing is cleared; once it succeeds memory is cleared
    /// even if the fsync then fails (the error is still returned).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rstmdb_core::StateMachineEngine;
    /// # use rstmdb_wal::{WalConfig, FsyncPolicy};
    /// # use serde_json::json;
    /// # let dir = tempfile::TempDir::new().unwrap();
    /// # let engine = StateMachineEngine::new(
    /// #     WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::Never)
    /// # ).unwrap();
    /// # engine.put_machine("order", 1, &json!({
    /// #     "states": ["created"], "initial": "created", "transitions": []
    /// # })).unwrap();
    /// # engine.create_instance("i1", "order", 1, json!({}), None).unwrap();
    /// let flushed = engine.flush_all().unwrap();
    /// assert_eq!(flushed.instances_removed, 1);
    /// assert_eq!(flushed.machines_removed, 1);
    /// assert_eq!(engine.instance_count(), 0);
    /// ```
    pub fn flush_all(&self) -> Result<FlushAllResult, CoreError> {
        let _write = self.write_gate.write();

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let (_, offset) = self.wal.append(&WalEntry::FlushAll { timestamp })?;
        *self.last_flush_offset.write() = Some(offset.as_u64());

        // The marker is in the WAL now and recovery will honour it, so memory
        // follows it even if the fsync below fails.
        let result = FlushAllResult {
            instances_removed: self.instances.len(),
            machines_removed: self.definitions.len(),
            wal_offset: offset.as_u64(),
        };
        self.clear_state();

        self.wal.sync()?;
        Ok(result)
    }

    // =========================================================================
    // Instance Enumeration (for snapshots/compaction)
    // =========================================================================

    /// Returns all instance IDs.
    pub fn list_instance_ids(&self) -> Vec<String> {
        self.instances.iter().map(|r| r.key().clone()).collect()
    }

    /// Returns clones of all non-deleted instances.
    pub fn get_all_instances(&self) -> Vec<Instance> {
        self.instances
            .iter()
            .map(|r| r.value().read().clone())
            .filter(|i| !i.is_deleted())
            .collect()
    }

    /// Returns the number of instances.
    /// All instances, including soft-deleted ones (as tombstones), each with
    /// its cached idempotency results, read consistently under the instance
    /// lock. Used to build snapshots.
    pub fn instances_for_snapshot(&self) -> Vec<(Instance, Vec<IdempotencyRecord>)> {
        self.instances
            .iter()
            .map(|r| {
                let instance = r.value().read();
                let records = self.idempotency_records(&instance.id);
                (instance.clone(), records)
            })
            .collect()
    }

    /// Cached idempotency results for one instance, oldest first (the order
    /// eviction uses, which is WAL-offset order).
    pub fn idempotency_records(&self, instance_id: &str) -> Vec<IdempotencyRecord> {
        self.idempotency_cache
            .get(instance_id)
            .map(|scope| {
                scope
                    .order
                    .iter()
                    .filter_map(|key| {
                        scope.get(key).map(|entry| IdempotencyRecord {
                            key: key.clone(),
                            from_state: entry.result.from_state.clone(),
                            to_state: entry.result.to_state.clone(),
                            ctx: entry.result.ctx.clone(),
                            wal_offset: entry.result.wal_offset,
                            sequence: entry.result.sequence,
                            request_hash: entry.request_hash.clone(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// All machine definitions, for persisting alongside snapshots.
    pub fn machine_records(&self) -> Result<Vec<MachineRecord>, CoreError> {
        let mut records = Vec::with_capacity(self.definitions.len());
        for entry in self.definitions.iter() {
            let (machine, version) = entry.key();
            records.push(MachineRecord {
                machine: machine.clone(),
                version: *version,
                definition: serde_json::to_value(&entry.value().raw)?,
                guard_syntax: entry.value().guard_syntax(),
            });
        }
        records.sort_by(|a, b| a.machine.cmp(&b.machine).then(a.version.cmp(&b.version)));
        Ok(records)
    }

    pub fn instance_count(&self) -> usize {
        self.instances.len()
    }

    /// `(live, tombstones)` in one pass, without cloning instances. For
    /// gauges refreshed periodically.
    pub fn instance_counts(&self) -> (usize, usize) {
        let mut live = 0;
        let mut tombstones = 0;
        for entry in self.instances.iter() {
            if entry.value().read().is_deleted() {
                tombstones += 1;
            } else {
                live += 1;
            }
        }
        (live, tombstones)
    }

    /// Number of soft-deleted instances (tombstones) still held in memory.
    pub fn tombstone_count(&self) -> usize {
        self.instances
            .iter()
            .filter(|e| e.value().read().is_deleted())
            .count()
    }

    /// True for live instances and tombstones.
    pub fn contains_instance(&self, instance_id: &str) -> bool {
        self.instances.contains_key(instance_id)
    }

    /// Ids of tombstones whose `deleted_at <= cutoff_ms`. Scans without the
    /// write gate; callers re-check through [`Self::purge_tombstone_ids`].
    pub fn expired_tombstones(&self, cutoff_ms: i64) -> Vec<String> {
        self.instances
            .iter()
            .filter(|e| tombstone_expired(&e.value().read(), cutoff_ms))
            .map(|e| e.key().clone())
            .collect()
    }

    /// Remove tombstones whose `deleted_at <= cutoff_ms`, along with their
    /// idempotency cache entries. Returns the number removed.
    pub fn purge_tombstones(&self, cutoff_ms: i64) -> usize {
        self.purge_tombstone_ids(&self.expired_tombstones(cutoff_ms), cutoff_ms)
    }

    /// Removes those of `ids` that are still tombstones expired at
    /// `cutoff_ms`, with their idempotency cache entries. Returns the number
    /// removed.
    ///
    /// The write gate is taken exclusively, and only in batches of
    /// 1024 ids, so a mass expiry pauses client writes and
    /// replication apply briefly and repeatedly rather than for the whole
    /// purge. Each id is re-checked atomically inside `remove_if` (it may
    /// have been re-created since).
    pub fn purge_tombstone_ids(&self, ids: &[String], cutoff_ms: i64) -> usize {
        let mut removed = 0;
        for batch in ids.chunks(PURGE_BATCH) {
            let _gate = self.write_gate.write();
            for id in batch {
                let gone = self
                    .instances
                    .remove_if(id, |_, lock| tombstone_expired(&lock.read(), cutoff_ms))
                    .is_some();
                if gone {
                    self.idempotency_cache.remove(id);
                    removed += 1;
                }
            }
        }
        removed
    }

    // =========================================================================
    // WAL Access
    // =========================================================================

    /// Offset of the last FLUSH_ALL marker, whether found during recovery or
    /// written by [`Self::flush_all`] since. Snapshot store state at or before
    /// it is stale and should be discarded.
    pub fn last_flush_offset(&self) -> Option<u64> {
        *self.last_flush_offset.read()
    }

    /// WAL head once every in-flight mutation has finished updating memory.
    ///
    /// Mechanism: every write path holds `write_gate` (shared or exclusive)
    /// from its WAL append until its in-memory update is visible. Taking the
    /// gate exclusively here waits for those writers to finish and keeps new
    /// ones out while the head is read, so every entry before the returned
    /// head is already visible in memory (machine definitions, instances).
    /// Snapshot passes use it as the point their persisted state reflects:
    /// a write path that appended without holding the gate could be before
    /// this head yet missing from the pass's snapshots, and compaction would
    /// delete an entry recovery needs.
    pub fn quiesced_wal_head(&self) -> Option<u64> {
        let _write = self.write_gate.write();
        self.wal.latest_offset().map(|o| o.as_u64())
    }

    /// Returns a reference to the WAL.
    pub fn wal(&self) -> &Arc<Wal> {
        &self.wal
    }

    /// Syncs the WAL to disk.
    pub fn sync(&self) -> Result<(), CoreError> {
        self.wal.sync()?;
        Ok(())
    }
}

/// Checks the optimistic-concurrency expectations of an event.
fn check_expectations(
    state: &str,
    last_wal_offset: u64,
    expected_state: Option<&str>,
    expected_wal_offset: Option<u64>,
) -> Result<(), CoreError> {
    if let Some(expected) = expected_state {
        if state != expected {
            return Err(CoreError::StateConflict {
                expected: expected.to_string(),
                actual: state.to_string(),
            });
        }
    }
    if let Some(expected) = expected_wal_offset {
        if last_wal_offset != expected {
            return Err(CoreError::WalOffsetConflict {
                expected,
                actual: last_wal_offset,
            });
        }
    }
    Ok(())
}

/// Looks up the transition for `event` from `state` and evaluates its guard
/// against `ctx`. Returns the target state.
fn resolve_transition(
    definition: &MachineDefinition,
    state: &str,
    ctx: &Value,
    event: &str,
) -> Result<State, CoreError> {
    let current_state = State::from(state);
    let (to_state, guard) = definition
        .get_transition(&current_state, event)
        .ok_or_else(|| CoreError::InvalidTransition {
            state: state.to_string(),
            event: event.to_string(),
        })?;

    // Strict guard mode: a missing field fails closed before evaluation, so it can never
    // make a negated guard or an inequality pass.
    if definition.strict_guards() {
        if let Some(path) = guard.and_then(|g| g.first_missing_path(ctx)) {
            return Err(CoreError::GuardUnknown {
                path: format!("ctx.{}", path),
                reason: format!(
                    "strict_guards: transition '{}' -> '{}' on event '{}'",
                    state,
                    to_state.as_str(),
                    event
                ),
            });
        }
    }

    if !GuardEvaluator::evaluate_opt(guard, ctx) {
        return Err(CoreError::GuardFailed {
            reason: format!(
                "guard failed for transition '{}' -> '{}' on event '{}'",
                state,
                to_state.as_str(),
                event
            ),
        });
    }

    Ok(to_state.clone())
}

/// One write operation of an atomic batch.
#[derive(Debug, Clone)]
pub enum BatchOp {
    /// Register a machine definition (see [`StateMachineEngine::put_machine`]).
    PutMachine {
        machine: String,
        version: u32,
        definition: Value,
    },
    /// Create an instance (see [`StateMachineEngine::create_instance`]).
    CreateInstance {
        instance_id: String,
        machine: String,
        version: u32,
        initial_ctx: Value,
        idempotency_key: Option<String>,
    },
    /// Apply an event (see [`StateMachineEngine::apply_event`]).
    ///
    /// An `expected_wal_offset` on an instance that an earlier op of the same
    /// batch changed always conflicts: its new offset is only assigned at commit.
    ApplyEvent {
        instance_id: String,
        event: String,
        payload: Value,
        expected_state: Option<String>,
        expected_wal_offset: Option<u64>,
        event_id: Option<String>,
        idempotency_key: Option<String>,
    },
    /// Soft-delete an instance (see [`StateMachineEngine::delete_instance`]).
    DeleteInstance {
        instance_id: String,
        idempotency_key: Option<String>,
    },
}

/// Result of one committed atomic batch operation, in the shape the matching
/// single operation method returns.
#[derive(Debug, Clone)]
pub enum BatchOpResult {
    PutMachine {
        checksum: String,
        created: bool,
    },
    CreateInstance {
        instance: Instance,
        sequence: u64,
    },
    ApplyEvent {
        result: ApplyResult,
        /// Machine of the instance the event was applied to.
        machine: String,
        /// Machine version of the instance the event was applied to.
        version: u32,
    },
    DeleteInstance {
        wal_offset: u64,
    },
}

/// Why an atomic batch did not commit.
#[derive(Debug)]
pub enum BatchError {
    /// Validation rejected the operation at `index`. Nothing was written.
    Rejected { index: usize, error: CoreError },
    /// Writing the operation at `index` failed (an I/O error). The `index`
    /// operations before it are committed.
    CommitFailed { index: usize, error: CoreError },
}

impl BatchError {
    /// Index of the operation that failed.
    pub fn index(&self) -> usize {
        match self {
            BatchError::Rejected { index, .. } | BatchError::CommitFailed { index, .. } => *index,
        }
    }

    /// Number of operations that were committed before the failure.
    pub fn committed(&self) -> usize {
        match self {
            BatchError::Rejected { .. } => 0,
            BatchError::CommitFailed { index, .. } => *index,
        }
    }

    /// The error of the failing operation.
    pub fn error(&self) -> &CoreError {
        match self {
            BatchError::Rejected { error, .. } | BatchError::CommitFailed { error, .. } => error,
        }
    }
}

/// An instance as it would be after the batch operations validated so far.
#[derive(Debug, Clone)]
struct PlannedInstance {
    machine: String,
    version: u32,
    state: String,
    ctx: Value,
    deleted: bool,
    /// Offset of the instance before this batch (0 if the batch creates it).
    last_wal_offset: u64,
    /// True once an earlier op of the batch changed the instance. Its new
    /// offset is only assigned at commit, so an offset expectation conflicts.
    changed: bool,
    create_idempotency_key: Option<String>,
    create_request_hash: Option<String>,
}

/// Resolves a persisted `guard_syntax` value, rejecting versions this binary
/// does not know (written by a newer server).
fn guard_parse_mode_for(
    machine: &str,
    version: u32,
    guard_syntax: u8,
) -> Result<GuardParseMode, CoreError> {
    GuardParseMode::from_guard_syntax(guard_syntax).ok_or_else(|| CoreError::InvalidDefinition {
        reason: format!(
            "machine '{}:{}' uses guard_syntax {}, which this server does not support \
             (max {}); upgrade the server",
            machine,
            version,
            guard_syntax,
            rstmdb_wal::GUARD_SYNTAX_STRICT
        ),
    })
}

enum ValidatedPutMachine {
    AlreadyExists(String),
    Create(Arc<MachineDefinition>),
}

fn validate_put_machine(
    name: &str,
    version: u32,
    definition_json: &Value,
    existing: Option<&MachineDefinition>,
) -> Result<ValidatedPutMachine, CoreError> {
    // A re-PUT of an already stored version is parsed with the rules it was
    // stored under, so resending a pre-upgrade (legacy) definition unchanged
    // still matches its checksum instead of failing the newer guard syntax.
    let mode = existing.map_or(GuardParseMode::Strict, MachineDefinition::guard_parse_mode);
    let definition = MachineDefinition::from_json_with_mode(name, version, definition_json, mode)?;
    if let Some(existing) = existing {
        if existing.checksum != definition.checksum {
            return Err(CoreError::MachineVersionExists {
                machine: name.to_string(),
                version,
            });
        }
        return Ok(ValidatedPutMachine::AlreadyExists(
            existing.checksum.clone(),
        ));
    }
    Ok(ValidatedPutMachine::Create(Arc::new(definition)))
}

struct ExistingInstanceMeta<'a> {
    machine: &'a str,
    version: u32,
    deleted: bool,
    create_idempotency_key: Option<&'a str>,
    create_request_hash: Option<&'a str>,
}

enum ValidatedCreateInstance {
    AlreadyCreated,
    Create {
        initial_ctx: Value,
        create_hash: Option<String>,
    },
}

fn validate_create_instance(
    instance_id: &str,
    machine: &str,
    version: u32,
    initial_ctx: Value,
    idempotency_key: Option<&str>,
    existing: Option<&ExistingInstanceMeta<'_>>,
    allow_instance_recreate: bool,
) -> Result<ValidatedCreateInstance, CoreError> {
    // The context is always a JSON object; an omitted/null initial_ctx
    // means `{}` (anything else would make later payload merges no-ops).
    let initial_ctx = normalize_ctx(initial_ctx).ok_or_else(|| CoreError::InvalidContext {
        reason: "initial_ctx must be a JSON object".to_string(),
    })?;

    // Idempotent retry: the live instance was created by a request with
    // the same key; reject if machine/version/initial_ctx differs.
    let create_hash =
        idempotency_key.map(|_| create_request_fingerprint(machine, version, &initial_ctx));
    if let (Some(key), Some(incoming_hash), Some(existing_inst)) =
        (idempotency_key, create_hash.as_deref(), existing)
    {
        if !existing_inst.deleted && existing_inst.create_idempotency_key == Some(key) {
            let matches = existing_inst.machine == machine
                && existing_inst.version == version
                && existing_inst
                    .create_request_hash
                    .is_none_or(|h| h == incoming_hash);
            if matches {
                return Ok(ValidatedCreateInstance::AlreadyCreated);
            }
            return Err(CoreError::IdempotencyConflict {
                instance_id: instance_id.to_string(),
                key: key.to_string(),
            });
        }
    }

    // A deleted id may be recreated (the new instance replaces the tombstone).
    if let Some(existing_inst) = existing {
        if !(existing_inst.deleted && allow_instance_recreate) {
            return Err(CoreError::InstanceExists {
                instance_id: instance_id.to_string(),
            });
        }
    }

    Ok(ValidatedCreateInstance::Create {
        initial_ctx,
        create_hash,
    })
}

fn check_event_idempotency_hash(
    instance_id: &str,
    key: &str,
    recorded_hash: Option<&str>,
    incoming_hash: &str,
) -> Result<(), CoreError> {
    if recorded_hash.is_some_and(|recorded| recorded != incoming_hash) {
        return Err(CoreError::IdempotencyConflict {
            instance_id: instance_id.to_string(),
            key: key.to_string(),
        });
    }
    Ok(())
}

enum PlannedOp {
    Execute,
    ReplayCachedApply {
        result: ApplyResult,
        machine: String,
        version: u32,
    },
    ReplayBatchApply {
        source_index: usize,
    },
}

/// Validation overlay for an atomic batch: the engine state plus the effects
/// of the operations checked so far. Shares core validation helpers with the
/// single-op paths without mutating engine state or writing to the WAL.
struct BatchPlan<'a> {
    engine: &'a StateMachineEngine,
    definitions: HashMap<(String, u32), Arc<MachineDefinition>>,
    instances: HashMap<String, PlannedInstance>,
    applied_keys: HashMap<String, HashMap<String, (Option<String>, usize)>>,
    reset_idempotency: HashSet<String>,
}

impl<'a> BatchPlan<'a> {
    fn new(engine: &'a StateMachineEngine) -> Self {
        Self {
            engine,
            definitions: HashMap::new(),
            instances: HashMap::new(),
            applied_keys: HashMap::new(),
            reset_idempotency: HashSet::new(),
        }
    }

    fn definition(&self, machine: &str, version: u32) -> Option<Arc<MachineDefinition>> {
        let key = (machine.to_string(), version);
        self.definitions
            .get(&key)
            .cloned()
            .or_else(|| self.engine.definitions.get(&key).map(|r| r.clone()))
    }

    fn instance(&self, instance_id: &str) -> Option<PlannedInstance> {
        if let Some(planned) = self.instances.get(instance_id) {
            return Some(planned.clone());
        }
        self.engine.instances.get(instance_id).map(|r| {
            let instance = r.read();
            PlannedInstance {
                machine: instance.machine.clone(),
                version: instance.version,
                state: instance.state.clone(),
                ctx: instance.ctx.clone(),
                deleted: instance.is_deleted(),
                last_wal_offset: instance.last_wal_offset,
                changed: false,
                create_idempotency_key: instance.create_idempotency_key.clone(),
                create_request_hash: instance.create_request_hash.clone(),
            }
        })
    }

    fn check(&mut self, index: usize, op: &BatchOp) -> Result<PlannedOp, CoreError> {
        match op {
            BatchOp::PutMachine {
                machine,
                version,
                definition,
            } => {
                let existing = self.definition(machine, *version);
                match validate_put_machine(machine, *version, definition, existing.as_deref())? {
                    ValidatedPutMachine::AlreadyExists(_) => Ok(PlannedOp::Execute),
                    ValidatedPutMachine::Create(new_def) => {
                        self.definitions
                            .insert((machine.clone(), *version), new_def);
                        Ok(PlannedOp::Execute)
                    }
                }
            }

            BatchOp::CreateInstance {
                instance_id,
                machine,
                version,
                initial_ctx,
                idempotency_key,
            } => {
                let existing = self.instance(instance_id);
                let existing_meta = existing.as_ref().map(|inst| ExistingInstanceMeta {
                    machine: &inst.machine,
                    version: inst.version,
                    deleted: inst.deleted,
                    create_idempotency_key: inst.create_idempotency_key.as_deref(),
                    create_request_hash: inst.create_request_hash.as_deref(),
                });
                let (initial_ctx, create_hash) = match validate_create_instance(
                    instance_id,
                    machine,
                    *version,
                    initial_ctx.clone(),
                    idempotency_key.as_deref(),
                    existing_meta.as_ref(),
                    self.engine.allow_instance_recreate,
                )? {
                    ValidatedCreateInstance::AlreadyCreated => return Ok(PlannedOp::Execute),
                    ValidatedCreateInstance::Create {
                        initial_ctx,
                        create_hash,
                    } => (initial_ctx, create_hash),
                };
                let definition = self.definition(machine, *version).ok_or_else(|| {
                    CoreError::MachineVersionNotFound {
                        machine: machine.clone(),
                        version: *version,
                    }
                })?;
                self.applied_keys.remove(instance_id);
                self.reset_idempotency.insert(instance_id.clone());
                self.instances.insert(
                    instance_id.clone(),
                    PlannedInstance {
                        machine: machine.clone(),
                        version: *version,
                        state: definition.initial.as_str().to_string(),
                        ctx: initial_ctx,
                        deleted: false,
                        last_wal_offset: 0,
                        changed: true,
                        create_idempotency_key: idempotency_key.clone(),
                        create_request_hash: create_hash,
                    },
                );
                Ok(PlannedOp::Execute)
            }

            BatchOp::ApplyEvent {
                instance_id,
                event,
                payload,
                expected_state,
                expected_wal_offset,
                event_id: _,
                idempotency_key,
            } => {
                let not_found = || CoreError::InstanceNotFound {
                    instance_id: instance_id.clone(),
                };
                let mut planned = self.instance(instance_id).ok_or_else(not_found)?;
                if planned.deleted {
                    return Err(not_found());
                }
                let incoming_hash = idempotency_key
                    .as_deref()
                    .map(|_| request_fingerprint(event, payload));
                if let (Some(key), Some(hash)) =
                    (idempotency_key.as_deref(), incoming_hash.as_deref())
                {
                    if let Some((recorded_hash, source_index)) =
                        self.applied_keys.get(instance_id).and_then(|m| m.get(key))
                    {
                        check_event_idempotency_hash(
                            instance_id,
                            key,
                            recorded_hash.as_deref(),
                            hash,
                        )?;
                        return Ok(PlannedOp::ReplayBatchApply {
                            source_index: *source_index,
                        });
                    }
                    if !self.reset_idempotency.contains(instance_id) {
                        if let Some(cached) = self
                            .engine
                            .idempotency_cache
                            .get(instance_id)
                            .and_then(|m| m.get(key).cloned())
                        {
                            check_event_idempotency_hash(
                                instance_id,
                                key,
                                cached.request_hash.as_deref(),
                                hash,
                            )?;
                            return Ok(PlannedOp::ReplayCachedApply {
                                result: ApplyResult {
                                    applied: false,
                                    ..cached.result
                                },
                                machine: planned.machine,
                                version: planned.version,
                            });
                        }
                    }
                }
                check_expectations(
                    &planned.state,
                    planned.last_wal_offset,
                    expected_state.as_deref(),
                    None,
                )?;
                if let Some(expected) = *expected_wal_offset {
                    // After an earlier op of the batch changed the instance, the
                    // offset this op would see is only assigned at commit, so no
                    // expectation can match; `actual` reports the pre-batch offset.
                    if planned.changed || planned.last_wal_offset != expected {
                        return Err(CoreError::WalOffsetConflict {
                            expected,
                            actual: planned.last_wal_offset,
                        });
                    }
                }
                let definition = self
                    .definition(&planned.machine, planned.version)
                    .ok_or_else(|| CoreError::MachineVersionNotFound {
                        machine: planned.machine.clone(),
                        version: planned.version,
                    })?;
                let to_state =
                    resolve_transition(&definition, &planned.state, &planned.ctx, event)?;

                planned.ctx = merge_ctx(&planned.ctx, payload);
                planned.state = to_state.as_str().to_string();
                planned.changed = true;
                self.instances.insert(instance_id.clone(), planned);
                if let Some(key) = idempotency_key {
                    self.applied_keys
                        .entry(instance_id.clone())
                        .or_default()
                        .insert(key.clone(), (incoming_hash, index));
                }
                Ok(PlannedOp::Execute)
            }

            BatchOp::DeleteInstance { instance_id, .. } => {
                let mut planned =
                    self.instance(instance_id)
                        .ok_or_else(|| CoreError::InstanceNotFound {
                            instance_id: instance_id.clone(),
                        })?;
                if !planned.deleted {
                    planned.deleted = true;
                    planned.changed = true;
                    self.instances.insert(instance_id.clone(), planned);
                }
                Ok(PlannedOp::Execute)
            }
        }
    }
}

/// Merges payload into context.
fn empty_ctx() -> Value {
    Value::Object(serde_json::Map::new())
}

/// `null` -> `{}`, objects unchanged, anything else -> `None` (invalid).
fn normalize_ctx(ctx: Value) -> Option<Value> {
    match ctx {
        Value::Null => Some(empty_ctx()),
        Value::Object(_) => Some(ctx),
        _ => None,
    }
}

fn entry_instance_id(entry: &WalEntry) -> Option<&str> {
    match entry {
        WalEntry::CreateInstance { instance_id, .. }
        | WalEntry::ApplyEvent { instance_id, .. }
        | WalEntry::DeleteInstance { instance_id, .. } => Some(instance_id),
        _ => None,
    }
}

fn merge_ctx(ctx: &Value, payload: &Value) -> Value {
    match (ctx, payload) {
        (Value::Object(ctx_map), Value::Object(payload_map)) => {
            let mut result = ctx_map.clone();
            for (k, v) in payload_map {
                result.insert(k.clone(), v.clone());
            }
            Value::Object(result)
        }
        _ => ctx.clone(),
    }
}

/// Tombstones purged per exclusive write-gate acquisition.
const PURGE_BATCH: usize = 1024;

/// True when `instance` is a tombstone deleted at or before `cutoff_ms`.
fn tombstone_expired(instance: &Instance, cutoff_ms: i64) -> bool {
    instance.is_deleted() && instance.deleted_at.is_some_and(|t| t <= cutoff_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstmdb_wal::{FsyncPolicy, GUARD_SYNTAX_STRICT};
    use serde_json::json;
    use tempfile::TempDir;

    fn test_engine() -> (TempDir, StateMachineEngine) {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let engine = StateMachineEngine::new(config).unwrap();
        (dir, engine)
    }

    fn reopen_with(dir: &TempDir, recovery: RecoveryState) -> StateMachineEngine {
        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        StateMachineEngine::new_with_recovery(config, recovery).unwrap()
    }

    fn sample_definition() -> Value {
        json!({
            "states": ["created", "paid", "shipped"],
            "initial": "created",
            "transitions": [
                {"from": "created", "event": "PAY", "to": "paid"},
                {"from": "paid", "event": "SHIP", "to": "shipped", "guard": "ctx.items_ready"}
            ]
        })
    }

    #[test]
    fn test_put_and_get_machine() {
        let (_dir, engine) = test_engine();

        let (checksum, created) = engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        assert!(created);
        assert!(!checksum.is_empty());

        let def = engine.get_machine("order", 1).unwrap();
        assert_eq!(def.name, "order");
        assert_eq!(def.version, 1);
    }

    #[test]
    fn test_put_machine_idempotent() {
        let (_dir, engine) = test_engine();

        let (checksum1, created1) = engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        assert!(created1);

        let (checksum2, created2) = engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        assert!(!created2);
        assert_eq!(checksum1, checksum2);
    }

    #[test]
    fn test_create_and_get_instance() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();

        let (instance, _) = engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();

        assert_eq!(instance.id, "i-1");
        assert_eq!(instance.state, "created");

        let fetched = engine.get_instance("i-1").unwrap();
        assert_eq!(fetched.id, "i-1");
    }

    #[test]
    fn test_apply_event() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();

        let result = engine
            .apply_event("i-1", "PAY", json!({"amount": 100}), None, None, None, None)
            .unwrap();

        assert_eq!(result.from_state, "created");
        assert_eq!(result.to_state, "paid");
        assert!(result.applied);

        let instance = engine.get_instance("i-1").unwrap();
        assert_eq!(instance.state, "paid");
        assert_eq!(instance.ctx["amount"], 100);
    }

    #[test]
    fn test_guard_evaluation() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({"items_ready": false}), None)
            .unwrap();
        engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, None)
            .unwrap();

        // Guard should fail
        let result = engine.apply_event("i-1", "SHIP", json!({}), None, None, None, None);
        assert!(matches!(result, Err(CoreError::GuardFailed { .. })));

        // Set items_ready and try again
        engine
            .apply_event(
                "i-1",
                "SHIP",
                json!({"items_ready": true}),
                None,
                None,
                None,
                None,
            )
            .unwrap_err(); // Still fails because ctx wasn't updated

        // Create new instance with items_ready
        engine
            .create_instance("i-2", "order", 1, json!({"items_ready": true}), None)
            .unwrap();
        engine
            .apply_event("i-2", "PAY", json!({}), None, None, None, None)
            .unwrap();
        let result = engine
            .apply_event("i-2", "SHIP", json!({}), None, None, None, None)
            .unwrap();
        assert_eq!(result.to_state, "shipped");
    }

    fn gate_definition(strict: bool) -> Value {
        let mut def = json!({
            "states": ["open", "done"],
            "initial": "open",
            "transitions": [
                {"from": "open", "event": "CLOSE", "to": "done", "guard": "!ctx.blocked"},
                {"from": "open", "event": "ACCEPT", "to": "done", "guard": "ctx.status != \"rejected\""}
            ]
        });
        if strict {
            def["strict_guards"] = json!(true);
        }
        def
    }

    /// Guards see the context from before the event: the event's own
    /// payload cannot satisfy them (docs/concepts/valid-time.md relies on
    /// this, and so does any compare-and-set use of guards).
    #[test]
    fn guard_does_not_see_the_incoming_payload() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("o", "order", 1, json!({}), None)
            .unwrap();
        engine
            .apply_event("o", "PAY", json!({}), None, None, None, None)
            .unwrap();

        // SHIP is guarded on ctx.items_ready; carrying it in the payload
        // does not pass the guard, and nothing is merged.
        let err = engine
            .apply_event(
                "o",
                "SHIP",
                json!({"items_ready": true}),
                None,
                None,
                None,
                None,
            )
            .unwrap_err();
        assert!(matches!(err, CoreError::GuardFailed { .. }), "{err:?}");
        let inst = engine.get_instance("o").unwrap();
        assert_eq!(inst.state, "paid");
        assert!(inst.ctx.get("items_ready").is_none());
    }

    #[test]
    fn test_strict_guards_reject_missing_negated_field() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("gate", 1, &gate_definition(true))
            .unwrap();
        engine
            .create_instance("g-1", "gate", 1, json!({"other": 1}), None)
            .unwrap();
        let before = engine.get_instance("g-1").unwrap();
        let wal_seq_before = engine.wal().next_sequence();

        let err = engine
            .apply_event("g-1", "CLOSE", json!({}), None, None, None, None)
            .unwrap_err();
        match &err {
            CoreError::GuardUnknown { path, .. } => assert_eq!(path, "ctx.blocked"),
            other => panic!("expected GuardUnknown, got {:?}", other),
        }
        assert_eq!(err.error_code(), "GUARD_UNKNOWN");
        assert!(err.to_string().contains("ctx.blocked"));

        let after = engine.get_instance("g-1").unwrap();
        assert_eq!(after.state, "open");
        assert_eq!(after.ctx, before.ctx);
        assert_eq!(after.last_wal_offset, before.last_wal_offset);
        assert_eq!(engine.wal().next_sequence(), wal_seq_before);
    }

    #[test]
    fn test_strict_guards_reject_missing_field_in_inequality() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("gate", 1, &gate_definition(true))
            .unwrap();
        engine
            .create_instance("g-1", "gate", 1, json!({}), None)
            .unwrap();

        let err = engine
            .apply_event("g-1", "ACCEPT", json!({}), None, None, None, None)
            .unwrap_err();
        match &err {
            CoreError::GuardUnknown { path, .. } => assert_eq!(path, "ctx.status"),
            other => panic!("expected GuardUnknown, got {:?}", other),
        }
        assert_eq!(engine.get_instance("g-1").unwrap().state, "open");
    }

    #[test]
    fn test_strict_guards_evaluate_present_fields_normally() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("gate", 1, &gate_definition(true))
            .unwrap();

        // Present and true: the negated guard fails the ordinary way.
        engine
            .create_instance("g-1", "gate", 1, json!({"blocked": true}), None)
            .unwrap();
        let result = engine.apply_event("g-1", "CLOSE", json!({}), None, None, None, None);
        assert!(matches!(result, Err(CoreError::GuardFailed { .. })));

        // Present and false: passes.
        engine
            .create_instance("g-2", "gate", 1, json!({"blocked": false}), None)
            .unwrap();
        let result = engine
            .apply_event("g-2", "CLOSE", json!({}), None, None, None, None)
            .unwrap();
        assert_eq!(result.to_state, "done");

        // Present with an explicit null is a present field, not a missing one.
        engine
            .create_instance("g-3", "gate", 1, json!({"blocked": null}), None)
            .unwrap();
        let result = engine
            .apply_event("g-3", "CLOSE", json!({}), None, None, None, None)
            .unwrap();
        assert_eq!(result.to_state, "done");
    }

    #[test]
    fn test_lenient_guards_keep_missing_field_as_null() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("gate", 1, &gate_definition(false))
            .unwrap();
        engine
            .create_instance("g-1", "gate", 1, json!({}), None)
            .unwrap();
        let result = engine
            .apply_event("g-1", "CLOSE", json!({}), None, None, None, None)
            .unwrap();
        assert_eq!(result.to_state, "done");
    }

    #[test]
    fn test_strict_guards_survive_wal_replay() {
        let dir = TempDir::new().unwrap();
        let config = || {
            WalConfig::new(dir.path())
                .with_segment_size(4096)
                .with_fsync_policy(FsyncPolicy::EveryWrite)
        };
        {
            let engine = StateMachineEngine::new(config()).unwrap();
            engine
                .put_machine("gate", 1, &gate_definition(true))
                .unwrap();
            engine
                .create_instance("g-1", "gate", 1, json!({}), None)
                .unwrap();
        }

        let engine = StateMachineEngine::new(config()).unwrap();
        assert!(engine.get_machine("gate", 1).unwrap().strict_guards());
        let result = engine.apply_event("g-1", "CLOSE", json!({}), None, None, None, None);
        assert!(matches!(result, Err(CoreError::GuardUnknown { .. })));
    }

    #[test]
    fn test_strict_guards_survive_recovery_state_without_wal() {
        let (_dir1, engine) = test_engine();
        engine
            .put_machine("gate", 1, &gate_definition(true))
            .unwrap();
        engine
            .create_instance("g-1", "gate", 1, json!({}), None)
            .unwrap();
        let (inst, records) = engine
            .instances_for_snapshot()
            .into_iter()
            .find(|(i, _)| i.id == "g-1")
            .unwrap();
        let snapshot = InstanceSnapshot::from_instance(&inst, "s-g1").with_idempotency(records);
        let machines = engine.machine_records().unwrap();
        let machines_wal_offset = engine.wal().latest_offset().unwrap().as_u64();
        drop(engine);

        // Recover into a fresh directory with no PutMachine WAL entries (compacted state).
        let dir2 = TempDir::new().unwrap();
        let recovered = reopen_with(
            &dir2,
            RecoveryState {
                machines,
                snapshots: vec![snapshot],
                machines_wal_offset,
            },
        );
        assert!(recovered.get_machine("gate", 1).unwrap().strict_guards());
        let err = recovered
            .apply_event("g-1", "CLOSE", json!({}), None, None, None, None)
            .unwrap_err();
        assert!(matches!(err, CoreError::GuardUnknown { .. }));
    }

    #[test]
    fn test_put_machine_rejects_empty_guard_path_segments() {
        let (_dir, engine) = test_engine();
        for bad_guard in ["ctx.a.", "ctx.a..b"] {
            let def = json!({
                "states": ["open", "done"],
                "initial": "open",
                "strict_guards": true,
                "transitions": [
                    {"from": "open", "event": "GO", "to": "done", "guard": bad_guard}
                ]
            });
            let err = engine.put_machine("bad_path", 1, &def).unwrap_err();
            assert!(
                matches!(err, CoreError::InvalidGuard { .. }),
                "expected InvalidGuard for {bad_guard}, got {err:?}"
            );
        }
    }

    #[test]
    fn test_invalid_transition() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();

        let result = engine.apply_event("i-1", "SHIP", json!({}), None, None, None, None);
        assert!(matches!(result, Err(CoreError::InvalidTransition { .. })));
    }

    #[test]
    fn test_state_conflict() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();

        let result = engine.apply_event(
            "i-1",
            "PAY",
            json!({}),
            Some("paid"), // Wrong expected state
            None,
            None,
            None,
        );
        assert!(matches!(result, Err(CoreError::StateConflict { .. })));
    }

    #[test]
    fn test_idempotency() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();

        let result1 = engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("key-1"))
            .unwrap();

        let result2 = engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("key-1"))
            .unwrap();

        assert_eq!(result1.wal_offset, result2.wal_offset);
        assert_eq!(result1.to_state, result2.to_state);
    }

    // =========================================================================
    // Context Normalization Tests
    // =========================================================================

    #[test]
    fn test_null_initial_ctx_becomes_empty_object() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        let (instance, _) = engine
            .create_instance("i-1", "order", 1, Value::Null, None)
            .unwrap();
        assert_eq!(instance.ctx, json!({}));

        // Payloads merge (previously a null ctx silently dropped them).
        engine
            .apply_event(
                "i-1",
                "PAY",
                json!({"items_ready": true}),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            engine.get_instance("i-1").unwrap().ctx,
            json!({"items_ready": true})
        );
        drop(engine);

        let engine = reopen(&dir);
        assert_eq!(
            engine.get_instance("i-1").unwrap().ctx,
            json!({"items_ready": true})
        );
    }

    #[test]
    fn test_non_object_initial_ctx_rejected() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        for bad in [json!([1, 2]), json!("x"), json!(3)] {
            let err = engine
                .create_instance("i-1", "order", 1, bad, None)
                .unwrap_err();
            assert_eq!(err.error_code(), "BAD_REQUEST");
        }
    }

    #[test]
    fn test_replay_heals_legacy_null_ctx() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        // Simulate a WAL written by an older server that stored `null`.
        engine
            .wal()
            .append(&WalEntry::CreateInstance {
                instance_id: "legacy".to_string(),
                machine: "order".to_string(),
                version: 1,
                initial_state: "created".to_string(),
                initial_ctx: Value::Null,
                idempotency_key: None,
            })
            .unwrap();
        drop(engine);

        let engine = reopen(&dir);
        assert_eq!(engine.get_instance("legacy").unwrap().ctx, json!({}));
        engine
            .apply_event("legacy", "PAY", json!({"a": 1}), None, None, None, None)
            .unwrap();
        assert_eq!(engine.get_instance("legacy").unwrap().ctx, json!({"a": 1}));
    }

    // =========================================================================
    // Durable Idempotency Tests
    // =========================================================================

    fn reopen(dir: &TempDir) -> StateMachineEngine {
        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        StateMachineEngine::new(config).unwrap()
    }

    /// A delete written before entries carried a time is stamped with the
    /// replay time (errs late, never early).
    #[test]
    fn replayed_legacy_delete_sets_deleted_at() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();
        engine
            .wal()
            .append(&WalEntry::DeleteInstance {
                instance_id: "i-1".to_string(),
                idempotency_key: None,
                deleted_at: None,
            })
            .unwrap();
        drop(engine);

        let before = crate::instance::now_ms();
        let engine = reopen(&dir);
        let tombstone = engine
            .instances_for_snapshot()
            .into_iter()
            .map(|(i, _)| i)
            .find(|i| i.id == "i-1")
            .expect("tombstone present");
        assert!(tombstone.is_deleted());
        assert!(tombstone.deleted_at.unwrap() >= before);
    }

    #[test]
    fn test_idempotent_replay_reports_not_applied() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();

        let first = engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("k"))
            .unwrap();
        let replay = engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("k"))
            .unwrap();

        assert!(first.applied);
        assert!(!replay.applied);
        assert_eq!(first.wal_offset, replay.wal_offset);
        assert_eq!(engine.get_instance("i-1").unwrap().state, "paid");
    }

    #[test]
    fn test_apply_idempotency_survives_restart() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();
        let first = engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("pay-1"))
            .unwrap();
        drop(engine);

        let engine = reopen(&dir);
        let retry = engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("pay-1"))
            .unwrap();

        assert!(!retry.applied, "retry after restart must not re-apply");
        assert_eq!(retry.wal_offset, first.wal_offset);
        assert_eq!(retry.to_state, "paid");
        assert_eq!(engine.get_instance("i-1").unwrap().state, "paid");
    }

    #[test]
    fn test_create_idempotency() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        let (created, _) = engine
            .create_instance("i-1", "order", 1, json!({"a": 1}), Some("create-1"))
            .unwrap();

        // Same key: returns the existing instance.
        let (again, _) = engine
            .create_instance("i-1", "order", 1, json!({"a": 1}), Some("create-1"))
            .unwrap();
        assert_eq!(again.last_wal_offset, created.last_wal_offset);

        // Different key, or no key: still a conflict.
        assert!(matches!(
            engine.create_instance("i-1", "order", 1, json!({}), Some("other")),
            Err(CoreError::InstanceExists { .. })
        ));
        assert!(matches!(
            engine.create_instance("i-1", "order", 1, json!({}), None),
            Err(CoreError::InstanceExists { .. })
        ));
        drop(engine);

        // Survives restart.
        let engine = reopen(&dir);
        let (after, _) = engine
            .create_instance("i-1", "order", 1, json!({"a": 1}), Some("create-1"))
            .unwrap();
        assert_eq!(after.last_wal_offset, created.last_wal_offset);
    }

    #[test]
    fn test_recreated_instance_gets_fresh_idempotency_scope() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();
        engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("k"))
            .unwrap();
        engine.delete_instance("i-1", None).unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();

        let r = engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("k"))
            .unwrap();
        assert!(r.applied, "key from the deleted incarnation must not match");
        drop(engine);

        // Replay must reach the same conclusion.
        let engine = reopen(&dir);
        let r = engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("k"))
            .unwrap();
        assert!(!r.applied);
    }

    #[test]
    fn test_concurrent_same_key_applies_once() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();
        let engine = Arc::new(engine);

        let applied: usize = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let engine = engine.clone();
                    s.spawn(move || {
                        engine
                            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("same"))
                            .map(|r| r.applied)
                            .unwrap_or(false)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap() as usize)
                .sum()
        });

        assert_eq!(applied, 1);
        assert_eq!(engine.get_instance("i-1").unwrap().state, "paid");
    }

    fn flow_definition() -> Value {
        json!({
            "states": ["a", "b", "c"],
            "initial": "a",
            "transitions": [
                {"from": "a", "event": "NEXT", "to": "b"},
                {"from": "b", "event": "NEXT", "to": "c", "guard": "ctx.ready"},
                {"from": ["a", "b", "c"], "event": "TICK", "to": "a"}
            ]
        })
    }

    fn event_op(instance_id: &str, event: &str, payload: Value) -> BatchOp {
        BatchOp::ApplyEvent {
            instance_id: instance_id.to_string(),
            event: event.to_string(),
            payload,
            expected_state: None,
            expected_wal_offset: None,
            event_id: None,
            idempotency_key: None,
        }
    }

    fn create_op(instance_id: &str, machine: &str) -> BatchOp {
        BatchOp::CreateInstance {
            instance_id: instance_id.to_string(),
            machine: machine.to_string(),
            version: 1,
            initial_ctx: json!({}),
            idempotency_key: None,
        }
    }

    #[test]
    fn test_atomic_batch_second_of_three_fails_applies_nothing() {
        let (_dir, engine) = test_engine();
        engine.put_machine("flow", 1, &flow_definition()).unwrap();
        engine
            .create_instance("x-1", "flow", 1, json!({}), None)
            .unwrap();
        let before = engine.get_instance("x-1").unwrap();
        let seq_before = engine.wal().next_sequence();

        let err = engine
            .apply_batch_atomic(&[
                event_op("x-1", "NEXT", json!({"k": 1})),
                event_op("missing", "NEXT", json!({})),
                event_op("x-1", "TICK", json!({})),
            ])
            .unwrap_err();
        assert!(matches!(
            err,
            BatchError::Rejected {
                index: 1,
                error: CoreError::InstanceNotFound { .. }
            }
        ));
        assert_eq!(err.committed(), 0);

        let after = engine.get_instance("x-1").unwrap();
        assert_eq!(after.state, "a");
        assert_eq!(after.ctx, before.ctx);
        assert_eq!(after.last_wal_offset, before.last_wal_offset);
        assert_eq!(engine.wal().next_sequence(), seq_before);
    }

    #[test]
    fn test_atomic_batch_validates_against_effects_of_earlier_ops() {
        let (_dir, engine) = test_engine();
        engine.put_machine("flow", 1, &flow_definition()).unwrap();
        engine
            .create_instance("x-1", "flow", 1, json!({}), None)
            .unwrap();

        // The guard of the second NEXT reads the ctx the first NEXT merged.
        let results = engine
            .apply_batch_atomic(&[
                event_op("x-1", "NEXT", json!({"ready": true})),
                event_op("x-1", "NEXT", json!({})),
            ])
            .unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(engine.get_instance("x-1").unwrap().state, "c");

        // Without the flag the second op's guard fails, so the first is not applied.
        engine
            .create_instance("x-2", "flow", 1, json!({}), None)
            .unwrap();
        let err = engine
            .apply_batch_atomic(&[
                event_op("x-2", "NEXT", json!({})),
                event_op("x-2", "NEXT", json!({})),
            ])
            .unwrap_err();
        assert!(matches!(
            err,
            BatchError::Rejected {
                index: 1,
                error: CoreError::GuardFailed { .. }
            }
        ));
        assert_eq!(engine.get_instance("x-2").unwrap().state, "a");

        // A machine registered and an instance created earlier in the batch are usable.
        engine
            .apply_batch_atomic(&[
                BatchOp::PutMachine {
                    machine: "fresh".to_string(),
                    version: 1,
                    definition: flow_definition(),
                },
                create_op("f-1", "fresh"),
                event_op("f-1", "NEXT", json!({})),
            ])
            .unwrap();
        assert_eq!(engine.get_instance("f-1").unwrap().state, "b");
    }

    #[test]
    fn test_atomic_batch_matches_sequential_application() {
        // Every op kind and the idempotent / recreate edges: validation must
        // accept exactly what sequential application accepts, and the result
        // must be the same state and the same number of WAL entries.
        let ops = vec![
            BatchOp::PutMachine {
                machine: "flow".to_string(),
                version: 1,
                definition: flow_definition(),
            },
            // Same definition again: idempotent.
            BatchOp::PutMachine {
                machine: "flow".to_string(),
                version: 1,
                definition: flow_definition(),
            },
            create_op("i-1", "flow"),
            create_op("i-2", "flow"),
            event_op("i-1", "NEXT", json!({"ready": true})),
            BatchOp::ApplyEvent {
                instance_id: "i-1".to_string(),
                event: "NEXT".to_string(),
                payload: json!({"n": 2}),
                expected_state: Some("b".to_string()),
                expected_wal_offset: None,
                event_id: Some("evt-2".to_string()),
                idempotency_key: Some("k-2".to_string()),
            },
            // Same idempotency key and identical request: a no-op replay.
            BatchOp::ApplyEvent {
                instance_id: "i-1".to_string(),
                event: "NEXT".to_string(),
                payload: json!({"n": 2}),
                expected_state: None,
                expected_wal_offset: None,
                event_id: Some("evt-2".to_string()),
                idempotency_key: Some("k-2".to_string()),
            },
            BatchOp::DeleteInstance {
                instance_id: "i-2".to_string(),
                idempotency_key: None,
            },
            // Deleting again: idempotent.
            BatchOp::DeleteInstance {
                instance_id: "i-2".to_string(),
                idempotency_key: None,
            },
            // Re-create the deleted id.
            create_op("i-2", "flow"),
            event_op("i-2", "TICK", json!({"t": true})),
        ];

        let (dir_batch, batch_engine) = test_engine();
        let results = batch_engine.apply_batch_atomic(&ops).unwrap();
        assert_eq!(results.len(), ops.len());

        let (_dir_seq, seq_engine) = test_engine();
        for op in &ops {
            match op {
                BatchOp::PutMachine {
                    machine,
                    version,
                    definition,
                } => {
                    seq_engine
                        .put_machine(machine, *version, definition)
                        .unwrap();
                }
                BatchOp::CreateInstance {
                    instance_id,
                    machine,
                    version,
                    initial_ctx,
                    idempotency_key,
                } => {
                    seq_engine
                        .create_instance(
                            instance_id,
                            machine,
                            *version,
                            initial_ctx.clone(),
                            idempotency_key.as_deref(),
                        )
                        .unwrap();
                }
                BatchOp::ApplyEvent {
                    instance_id,
                    event,
                    payload,
                    expected_state,
                    expected_wal_offset,
                    event_id,
                    idempotency_key,
                } => {
                    seq_engine
                        .apply_event(
                            instance_id,
                            event,
                            payload.clone(),
                            expected_state.as_deref(),
                            *expected_wal_offset,
                            event_id.as_deref(),
                            idempotency_key.as_deref(),
                        )
                        .unwrap();
                }
                BatchOp::DeleteInstance {
                    instance_id,
                    idempotency_key,
                } => {
                    seq_engine
                        .delete_instance(instance_id, idempotency_key.as_deref())
                        .unwrap();
                }
            }
        }

        let summary = |engine: &StateMachineEngine| {
            let mut v: Vec<_> = engine
                .get_all_instances()
                .into_iter()
                .map(|i| (i.id, i.state, i.ctx))
                .collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };
        assert_eq!(summary(&batch_engine), summary(&seq_engine));
        assert_eq!(
            batch_engine.wal().next_sequence(),
            seq_engine.wal().next_sequence()
        );
        assert_eq!(batch_engine.get_instance("i-1").unwrap().state, "c");
        assert_eq!(batch_engine.get_instance("i-2").unwrap().state, "a");

        // The committed batch is recovered by WAL replay.
        let expected = summary(&batch_engine);
        drop(batch_engine);
        let config = WalConfig::new(dir_batch.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let reopened = StateMachineEngine::new(config).unwrap();
        assert_eq!(summary(&reopened), expected);
    }

    #[test]
    fn test_atomic_batch_idempotency_key_conflict_rejects_whole_batch() {
        let (_dir, engine) = test_engine();
        engine.put_machine("flow", 1, &flow_definition()).unwrap();
        engine
            .create_instance("x-1", "flow", 1, json!({}), None)
            .unwrap();
        let before = engine.get_instance("x-1").unwrap();
        let seq_before = engine.wal().next_sequence();

        // Reuse within the same batch with a changed payload rejects before writing anything.
        let err = engine
            .apply_batch_atomic(&[
                BatchOp::ApplyEvent {
                    instance_id: "x-1".to_string(),
                    event: "NEXT".to_string(),
                    payload: json!({"n": 1}),
                    expected_state: None,
                    expected_wal_offset: None,
                    event_id: None,
                    idempotency_key: Some("k-1".to_string()),
                },
                BatchOp::ApplyEvent {
                    instance_id: "x-1".to_string(),
                    event: "NEXT".to_string(),
                    payload: json!({"n": 2}),
                    expected_state: None,
                    expected_wal_offset: None,
                    event_id: None,
                    idempotency_key: Some("k-1".to_string()),
                },
            ])
            .unwrap_err();
        assert!(matches!(
            err,
            BatchError::Rejected {
                index: 1,
                error: CoreError::IdempotencyConflict { .. }
            }
        ));
        assert_eq!(engine.get_instance("x-1").unwrap().state, before.state);
        assert_eq!(engine.wal().next_sequence(), seq_before);

        // Reuse against a previously committed key also rejects the entire batch.
        engine
            .apply_event(
                "x-1",
                "NEXT",
                json!({"n": 1}),
                None,
                None,
                None,
                Some("k-prev"),
            )
            .unwrap();
        let committed_seq = engine.wal().next_sequence();
        let err = engine
            .apply_batch_atomic(&[
                create_op("x-2", "flow"),
                BatchOp::ApplyEvent {
                    instance_id: "x-1".to_string(),
                    event: "NEXT".to_string(),
                    payload: json!({"n": 2}),
                    expected_state: None,
                    expected_wal_offset: None,
                    event_id: None,
                    idempotency_key: Some("k-prev".to_string()),
                },
            ])
            .unwrap_err();
        assert!(matches!(
            err,
            BatchError::Rejected {
                index: 1,
                error: CoreError::IdempotencyConflict { .. }
            }
        ));
        assert!(engine.get_instance("x-2").is_err());
        assert_eq!(engine.wal().next_sequence(), committed_seq);
    }

    #[test]
    fn test_atomic_batch_offset_expectation_after_change_conflicts() {
        let (_dir, engine) = test_engine();
        engine.put_machine("flow", 1, &flow_definition()).unwrap();
        engine
            .create_instance("x-1", "flow", 1, json!({}), None)
            .unwrap();
        let offset = engine.get_instance("x-1").unwrap().last_wal_offset;

        // A correct expectation on an unchanged instance passes.
        engine
            .apply_batch_atomic(&[BatchOp::ApplyEvent {
                instance_id: "x-1".to_string(),
                event: "TICK".to_string(),
                payload: json!({}),
                expected_state: None,
                expected_wal_offset: Some(offset),
                event_id: None,
                idempotency_key: None,
            }])
            .unwrap();
        let offset = engine.get_instance("x-1").unwrap().last_wal_offset;

        // Once an earlier op changed the instance, no expectation can match.
        let err = engine
            .apply_batch_atomic(&[
                event_op("x-1", "TICK", json!({})),
                BatchOp::ApplyEvent {
                    instance_id: "x-1".to_string(),
                    event: "TICK".to_string(),
                    payload: json!({}),
                    expected_state: None,
                    expected_wal_offset: Some(offset),
                    event_id: None,
                    idempotency_key: None,
                },
            ])
            .unwrap_err();
        assert!(matches!(
            err,
            BatchError::Rejected {
                index: 1,
                error: CoreError::WalOffsetConflict { .. }
            }
        ));
        assert_eq!(engine.get_instance("x-1").unwrap().last_wal_offset, offset);
    }

    #[test]
    fn test_atomic_batch_commit_failure_reports_committed_count() {
        let (_dir, engine) = test_engine();
        engine.put_machine("flow", 1, &flow_definition()).unwrap();
        engine
            .create_instance("x-1", "flow", 1, json!({}), None)
            .unwrap();
        // Validation passes, but the first WAL write fails.
        engine.wal().close().unwrap();

        let err = engine
            .apply_batch_atomic(&[
                event_op("x-1", "NEXT", json!({})),
                event_op("x-1", "TICK", json!({})),
            ])
            .unwrap_err();
        assert!(matches!(
            err,
            BatchError::CommitFailed {
                index: 0,
                error: CoreError::Wal(_)
            }
        ));
        assert_eq!(err.committed(), 0);
        assert_eq!(engine.get_instance("x-1").unwrap().state, "a");
    }

    #[test]
    fn test_atomic_batch_is_not_interleaved_with_concurrent_writes() {
        use rstmdb_wal::WalOffset;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::Never);
        let engine = Arc::new(StateMachineEngine::new(config).unwrap());
        engine.put_machine("flow", 1, &flow_definition()).unwrap();
        engine
            .create_instance("batch", "flow", 1, json!({}), None)
            .unwrap();
        engine
            .create_instance("single", "flow", 1, json!({}), None)
            .unwrap();

        let done = Arc::new(AtomicBool::new(false));
        let writer = {
            let engine = Arc::clone(&engine);
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    engine
                        .apply_event("single", "TICK", json!({}), None, None, None, None)
                        .unwrap();
                }
            })
        };

        const BATCH_LEN: usize = 3;
        for _ in 0..50 {
            let ops: Vec<_> = (0..BATCH_LEN)
                .map(|_| event_op("batch", "TICK", json!({})))
                .collect();
            engine.apply_batch_atomic(&ops).unwrap();
        }
        done.store(true, Ordering::Relaxed);
        writer.join().unwrap();

        // In WAL sequence order, every run of batch entries is whole batches.
        let mut entries = engine
            .wal()
            .read_from(WalOffset::from_u64(0), None)
            .unwrap();
        entries.sort_by_key(|(seq, _, _)| *seq);
        let mut run = 0;
        let mut total = 0;
        for (_, _, entry) in entries {
            let is_batch = matches!(
                &entry,
                WalEntry::ApplyEvent { instance_id, .. } if instance_id == "batch"
            );
            if is_batch {
                run += 1;
                total += 1;
            } else {
                assert_eq!(
                    run % BATCH_LEN,
                    0,
                    "a single write interleaved with a batch"
                );
                run = 0;
            }
        }
        assert_eq!(run % BATCH_LEN, 0);
        assert_eq!(total, 50 * BATCH_LEN);
    }

    fn key_event_op(instance_id: &str, event: &str, payload: Value, key: &str) -> BatchOp {
        BatchOp::ApplyEvent {
            instance_id: instance_id.to_string(),
            event: event.to_string(),
            payload,
            expected_state: None,
            expected_wal_offset: None,
            event_id: None,
            idempotency_key: Some(key.to_string()),
        }
    }

    #[test]
    fn test_atomic_batch_prebatch_idempotency_replay_survives_eviction() {
        let (_dir, engine) = test_engine();
        let engine = engine.with_max_idempotency_keys(1);
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("o-1", "order", 1, json!({}), None)
            .unwrap();
        engine
            .apply_event(
                "o-1",
                "PAY",
                json!({"items_ready": true}),
                None,
                None,
                None,
                Some("k1"),
            )
            .unwrap();

        // Op 0 caches `k2` and evicts `k1` from the LRU during commit; op 1 was
        // planned as a replay of `k1` and must return its cached result rather
        // than re-executing `PAY` against `shipped` and failing with InvalidTransition.
        let results = engine
            .apply_batch_atomic(&[
                key_event_op("o-1", "SHIP", json!({}), "k2"),
                key_event_op("o-1", "PAY", json!({"items_ready": true}), "k1"),
            ])
            .expect("planned replay of k1 must survive eviction by k2");
        assert!(matches!(
            &results[0],
            BatchOpResult::ApplyEvent { result, .. }
                if result.applied && result.to_state == "shipped"
        ));
        assert!(matches!(
            &results[1],
            BatchOpResult::ApplyEvent { result, .. }
                if !result.applied && result.from_state == "created" && result.to_state == "paid"
        ));
        assert_eq!(engine.get_instance("o-1").unwrap().state, "shipped");
    }

    #[test]
    fn test_atomic_batch_self_loop_idempotency_replay_survives_eviction() {
        use rstmdb_wal::WalOffset;

        let (_dir, engine) = test_engine();
        let engine = engine.with_max_idempotency_keys(1);
        let def = json!({
            "states": ["ready"],
            "initial": "ready",
            "transitions": [
                {"from": "ready", "event": "INC", "to": "ready"},
                {"from": "ready", "event": "OTHER", "to": "ready"}
            ]
        });
        engine.put_machine("loop", 1, &def).unwrap();
        engine
            .create_instance("c-1", "loop", 1, json!({}), None)
            .unwrap();
        engine
            .apply_event("c-1", "INC", json!({"n": 1}), None, None, None, Some("k1"))
            .unwrap();

        let results = engine
            .apply_batch_atomic(&[
                key_event_op("c-1", "OTHER", json!({"m": 2}), "k2"),
                key_event_op("c-1", "INC", json!({"n": 1}), "k1"),
            ])
            .expect("planned self-loop replay of k1 must survive eviction");
        assert!(matches!(
            &results[1],
            BatchOpResult::ApplyEvent { result, .. } if !result.applied
        ));

        let inc_wal_count = engine
            .wal()
            .read_from(WalOffset::from_u64(0), None)
            .unwrap()
            .into_iter()
            .filter(|(_, _, entry)| {
                matches!(entry, WalEntry::ApplyEvent { event, .. } if event == "INC")
            })
            .count();
        assert_eq!(inc_wal_count, 1, "replayed self-loop must not apply twice");
    }

    #[test]
    fn test_atomic_batch_intrabatch_idempotency_replay_survives_eviction() {
        let (_dir, engine) = test_engine();
        let engine = engine.with_max_idempotency_keys(1);
        engine.put_machine("flow", 1, &flow_definition()).unwrap();
        engine
            .create_instance("x-1", "flow", 1, json!({}), None)
            .unwrap();

        let results = engine
            .apply_batch_atomic(&[
                key_event_op("x-1", "NEXT", json!({"ready": true}), "k1"),
                key_event_op("x-1", "NEXT", json!({}), "k2"),
                key_event_op("x-1", "NEXT", json!({"ready": true}), "k1"),
            ])
            .expect("intra-batch replay of k1 must survive eviction by k2");
        assert!(matches!(
            &results[0],
            BatchOpResult::ApplyEvent { result, .. }
                if result.applied && result.from_state == "a" && result.to_state == "b"
        ));
        assert!(matches!(
            &results[1],
            BatchOpResult::ApplyEvent { result, .. }
                if result.applied && result.from_state == "b" && result.to_state == "c"
        ));
        assert!(matches!(
            &results[2],
            BatchOpResult::ApplyEvent { result, .. }
                if !result.applied && result.from_state == "a" && result.to_state == "b"
        ));
        assert_eq!(engine.get_instance("x-1").unwrap().state, "c");
    }

    #[test]
    fn test_apply_event_deleted_instance_with_cached_key_returns_not_found() {
        let (_dir, engine) = test_engine();
        engine.put_machine("flow", 1, &flow_definition()).unwrap();
        engine
            .create_instance("x-1", "flow", 1, json!({}), None)
            .unwrap();
        engine
            .apply_event("x-1", "NEXT", json!({}), None, None, None, Some("k1"))
            .unwrap();
        engine.delete_instance("x-1", None).unwrap();

        let single_err = engine
            .apply_event("x-1", "NEXT", json!({}), None, None, None, Some("k1"))
            .unwrap_err();
        assert!(matches!(single_err, CoreError::InstanceNotFound { .. }));

        let batch_err = engine
            .apply_batch_atomic(&[key_event_op("x-1", "NEXT", json!({}), "k1")])
            .unwrap_err();
        assert!(matches!(
            batch_err,
            BatchError::Rejected {
                index: 0,
                error: CoreError::InstanceNotFound { .. }
            }
        ));

        // Deleting earlier in the same batch must also reject a cached key replay.
        engine
            .create_instance("x-2", "flow", 1, json!({}), None)
            .unwrap();
        engine
            .apply_event("x-2", "NEXT", json!({}), None, None, None, Some("k1"))
            .unwrap();
        let in_batch_err = engine
            .apply_batch_atomic(&[
                BatchOp::DeleteInstance {
                    instance_id: "x-2".to_string(),
                    idempotency_key: None,
                },
                key_event_op("x-2", "NEXT", json!({}), "k1"),
            ])
            .unwrap_err();
        assert!(matches!(
            in_batch_err,
            BatchError::Rejected {
                index: 1,
                error: CoreError::InstanceNotFound { .. }
            }
        ));
        assert_eq!(engine.get_instance("x-2").unwrap().state, "b");
    }

    #[test]
    fn test_atomic_batch_wal_recovery_replay() {
        let (dir, engine) = test_engine();
        engine
            .apply_batch_atomic(&[
                BatchOp::PutMachine {
                    machine: "flow".to_string(),
                    version: 1,
                    definition: flow_definition(),
                },
                BatchOp::CreateInstance {
                    instance_id: "x-1".to_string(),
                    machine: "flow".to_string(),
                    version: 1,
                    initial_ctx: json!({"a": 1}),
                    idempotency_key: Some("c1".to_string()),
                },
                BatchOp::ApplyEvent {
                    instance_id: "x-1".to_string(),
                    event: "NEXT".to_string(),
                    payload: json!({"step": 1}),
                    expected_state: None,
                    expected_wal_offset: None,
                    event_id: Some("e-1".to_string()),
                    idempotency_key: Some("k1".to_string()),
                },
                BatchOp::CreateInstance {
                    instance_id: "x-2".to_string(),
                    machine: "flow".to_string(),
                    version: 1,
                    initial_ctx: json!({}),
                    idempotency_key: None,
                },
                BatchOp::DeleteInstance {
                    instance_id: "x-2".to_string(),
                    idempotency_key: None,
                },
            ])
            .unwrap();
        drop(engine);

        let recovered = reopen_with(&dir, RecoveryState::default());
        assert!(recovered.get_machine("flow", 1).is_ok());
        let inst = recovered.get_instance("x-1").unwrap();
        assert_eq!(inst.state, "b");
        assert_eq!(inst.last_event_id.as_deref(), Some("e-1"));
        assert!(matches!(
            recovered.get_instance("x-2"),
            Err(CoreError::InstanceNotFound { .. })
        ));

        let (replayed_inst, replayed_offset) = recovered
            .create_instance("x-1", "flow", 1, json!({"a": 1}), Some("c1"))
            .unwrap();
        assert_eq!(
            replayed_inst.state, "b",
            "recovered CreateInstance key c1 must replay"
        );
        assert_eq!(replayed_offset, inst.last_wal_offset);
        let replayed = recovered
            .apply_event(
                "x-1",
                "NEXT",
                json!({"step": 1}),
                None,
                None,
                Some("e-1"),
                Some("k1"),
            )
            .unwrap();
        assert!(!replayed.applied, "recovered ApplyEvent key k1 must replay");
    }

    #[test]
    fn test_atomic_batch_delete_then_recreate() {
        let (_dir, engine) = test_engine();
        engine.put_machine("flow", 1, &flow_definition()).unwrap();
        engine
            .create_instance("x-1", "flow", 1, json!({"round": 1}), None)
            .unwrap();
        engine
            .apply_event("x-1", "NEXT", json!({}), None, None, None, Some("k1"))
            .unwrap();

        let results = engine
            .apply_batch_atomic(&[
                BatchOp::DeleteInstance {
                    instance_id: "x-1".to_string(),
                    idempotency_key: None,
                },
                BatchOp::CreateInstance {
                    instance_id: "x-1".to_string(),
                    machine: "flow".to_string(),
                    version: 1,
                    initial_ctx: json!({"round": 2, "ready": true}),
                    idempotency_key: None,
                },
                BatchOp::ApplyEvent {
                    instance_id: "x-1".to_string(),
                    event: "NEXT".to_string(),
                    payload: json!({}),
                    expected_state: Some("a".to_string()),
                    expected_wal_offset: None,
                    event_id: None,
                    idempotency_key: Some("k2".to_string()),
                },
            ])
            .expect("delete + recreate + apply must succeed when allow_instance_recreate=true");
        assert!(matches!(&results[0], BatchOpResult::DeleteInstance { .. }));
        assert!(matches!(
            &results[1],
            BatchOpResult::CreateInstance { instance, .. } if instance.state == "a"
        ));
        assert!(matches!(
            &results[2],
            BatchOpResult::ApplyEvent { result, .. }
                if result.applied && result.from_state == "a" && result.to_state == "b"
        ));
        let inst = engine.get_instance("x-1").unwrap();
        assert_eq!(inst.state, "b");
        assert_eq!(inst.ctx, json!({"round": 2, "ready": true}));
        let after_recreate = engine
            .apply_event("x-1", "NEXT", json!({}), None, None, None, Some("k1"))
            .unwrap();
        assert!(
            after_recreate.applied,
            "pre-delete key k1 must be cleared on recreate"
        );
        assert_eq!(after_recreate.to_state, "c");

        // Disallowing instance recreate must reject before deleting.
        let (_dir2, blocked) = test_engine();
        let blocked = blocked.with_allow_instance_recreate(false);
        blocked.put_machine("flow", 1, &flow_definition()).unwrap();
        blocked
            .create_instance("x-1", "flow", 1, json!({}), None)
            .unwrap();
        let err = blocked
            .apply_batch_atomic(&[
                BatchOp::DeleteInstance {
                    instance_id: "x-1".to_string(),
                    idempotency_key: None,
                },
                BatchOp::CreateInstance {
                    instance_id: "x-1".to_string(),
                    machine: "flow".to_string(),
                    version: 1,
                    initial_ctx: json!({}),
                    idempotency_key: None,
                },
            ])
            .unwrap_err();
        assert!(matches!(
            err,
            BatchError::Rejected {
                index: 1,
                error: CoreError::InstanceExists { .. }
            }
        ));
        assert_eq!(blocked.get_instance("x-1").unwrap().state, "a");
    }

    #[test]
    fn test_atomic_batch_create_apply_delete_in_one_batch() {
        let (_dir, engine) = test_engine();
        engine.put_machine("flow", 1, &flow_definition()).unwrap();

        let results = engine
            .apply_batch_atomic(&[
                BatchOp::CreateInstance {
                    instance_id: "x-1".to_string(),
                    machine: "flow".to_string(),
                    version: 1,
                    initial_ctx: json!({}),
                    idempotency_key: None,
                },
                BatchOp::ApplyEvent {
                    instance_id: "x-1".to_string(),
                    event: "NEXT".to_string(),
                    payload: json!({}),
                    expected_state: Some("a".to_string()),
                    expected_wal_offset: None,
                    event_id: None,
                    idempotency_key: Some("k1".to_string()),
                },
                BatchOp::DeleteInstance {
                    instance_id: "x-1".to_string(),
                    idempotency_key: None,
                },
            ])
            .expect("create -> apply -> delete in one batch must succeed");
        assert!(matches!(
            &results[0],
            BatchOpResult::CreateInstance { instance, .. } if instance.state == "a"
        ));
        assert!(matches!(
            &results[1],
            BatchOpResult::ApplyEvent { result, .. }
                if result.applied && result.from_state == "a" && result.to_state == "b"
        ));
        assert!(matches!(&results[2], BatchOpResult::DeleteInstance { .. }));
        assert!(matches!(
            engine.get_instance("x-1"),
            Err(CoreError::InstanceNotFound { .. })
        ));
        assert!(matches!(
            engine.apply_event("x-1", "NEXT", json!({}), None, None, None, Some("k1")),
            Err(CoreError::InstanceNotFound { .. })
        ));
    }

    #[test]
    fn test_atomic_batch_strict_guard_unknown_commits_nothing() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("gate", 1, &gate_definition(true))
            .unwrap();
        engine
            .create_instance("g-ok", "gate", 1, json!({"blocked": false}), None)
            .unwrap();
        let wal_seq_before = engine.wal().next_sequence();

        let err = engine
            .apply_batch_atomic(&[
                BatchOp::ApplyEvent {
                    instance_id: "g-ok".to_string(),
                    event: "CLOSE".to_string(),
                    payload: json!({}),
                    expected_state: None,
                    expected_wal_offset: None,
                    event_id: None,
                    idempotency_key: None,
                },
                BatchOp::CreateInstance {
                    instance_id: "g-missing".to_string(),
                    machine: "gate".to_string(),
                    version: 1,
                    initial_ctx: json!({}),
                    idempotency_key: None,
                },
                BatchOp::ApplyEvent {
                    instance_id: "g-missing".to_string(),
                    event: "CLOSE".to_string(),
                    payload: json!({}),
                    expected_state: None,
                    expected_wal_offset: None,
                    event_id: None,
                    idempotency_key: None,
                },
            ])
            .unwrap_err();
        match &err {
            BatchError::Rejected {
                index: 2,
                error: CoreError::GuardUnknown { path, .. },
            } => assert_eq!(path, "ctx.blocked"),
            other => panic!(
                "expected BatchError::Rejected(GuardUnknown) at index 2, got {:?}",
                other
            ),
        }

        // Earlier operations in the batch must not commit when strict guard validation fails.
        assert_eq!(engine.get_instance("g-ok").unwrap().state, "open");
        assert!(matches!(
            engine.get_instance("g-missing"),
            Err(CoreError::InstanceNotFound { .. })
        ));
        assert_eq!(engine.wal().next_sequence(), wal_seq_before);
    }

    #[test]
    fn test_recovery_from_snapshots_skips_covered_entries() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();
        engine
            .apply_event(
                "i-1",
                "PAY",
                json!({"items_ready": true}),
                None,
                None,
                Some("e-1"),
                Some("pay"),
            )
            .unwrap();

        // Snapshot at the current state, then advance past it.
        let (instance, records) = engine
            .instances_for_snapshot()
            .into_iter()
            .find(|(i, _)| i.id == "i-1")
            .unwrap();
        let snapshot = InstanceSnapshot::from_instance(&instance, "s").with_idempotency(records);
        let machines = engine.machine_records().unwrap();
        engine
            .apply_event("i-1", "SHIP", json!({}), None, None, None, Some("ship"))
            .unwrap();
        drop(engine);

        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let engine = StateMachineEngine::new_with_recovery(
            config,
            RecoveryState {
                machines,
                snapshots: vec![snapshot],
                machines_wal_offset: 0,
            },
        )
        .unwrap();

        let i = engine.get_instance("i-1").unwrap();
        assert_eq!(i.state, "shipped");
        // SHIP carried no event_id, so (as in live apply) it cleared e-1.
        assert_eq!(i.last_event_id, None);
        for (key, event, payload, evt_id) in [
            ("pay", "PAY", json!({"items_ready": true}), None),
            ("ship", "SHIP", json!({}), None),
        ] {
            let r = engine
                .apply_event("i-1", event, payload, None, None, evt_id, Some(key))
                .unwrap();
            assert!(!r.applied, "{key} must be remembered");
        }
    }

    // =========================================================================
    // Delete + Recreate Tests
    // =========================================================================

    #[test]
    fn test_delete_instance() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-del", "order", 1, json!({}), None)
            .unwrap();

        let offset = engine.delete_instance("i-del", None).unwrap();
        assert!(offset > 0);

        // Should not be retrievable after delete
        let err = engine.get_instance("i-del").unwrap_err();
        assert!(matches!(err, CoreError::InstanceNotFound { .. }));
    }

    #[test]
    fn test_delete_instance_idempotent() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-del2", "order", 1, json!({}), None)
            .unwrap();

        // First delete succeeds
        engine.delete_instance("i-del2", None).unwrap();
        // Second delete is idempotent (returns existing offset)
        engine.delete_instance("i-del2", None).unwrap();
    }

    #[test]
    fn test_apply_event_on_deleted_instance_fails() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-del3", "order", 1, json!({}), None)
            .unwrap();

        engine.delete_instance("i-del3", None).unwrap();

        let err = engine
            .apply_event("i-del3", "PAY", json!({}), None, None, None, None)
            .unwrap_err();
        assert!(matches!(err, CoreError::InstanceNotFound { .. }));
    }

    #[test]
    fn test_deleted_instance_excluded_from_list() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-list1", "order", 1, json!({}), None)
            .unwrap();
        engine
            .create_instance("i-list2", "order", 1, json!({}), None)
            .unwrap();

        assert_eq!(engine.get_all_instances().len(), 2);

        engine.delete_instance("i-list1", None).unwrap();

        let instances = engine.get_all_instances();
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].id, "i-list2");
    }

    #[test]
    fn test_recreate_deleted_instance_allowed() {
        let (_dir, engine) = test_engine();
        // allow_instance_recreate is true by default
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();

        // Create, use, and delete
        engine
            .create_instance("i-reuse", "order", 1, json!({"round": 1}), None)
            .unwrap();
        engine
            .apply_event("i-reuse", "PAY", json!({}), None, None, None, None)
            .unwrap();
        engine.delete_instance("i-reuse", None).unwrap();

        // Re-create with same ID — should succeed
        let (instance, _) = engine
            .create_instance("i-reuse", "order", 1, json!({"round": 2}), None)
            .unwrap();
        assert_eq!(instance.state, "created"); // Fresh instance, back to initial state
        assert_eq!(instance.ctx, json!({"round": 2}));

        // Should be fully functional
        let result = engine
            .apply_event("i-reuse", "PAY", json!({}), None, None, None, None)
            .unwrap();
        assert_eq!(result.to_state, "paid");
    }

    /// Compaction scans `instances` concurrently with writers; a recreate
    /// must replace the tombstone in place, never leave the id absent (the
    /// scan would miss it and compact past its tombstone's history).
    #[test]
    fn test_recreate_never_leaves_id_absent() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("x", "order", 1, json!({}), None)
            .unwrap();
        let done = AtomicBool::new(false);
        let missing = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    if !engine.instances.contains_key("x") {
                        missing.store(true, Ordering::SeqCst);
                    }
                }
            });
            for i in 0..200 {
                engine.delete_instance("x", None).unwrap();
                engine
                    .create_instance("x", "order", 1, json!({"i": i}), None)
                    .unwrap();
            }
            done.store(true, Ordering::SeqCst);
        });
        assert!(
            !missing.load(Ordering::SeqCst),
            "recreate left the id absent from the instance map"
        );
        assert_eq!(engine.get_instance("x").unwrap().ctx, json!({"i": 199}));
    }

    #[test]
    fn test_recreate_deleted_instance_disallowed() {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let engine = StateMachineEngine::new(config)
            .unwrap()
            .with_allow_instance_recreate(false);

        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-noreuse", "order", 1, json!({}), None)
            .unwrap();
        engine.delete_instance("i-noreuse", None).unwrap();

        // Re-create should fail when allow_instance_recreate is false
        let err = engine
            .create_instance("i-noreuse", "order", 1, json!({}), None)
            .unwrap_err();
        assert!(matches!(err, CoreError::InstanceExists { .. }));
    }

    #[test]
    fn test_recreate_active_instance_always_fails() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-active", "order", 1, json!({}), None)
            .unwrap();

        // Creating again without deleting should always fail
        let err = engine
            .create_instance("i-active", "order", 1, json!({}), None)
            .unwrap_err();
        assert!(matches!(err, CoreError::InstanceExists { .. }));
    }

    // =========================================================================
    // Flush All Tests
    // =========================================================================

    #[test]
    fn test_flush_all() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .put_machine(
                "user",
                1,
                &json!({
                    "states": ["active"],
                    "initial": "active",
                    "transitions": []
                }),
            )
            .unwrap();
        engine
            .create_instance("i1", "order", 1, json!({}), None)
            .unwrap();
        engine
            .create_instance("i2", "order", 1, json!({}), None)
            .unwrap();

        let flushed = engine.flush_all().unwrap();
        assert_eq!(flushed.instances_removed, 2);
        assert_eq!(flushed.machines_removed, 2);

        // Everything should be gone
        assert!(engine.get_instance("i1").is_err());
        assert!(engine.get_instance("i2").is_err());
        assert!(engine.get_machine("order", 1).is_err());
        assert_eq!(engine.get_all_instances().len(), 0);
    }

    #[test]
    fn test_flush_all_then_recreate() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i1", "order", 1, json!({}), None)
            .unwrap();

        engine.flush_all().unwrap();

        // Can re-register machine and create instances after flush
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        let (instance, _) = engine
            .create_instance("i1", "order", 1, json!({"fresh": true}), None)
            .unwrap();
        assert_eq!(instance.state, "created");
        assert_eq!(instance.ctx, json!({"fresh": true}));
    }

    #[test]
    fn test_flush_all_empty_database() {
        let (_dir, engine) = test_engine();
        let flushed = engine.flush_all().unwrap();
        assert_eq!(flushed.instances_removed, 0);
        assert_eq!(flushed.machines_removed, 0);
    }

    #[test]
    fn test_flush_all_survives_restart() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();

        let flushed = engine.flush_all().unwrap();
        assert_eq!(flushed.instances_removed, 1);
        assert_eq!(flushed.machines_removed, 1);
        drop(engine);

        let engine = reopen_with(&dir, RecoveryState::default());
        assert_eq!(engine.instance_count(), 0);
        assert!(engine.get_machine("order", 1).is_err());
    }

    #[test]
    fn test_flush_all_empty_database_writes_marker() {
        let (dir, engine) = test_engine();
        let flushed = engine.flush_all().unwrap();
        assert_eq!(flushed.instances_removed, 0);
        assert_eq!(flushed.machines_removed, 0);
        let entries = engine
            .wal()
            .read_from(rstmdb_wal::WalOffset::from_u64(0), None)
            .unwrap();
        assert!(matches!(
            entries.last(),
            Some((_, _, WalEntry::FlushAll { .. }))
        ));
        drop(engine);
        assert_eq!(
            reopen_with(&dir, RecoveryState::default()).instance_count(),
            0
        );
    }

    /// Writers racing FLUSH_ALL must never leave memory disagreeing with what
    /// the WAL replays to.
    #[test]
    fn test_flush_all_concurrent_writes_match_wal() {
        for round in 0..20 {
            let (dir, engine) = test_engine();
            let engine = Arc::new(engine);
            engine
                .put_machine("order", 1, &sample_definition())
                .unwrap();

            let writers: Vec<_> = (0..4)
                .map(|t| {
                    let engine = engine.clone();
                    std::thread::spawn(move || {
                        for n in 0..25 {
                            // Fails with MachineNotFound after the flush; fine.
                            let _ = engine.create_instance(
                                &format!("r{round}-t{t}-n{n}"),
                                "order",
                                1,
                                json!({}),
                                None,
                            );
                        }
                    })
                })
                .collect();
            engine.flush_all().unwrap();
            for w in writers {
                w.join().unwrap();
            }

            let mut live = engine.list_instance_ids();
            live.sort();
            drop(engine);
            let mut replayed = reopen_with(&dir, RecoveryState::default()).list_instance_ids();
            replayed.sort();
            assert_eq!(live, replayed, "round {round}");
        }
    }

    fn snapshot_of(engine: &StateMachineEngine, id: &str) -> InstanceSnapshot {
        let (instance, records) = engine
            .instances_for_snapshot()
            .into_iter()
            .find(|(i, _)| i.id == id)
            .unwrap();
        InstanceSnapshot::from_instance(&instance, format!("s-{id}")).with_idempotency(records)
    }

    /// Regression: a snapshot taken after FLUSH_ALL must survive recovery
    /// while the marker is still in the WAL.
    #[test]
    fn test_recovery_keeps_snapshot_taken_after_flush() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine.flush_all().unwrap();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("x", "order", 1, json!({"v": 1}), None)
            .unwrap();
        let recovery = RecoveryState {
            machines: engine.machine_records().unwrap(),
            snapshots: vec![snapshot_of(&engine, "x")],
            machines_wal_offset: engine.wal().latest_offset().unwrap().as_u64(),
        };
        drop(engine);

        let engine = reopen_with(&dir, recovery);
        assert_eq!(engine.get_instance("x").unwrap().ctx, json!({"v": 1}));
        assert!(engine.get_machine("order", 1).is_ok());
    }

    /// Crash between the marker and clearing the store: the stale snapshot
    /// and machines.json must be ignored.
    #[test]
    fn test_recovery_ignores_state_older_than_flush() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("old", "order", 1, json!({}), None)
            .unwrap();
        let stale = RecoveryState {
            machines: engine.machine_records().unwrap(),
            snapshots: vec![snapshot_of(&engine, "old")],
            machines_wal_offset: engine.wal().latest_offset().unwrap().as_u64(),
        };
        let flushed = engine.flush_all().unwrap();
        drop(engine);

        let engine = reopen_with(&dir, stale);
        assert!(engine.get_instance("old").is_err());
        assert!(engine.get_machine("order", 1).is_err());
        assert_eq!(engine.last_flush_offset(), Some(flushed.wal_offset));
    }

    #[test]
    fn test_flush_all_updates_last_flush_offset_at_runtime() {
        let (_dir, engine) = test_engine();
        assert_eq!(engine.last_flush_offset(), None);
        let first = engine.flush_all().unwrap();
        assert_eq!(engine.last_flush_offset(), Some(first.wal_offset));
        let second = engine.flush_all().unwrap();
        assert!(second.wal_offset > first.wal_offset);
        assert_eq!(engine.last_flush_offset(), Some(second.wal_offset));
    }

    #[test]
    fn test_recovery_after_two_flushes_keeps_only_latest_data() {
        let (dir, engine) = test_engine();
        for round in 0..2 {
            engine
                .put_machine("order", 1, &sample_definition())
                .unwrap();
            engine
                .create_instance(&format!("r{round}"), "order", 1, json!({}), None)
                .unwrap();
            engine.flush_all().unwrap();
        }
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("final", "order", 1, json!({}), None)
            .unwrap();
        drop(engine);

        let engine = reopen_with(&dir, RecoveryState::default());
        assert_eq!(engine.list_instance_ids(), vec!["final".to_string()]);
    }

    #[test]
    fn test_recreated_ids_after_flush_restore_new_state() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({"gen": 1}), Some("c"))
            .unwrap();
        engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("pay"))
            .unwrap();
        engine.flush_all().unwrap();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({"gen": 2}), None)
            .unwrap();
        drop(engine);

        let engine = reopen_with(&dir, RecoveryState::default());
        let i = engine.get_instance("i-1").unwrap();
        assert_eq!(i.state, "created");
        assert_eq!(i.ctx, json!({"gen": 2}));
        // The pre-flush idempotency key is forgotten.
        let r = engine
            .apply_event("i-1", "PAY", json!({}), None, None, None, Some("pay"))
            .unwrap();
        assert!(r.applied);
    }

    #[test]
    fn test_recovery_without_flush_uses_legacy_machines() {
        let (dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        let machines = engine.machine_records().unwrap();
        drop(engine);

        let engine = reopen_with(
            &dir,
            RecoveryState {
                machines,
                snapshots: vec![],
                machines_wal_offset: 0,
            },
        );
        assert!(engine.get_machine("order", 1).is_ok());
        assert_eq!(engine.last_flush_offset(), None);
    }

    #[test]
    fn test_replayed_flush_all_clears_state() {
        let (_dir, engine) = test_engine();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();

        engine
            .apply_replicated_entry(0, WalEntry::FlushAll { timestamp: 0 })
            .unwrap();

        assert_eq!(engine.instance_count(), 0);
        assert!(engine.get_machine("order", 1).is_err());
    }

    #[test]
    fn test_apply_replicated_put_machine() {
        let (_dir, engine) = test_engine();

        let entry = WalEntry::PutMachine {
            machine: "order".to_string(),
            version: 1,
            definition_hash: "abc123".to_string(),
            definition: sample_definition(),
            guard_syntax: GUARD_SYNTAX_STRICT,
        };

        let (seq, offset) = engine.apply_replicated_entry(0, entry).unwrap();
        assert_eq!(seq, 1);
        assert!(offset > 0);

        // Machine should now be available
        let def = engine.get_machine("order", 1).unwrap();
        assert_eq!(def.name, "order");
        assert_eq!(def.version, 1);
    }

    #[test]
    fn test_apply_replicated_create_instance() {
        let (_dir, engine) = test_engine();

        // First replicate the machine definition
        engine
            .apply_replicated_entry(
                0,
                WalEntry::PutMachine {
                    machine: "order".to_string(),
                    version: 1,
                    definition_hash: "abc".to_string(),
                    definition: sample_definition(),
                    guard_syntax: GUARD_SYNTAX_STRICT,
                },
            )
            .unwrap();

        // Then replicate instance creation
        let (seq, offset) = engine
            .apply_replicated_entry(
                0,
                WalEntry::CreateInstance {
                    instance_id: "i-repl-1".to_string(),
                    machine: "order".to_string(),
                    version: 1,
                    initial_state: "created".to_string(),
                    initial_ctx: json!({"source": "primary"}),
                    idempotency_key: None,
                },
            )
            .unwrap();

        assert_eq!(seq, 2);
        assert!(offset > 0);

        let instance = engine.get_instance("i-repl-1").unwrap();
        assert_eq!(instance.state, "created");
        assert_eq!(instance.machine, "order");
        assert_eq!(instance.ctx, json!({"source": "primary"}));
    }

    #[test]
    fn test_apply_replicated_apply_event() {
        let (_dir, engine) = test_engine();

        // Set up machine + instance via replication
        engine
            .apply_replicated_entry(
                0,
                WalEntry::PutMachine {
                    machine: "order".to_string(),
                    version: 1,
                    definition_hash: "abc".to_string(),
                    definition: sample_definition(),
                    guard_syntax: GUARD_SYNTAX_STRICT,
                },
            )
            .unwrap();

        engine
            .apply_replicated_entry(
                0,
                WalEntry::CreateInstance {
                    instance_id: "i-repl-2".to_string(),
                    machine: "order".to_string(),
                    version: 1,
                    initial_state: "created".to_string(),
                    initial_ctx: json!({}),
                    idempotency_key: None,
                },
            )
            .unwrap();

        // Replicate an event application
        let (seq, _) = engine
            .apply_replicated_entry(
                0,
                WalEntry::ApplyEvent {
                    instance_id: "i-repl-2".to_string(),
                    event: "PAY".to_string(),
                    from_state: "created".to_string(),
                    to_state: "paid".to_string(),
                    payload: json!({"amount": 42}),
                    ctx: json!({"amount": 42}),
                    event_id: Some("evt-1".to_string()),
                    idempotency_key: None,
                },
            )
            .unwrap();

        assert_eq!(seq, 3);

        let instance = engine.get_instance("i-repl-2").unwrap();
        assert_eq!(instance.state, "paid");
        assert_eq!(instance.ctx["amount"], 42);
        assert_eq!(instance.last_event_id, Some("evt-1".to_string()));
    }

    #[test]
    fn test_apply_replicated_delete_instance() {
        let (_dir, engine) = test_engine();

        engine
            .apply_replicated_entry(
                0,
                WalEntry::PutMachine {
                    machine: "order".to_string(),
                    version: 1,
                    definition_hash: "abc".to_string(),
                    definition: sample_definition(),
                    guard_syntax: GUARD_SYNTAX_STRICT,
                },
            )
            .unwrap();

        engine
            .apply_replicated_entry(
                0,
                WalEntry::CreateInstance {
                    instance_id: "i-repl-del".to_string(),
                    machine: "order".to_string(),
                    version: 1,
                    initial_state: "created".to_string(),
                    initial_ctx: json!({}),
                    idempotency_key: None,
                },
            )
            .unwrap();

        // Instance exists
        assert!(engine.get_instance("i-repl-del").is_ok());

        // Replicate deletion
        let (seq, _) = engine
            .apply_replicated_entry(
                0,
                WalEntry::DeleteInstance {
                    instance_id: "i-repl-del".to_string(),
                    idempotency_key: None,
                    deleted_at: None,
                },
            )
            .unwrap();

        assert_eq!(seq, 3);

        // Instance should be gone
        assert!(engine.get_instance("i-repl-del").is_err());
    }

    #[test]
    fn test_apply_replicated_entries_persist_to_wal() {
        let dir = TempDir::new().unwrap();

        // Apply entries on first engine
        {
            let config = WalConfig::new(dir.path())
                .with_segment_size(4096)
                .with_fsync_policy(FsyncPolicy::EveryWrite);
            let engine = StateMachineEngine::new(config).unwrap();

            engine
                .apply_replicated_entry(
                    0,
                    WalEntry::PutMachine {
                        machine: "order".to_string(),
                        version: 1,
                        definition_hash: "abc".to_string(),
                        definition: sample_definition(),
                        guard_syntax: GUARD_SYNTAX_STRICT,
                    },
                )
                .unwrap();

            engine
                .apply_replicated_entry(
                    0,
                    WalEntry::CreateInstance {
                        instance_id: "i-persist".to_string(),
                        machine: "order".to_string(),
                        version: 1,
                        initial_state: "created".to_string(),
                        initial_ctx: json!({"replicated": true}),
                        idempotency_key: None,
                    },
                )
                .unwrap();

            engine
                .apply_replicated_entry(
                    0,
                    WalEntry::ApplyEvent {
                        instance_id: "i-persist".to_string(),
                        event: "PAY".to_string(),
                        from_state: "created".to_string(),
                        to_state: "paid".to_string(),
                        payload: json!({"amount": 100}),
                        ctx: json!({"replicated": true, "amount": 100}),
                        event_id: None,
                        idempotency_key: None,
                    },
                )
                .unwrap();
        }

        // Reopen engine — WAL replay should restore state
        {
            let config = WalConfig::new(dir.path())
                .with_segment_size(4096)
                .with_fsync_policy(FsyncPolicy::EveryWrite);
            let engine = StateMachineEngine::new(config).unwrap();

            let def = engine.get_machine("order", 1).unwrap();
            assert_eq!(def.name, "order");

            let instance = engine.get_instance("i-persist").unwrap();
            assert_eq!(instance.state, "paid");
            assert_eq!(instance.ctx["amount"], 100);
            assert_eq!(instance.ctx["replicated"], true);
        }
    }

    #[test]
    fn test_apply_replicated_full_sequence() {
        let (_dir, engine) = test_engine();

        // Replicate a full workflow: machine → instance → event → event → delete
        engine
            .apply_replicated_entry(
                0,
                WalEntry::PutMachine {
                    machine: "order".to_string(),
                    version: 1,
                    definition_hash: "abc".to_string(),
                    definition: sample_definition(),
                    guard_syntax: GUARD_SYNTAX_STRICT,
                },
            )
            .unwrap();

        engine
            .apply_replicated_entry(
                0,
                WalEntry::CreateInstance {
                    instance_id: "i-full".to_string(),
                    machine: "order".to_string(),
                    version: 1,
                    initial_state: "created".to_string(),
                    initial_ctx: json!({"items_ready": true}),
                    idempotency_key: None,
                },
            )
            .unwrap();

        engine
            .apply_replicated_entry(
                0,
                WalEntry::ApplyEvent {
                    instance_id: "i-full".to_string(),
                    event: "PAY".to_string(),
                    from_state: "created".to_string(),
                    to_state: "paid".to_string(),
                    payload: json!({}),
                    ctx: json!({"items_ready": true}),
                    event_id: None,
                    idempotency_key: None,
                },
            )
            .unwrap();

        engine
            .apply_replicated_entry(
                0,
                WalEntry::ApplyEvent {
                    instance_id: "i-full".to_string(),
                    event: "SHIP".to_string(),
                    from_state: "paid".to_string(),
                    to_state: "shipped".to_string(),
                    payload: json!({"tracking": "XYZ"}),
                    ctx: json!({"items_ready": true, "tracking": "XYZ"}),
                    event_id: None,
                    idempotency_key: None,
                },
            )
            .unwrap();

        let instance = engine.get_instance("i-full").unwrap();
        assert_eq!(instance.state, "shipped");
        assert_eq!(instance.ctx["tracking"], "XYZ");

        engine
            .apply_replicated_entry(
                0,
                WalEntry::DeleteInstance {
                    instance_id: "i-full".to_string(),
                    idempotency_key: None,
                    deleted_at: None,
                },
            )
            .unwrap();

        assert!(engine.get_instance("i-full").is_err());
    }

    #[test]
    fn test_apply_replicated_sequences_are_monotonic() {
        let (_dir, engine) = test_engine();

        let (seq1, off1) = engine
            .apply_replicated_entry(
                0,
                WalEntry::PutMachine {
                    machine: "m1".to_string(),
                    version: 1,
                    definition_hash: "a".to_string(),
                    definition: sample_definition(),
                    guard_syntax: GUARD_SYNTAX_STRICT,
                },
            )
            .unwrap();

        let (seq2, off2) = engine
            .apply_replicated_entry(
                0,
                WalEntry::CreateInstance {
                    instance_id: "i1".to_string(),
                    machine: "m1".to_string(),
                    version: 1,
                    initial_state: "created".to_string(),
                    initial_ctx: json!({}),
                    idempotency_key: None,
                },
            )
            .unwrap();

        let (seq3, off3) = engine
            .apply_replicated_entry(
                0,
                WalEntry::ApplyEvent {
                    instance_id: "i1".to_string(),
                    event: "PAY".to_string(),
                    from_state: "created".to_string(),
                    to_state: "paid".to_string(),
                    payload: json!({}),
                    ctx: json!({}),
                    event_id: None,
                    idempotency_key: None,
                },
            )
            .unwrap();

        assert_eq!(seq1, 1);
        assert_eq!(seq2, 2);
        assert_eq!(seq3, 3);
        assert!(off1 < off2);
        assert!(off2 < off3);
    }

    #[test]
    fn test_apply_replicated_snapshot_and_checkpoint_are_noops() {
        let (_dir, engine) = test_engine();

        // Snapshot and Checkpoint entries should be accepted but not affect state
        let (seq1, _) = engine
            .apply_replicated_entry(
                0,
                WalEntry::Snapshot {
                    instance_id: "nonexistent".to_string(),
                    snapshot_id: "snap-1".to_string(),
                    state: "s".to_string(),
                    ctx: json!({}),
                },
            )
            .unwrap();

        let (seq2, _) = engine
            .apply_replicated_entry(0, WalEntry::Checkpoint { timestamp: 0 })
            .unwrap();

        assert_eq!(seq1, 1);
        assert_eq!(seq2, 2);
        assert_eq!(engine.instance_count(), 0);
    }

    // =========================================================================
    // Idempotency Key Limit Tests
    // =========================================================================

    fn loop_definition() -> Value {
        json!({
            "states": ["open"],
            "initial": "open",
            "transitions": [{"from": "open", "event": "TICK", "to": "open"}]
        })
    }

    fn loop_instance(engine: &StateMachineEngine, id: &str) {
        engine.put_machine("loop", 1, &loop_definition()).unwrap();
        engine
            .create_instance(id, "loop", 1, json!({}), None)
            .unwrap();
    }

    fn tick(engine: &StateMachineEngine, id: &str, key: &str) -> ApplyResult {
        engine
            .apply_event(id, "TICK", json!({}), None, None, None, Some(key))
            .unwrap()
    }

    fn cached_keys(engine: &StateMachineEngine, id: &str) -> Vec<String> {
        engine
            .idempotency_records(id)
            .into_iter()
            .map(|r| r.key)
            .collect()
    }

    #[test]
    fn test_key_limit_evicts_oldest_key() {
        let (_dir, engine) = test_engine();
        let engine = engine.with_max_idempotency_keys(3);
        loop_instance(&engine, "i-1");
        for i in 0..4 {
            assert!(tick(&engine, "i-1", &format!("k{i}")).applied);
        }

        assert_eq!(engine.idempotency_records("i-1").len(), 3);
        assert!(!tick(&engine, "i-1", "k3").applied);
        // k0 was evicted, so a retry with it is applied again.
        assert!(tick(&engine, "i-1", "k0").applied);
    }

    #[test]
    fn test_default_engine_has_no_key_limit() {
        let (_dir, engine) = test_engine();
        assert_eq!(engine.max_idempotency_keys(), 0);
        loop_instance(&engine, "i-1");
        for i in 0..50 {
            tick(&engine, "i-1", &format!("k{i}"));
        }
        assert_eq!(engine.idempotency_records("i-1").len(), 50);
    }

    #[test]
    fn test_key_limit_trims_after_recovery() {
        let (dir, engine) = test_engine();
        loop_instance(&engine, "i-1");
        for i in 0..5 {
            tick(&engine, "i-1", &format!("k{i}"));
        }
        drop(engine);

        let engine = reopen(&dir).with_max_idempotency_keys(2);
        assert_eq!(cached_keys(&engine, "i-1"), vec!["k3", "k4"]);
        assert!(!tick(&engine, "i-1", "k4").applied);
        assert!(tick(&engine, "i-1", "k2").applied);
    }

    #[test]
    fn test_key_limit_applies_during_recovery() {
        let (dir, engine) = test_engine();
        loop_instance(&engine, "i-1");
        for i in 0..5 {
            tick(&engine, "i-1", &format!("k{i}"));
        }
        let snapshot = snapshot_of(&engine, "i-1");
        let machines = engine.machine_records().unwrap();
        let head = engine.wal().latest_offset().unwrap().as_u64();
        for i in 5..8 {
            tick(&engine, "i-1", &format!("k{i}"));
        }
        drop(engine);

        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let recovery = RecoveryState {
            machines,
            snapshots: vec![snapshot],
            machines_wal_offset: head,
        };
        let engine = StateMachineEngine::new_with_options(
            config,
            recovery,
            EngineOptions {
                max_idempotency_keys: 2,
            },
        )
        .unwrap();
        assert_eq!(engine.max_idempotency_keys(), 2);
        assert_eq!(cached_keys(&engine, "i-1"), vec!["k6", "k7"]);
        assert!(tick(&engine, "i-1", "k5").applied);
    }

    #[test]
    fn test_key_limit_trims_oversized_snapshot() {
        let (dir, engine) = test_engine();
        loop_instance(&engine, "i-1");
        for i in 0..5 {
            tick(&engine, "i-1", &format!("k{i}"));
        }
        let snapshot = snapshot_of(&engine, "i-1");
        let machines = engine.machine_records().unwrap();
        let head = engine.wal().latest_offset().unwrap().as_u64();
        drop(engine);

        let recovery = RecoveryState {
            machines,
            snapshots: vec![snapshot],
            machines_wal_offset: head,
        };
        let engine = reopen_with(&dir, recovery).with_max_idempotency_keys(2);
        assert_eq!(cached_keys(&engine, "i-1"), vec!["k3", "k4"]);
    }

    #[test]
    fn test_reapplied_evicted_key_is_cached_once() {
        let (dir, engine) = test_engine();
        let engine = engine.with_max_idempotency_keys(2);
        loop_instance(&engine, "i-1");
        for key in ["k0", "k1", "k2"] {
            tick(&engine, "i-1", key);
        }
        assert!(tick(&engine, "i-1", "k0").applied);
        assert_eq!(cached_keys(&engine, "i-1"), vec!["k2", "k0"]);
        drop(engine);

        // Without a limit, replay sees k0 twice in the WAL; it must still be
        // cached once.
        let unlimited = reopen(&dir);
        assert_eq!(cached_keys(&unlimited, "i-1"), vec!["k1", "k2", "k0"]);
        drop(unlimited);

        let engine = reopen(&dir).with_max_idempotency_keys(2);
        assert_eq!(cached_keys(&engine, "i-1"), vec!["k2", "k0"]);
        assert!(!tick(&engine, "i-1", "k0").applied);
        assert!(tick(&engine, "i-1", "k1").applied);
    }

    #[test]
    fn test_replicated_idempotent_retry_reports_local_sequence() {
        let (_dir, engine) = test_engine();
        engine
            .apply_replicated_entry(
                1,
                WalEntry::PutMachine {
                    machine: "loop".to_string(),
                    version: 1,
                    definition_hash: "abc".to_string(),
                    definition: loop_definition(),
                    guard_syntax: GUARD_SYNTAX_STRICT,
                },
            )
            .unwrap();
        engine
            .apply_replicated_entry(
                2,
                WalEntry::CreateInstance {
                    instance_id: "i-1".to_string(),
                    machine: "loop".to_string(),
                    version: 1,
                    initial_state: "open".to_string(),
                    initial_ctx: json!({}),
                    idempotency_key: None,
                },
            )
            .unwrap();
        let (seq, _) = engine
            .apply_replicated_entry(
                3,
                WalEntry::ApplyEvent {
                    instance_id: "i-1".to_string(),
                    event: "TICK".to_string(),
                    from_state: "open".to_string(),
                    to_state: "open".to_string(),
                    payload: json!({}),
                    ctx: json!({}),
                    event_id: None,
                    idempotency_key: Some("k".to_string()),
                },
            )
            .unwrap();

        // After promotion, a retry must report the event's real sequence.
        let retry = tick(&engine, "i-1", "k");
        assert!(!retry.applied);
        assert_eq!(retry.sequence, seq);
        assert_eq!(engine.idempotency_records("i-1")[0].sequence, seq);
    }

    #[test]
    fn test_replicated_entries_respect_key_limit() {
        let (_dir, engine) = test_engine();
        let engine = engine.with_max_idempotency_keys(2);
        engine
            .apply_replicated_entry(
                1,
                WalEntry::PutMachine {
                    machine: "loop".to_string(),
                    version: 1,
                    definition_hash: "abc".to_string(),
                    definition: loop_definition(),
                    guard_syntax: GUARD_SYNTAX_STRICT,
                },
            )
            .unwrap();
        engine
            .apply_replicated_entry(
                2,
                WalEntry::CreateInstance {
                    instance_id: "i-1".to_string(),
                    machine: "loop".to_string(),
                    version: 1,
                    initial_state: "open".to_string(),
                    initial_ctx: json!({}),
                    idempotency_key: None,
                },
            )
            .unwrap();
        for i in 0..4u64 {
            engine
                .apply_replicated_entry(
                    10 + i,
                    WalEntry::ApplyEvent {
                        instance_id: "i-1".to_string(),
                        event: "TICK".to_string(),
                        from_state: "open".to_string(),
                        to_state: "open".to_string(),
                        payload: json!({}),
                        ctx: json!({}),
                        event_id: None,
                        idempotency_key: Some(format!("k{i}")),
                    },
                )
                .unwrap();
        }
        assert_eq!(cached_keys(&engine, "i-1"), vec!["k2", "k3"]);
    }

    #[test]
    fn test_snapshot_records_respect_key_limit() {
        let (_dir, engine) = test_engine();
        let engine = engine.with_max_idempotency_keys(3);
        loop_instance(&engine, "i-1");
        for i in 0..5 {
            tick(&engine, "i-1", &format!("k{i}"));
        }
        let snapshot = snapshot_of(&engine, "i-1");
        let keys: Vec<&str> = snapshot
            .idempotency
            .iter()
            .map(|r| r.key.as_str())
            .collect();
        assert_eq!(keys, vec!["k2", "k3", "k4"]);
    }

    #[test]
    fn test_key_limit_zero_means_unlimited() {
        let (_dir, engine) = test_engine();
        let engine = engine.with_max_idempotency_keys(0);
        loop_instance(&engine, "i-1");
        for i in 0..20 {
            tick(&engine, "i-1", &format!("k{i}"));
        }
        assert_eq!(engine.idempotency_records("i-1").len(), 20);
    }

    #[test]
    fn test_idempotency_reuse_conflicts_on_different_event_or_payload_and_survives_recovery() {
        let dir = TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        let wal_cfg = || WalConfig::new(&wal_dir).with_fsync_policy(rstmdb_wal::FsyncPolicy::Never);
        let def = json!({
            "states": ["created", "paid", "cancelled"],
            "initial": "created",
            "transitions": [
                {"from": "created", "event": "PAY", "to": "paid"},
                {"from": "created", "event": "CANCEL", "to": "cancelled"}
            ]
        });

        let saved_snapshot;
        let machine_records;
        {
            let engine = StateMachineEngine::new(wal_cfg()).unwrap();
            engine.put_machine("order", 1, &def).unwrap();
            engine
                .create_instance("i-1", "order", 1, json!({"tag": "orig"}), Some("create-k1"))
                .unwrap();

            // Same create_instance idempotency key with different initial_ctx is rejected.
            let create_conflict = engine
                .create_instance(
                    "i-1",
                    "order",
                    1,
                    json!({"tag": "other"}),
                    Some("create-k1"),
                )
                .unwrap_err();
            assert!(
                matches!(create_conflict, CoreError::IdempotencyConflict { .. }),
                "{create_conflict:?}"
            );

            // Apply PAY with two-key payload under k-1.
            let first = engine
                .apply_event(
                    "i-1",
                    "PAY",
                    json!({"amount": 10, "currency": "EUR"}),
                    None,
                    None,
                    Some("evt-1"),
                    Some("k-1"),
                )
                .unwrap();
            assert!(first.applied);

            // Identical request with reordered JSON keys replays cleanly.
            let mut reordered = serde_json::Map::new();
            reordered.insert("currency".to_string(), json!("EUR"));
            reordered.insert("amount".to_string(), json!(10));
            let replay = engine
                .apply_event(
                    "i-1",
                    "PAY",
                    Value::Object(reordered),
                    None,
                    None,
                    Some("evt-1"),
                    Some("k-1"),
                )
                .unwrap();
            assert!(!replay.applied);
            assert_eq!(replay.to_state, "paid");

            // Different event with same key is rejected and state stays unchanged.
            let err_event = engine
                .apply_event(
                    "i-1",
                    "CANCEL",
                    json!({"amount": 10, "currency": "EUR"}),
                    None,
                    None,
                    Some("evt-1"),
                    Some("k-1"),
                )
                .unwrap_err();
            assert!(
                matches!(err_event, CoreError::IdempotencyConflict { .. }),
                "{err_event:?}"
            );

            // Same event + different payload is rejected.
            let err_payload = engine
                .apply_event(
                    "i-1",
                    "PAY",
                    json!({"amount": 20, "currency": "EUR"}),
                    None,
                    None,
                    Some("evt-1"),
                    Some("k-1"),
                )
                .unwrap_err();
            assert!(matches!(err_payload, CoreError::IdempotencyConflict { .. }));

            // Same event + payload + different event_id replays cleanly (event_id excluded).
            let retry_evt_id = engine
                .apply_event(
                    "i-1",
                    "PAY",
                    json!({"amount": 10, "currency": "EUR"}),
                    None,
                    None,
                    Some("evt-2"),
                    Some("k-1"),
                )
                .unwrap();
            assert!(!retry_evt_id.applied);
            assert_eq!(retry_evt_id.wal_offset, first.wal_offset);

            saved_snapshot = snapshot_of(&engine, "i-1");
            assert!(saved_snapshot.idempotency[0].request_hash.is_some());
            machine_records = engine.machine_records().unwrap();
        }

        // Reopen from WAL replay (recomputes fingerprint).
        let replayed = StateMachineEngine::new(wal_cfg()).unwrap();
        let replay_conflict = replayed
            .apply_event("i-1", "CANCEL", json!({}), None, None, None, Some("k-1"))
            .unwrap_err();
        assert!(matches!(
            replay_conflict,
            CoreError::IdempotencyConflict { .. }
        ));
        let replay_create_conflict = replayed
            .create_instance(
                "i-1",
                "order",
                1,
                json!({"tag": "other"}),
                Some("create-k1"),
            )
            .unwrap_err();
        assert!(matches!(
            replay_create_conflict,
            CoreError::IdempotencyConflict { .. }
        ));

        // Reopen purely from snapshot (no WAL) -> preserves request_hash.
        let snap_dir = TempDir::new().unwrap();
        let snap_engine = StateMachineEngine::new_with_recovery(
            WalConfig::new(snap_dir.path()).with_fsync_policy(rstmdb_wal::FsyncPolicy::Never),
            RecoveryState {
                machines: machine_records,
                machines_wal_offset: 100,
                snapshots: vec![saved_snapshot],
            },
        )
        .unwrap();
        let snap_conflict = snap_engine
            .apply_event(
                "i-1",
                "PAY",
                json!({"amount": 99}),
                None,
                None,
                Some("evt-1"),
                Some("k-1"),
            )
            .unwrap_err();
        assert!(matches!(
            snap_conflict,
            CoreError::IdempotencyConflict { .. }
        ));
    }

    #[test]
    fn test_legacy_snapshot_without_request_hash_replays_cleanly() {
        let dir = TempDir::new().unwrap();
        let legacy_snap_json = r#"{
            "snapshot_id": "snap-legacy",
            "instance_id": "i-legacy",
            "machine": "loop",
            "version": 1,
            "state": "open",
            "ctx": {},
            "wal_offset": 2,
            "created_at": 0,
            "idempotency": [{
                "key": "k-old",
                "from_state": "open",
                "to_state": "open",
                "ctx": {},
                "wal_offset": 2,
                "sequence": 2
            }]
        }"#;
        let snapshot: InstanceSnapshot = serde_json::from_str(legacy_snap_json).unwrap();
        assert!(snapshot.idempotency[0].request_hash.is_none());

        let engine = StateMachineEngine::new_with_recovery(
            WalConfig::new(dir.path()).with_fsync_policy(rstmdb_wal::FsyncPolicy::Never),
            RecoveryState {
                machines: vec![],
                machines_wal_offset: 0,
                snapshots: vec![snapshot],
            },
        )
        .unwrap();
        let res = engine
            .apply_event(
                "i-legacy",
                "TICK",
                json!({}),
                None,
                None,
                None,
                Some("k-old"),
            )
            .unwrap();
        assert!(!res.applied);
    }

    #[test]
    fn test_upgrade_recovery_preserves_legacy_guard_literals() {
        let dir = TempDir::new().unwrap();
        let wal_config = WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::EveryWrite);

        let snap_def = json!({
            "states": ["open", "done"],
            "initial": "open",
            "transitions": [{
                "from": "open",
                "event": "GO",
                "to": "done",
                "guard": r#"ctx.path == "C:\dir""#
            }]
        });
        let wal_def = json!({
            "states": ["open", "done"],
            "initial": "open",
            "transitions": [{
                "from": "open",
                "event": "GO",
                "to": "done",
                "guard": r#"ctx.s == "a\nb""#
            }]
        });

        // Seed a WAL containing a pre-upgrade PutMachine entry (omitting guard_syntax)
        // with raw backslashes.
        {
            let wal = Wal::open(wal_config.clone()).unwrap();
            let legacy_wal_entry: WalEntry = serde_json::from_value(json!({
                "type": "put_machine",
                "machine": "wal_legacy",
                "version": 1,
                "definition_hash": "legacy-wal-hash",
                "definition": wal_def
            }))
            .unwrap();
            wal.append(&legacy_wal_entry).unwrap();
        }

        // Seed recovery snapshot machines (simulating pre-upgrade machines.json without guard_syntax).
        let legacy_record: MachineRecord = serde_json::from_value(json!({
            "machine": "snap_legacy",
            "version": 1,
            "definition": snap_def
        }))
        .unwrap();
        assert_eq!(legacy_record.guard_syntax, GUARD_SYNTAX_LEGACY);
        let recovery = RecoveryState {
            machines: vec![legacy_record],
            snapshots: Vec::new(),
            machines_wal_offset: 0,
        };

        let engine = StateMachineEngine::new_with_recovery(wal_config, recovery)
            .expect("recovery must keep persisted legacy guard literals intact");

        let i_snap = engine
            .create_instance(
                "i-snap",
                "snap_legacy",
                1,
                json!({ "path": r"C:\dir" }),
                None,
            )
            .unwrap();
        assert_eq!(i_snap.0.state, "open");
        let res_snap = engine
            .apply_event("i-snap", "GO", json!({}), None, None, None, None)
            .unwrap();
        assert_eq!(res_snap.to_state, "done");

        engine
            .create_instance("i-wal", "wal_legacy", 1, json!({ "s": r"a\nb" }), None)
            .unwrap();
        let res_wal = engine
            .apply_event("i-wal", "GO", json!({}), None, None, None, None)
            .unwrap();
        assert_eq!(res_wal.to_state, "done");

        // Re-exporting compacted machine records preserves legacy guard_syntax (0 / omitted in JSON)
        // so later restarts never silently reinterpret pre-upgrade definitions.
        let exported = engine.machine_records().unwrap();
        assert!(exported
            .iter()
            .all(|r| r.guard_syntax == GUARD_SYNTAX_LEGACY));
        let exported_json = serde_json::to_string(&exported).unwrap();
        assert!(!exported_json.contains("guard_syntax"));

        // New PUT_MACHINE submissions still enforce strict JSON escape validation.
        let err = engine.put_machine("new_strict", 1, &snap_def).unwrap_err();
        assert!(matches!(err, CoreError::InvalidGuard { .. }));
    }

    #[test]
    fn test_strict_guard_escape_survives_restart_and_snapshot_recovery() {
        let dir = TempDir::new().unwrap();
        let wal_config = WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::EveryWrite);

        // guard: ctx.s == "a\"b"   (valid in both modes: Strict decodes a"b, Legacy keeps a\"b)
        let def = json!({
            "states": ["open", "done"],
            "initial": "open",
            "transitions": [{
                "from": "open",
                "event": "GO",
                "to": "done",
                "guard": r#"ctx.s == "a\"b""#
            }]
        });

        let persisted_records_json = {
            let engine = StateMachineEngine::new(wal_config.clone()).unwrap();
            engine.put_machine("m", 1, &def).unwrap();

            engine
                .create_instance("i1-ok", "m", 1, json!({ "s": "a\"b" }), None)
                .unwrap();
            assert_eq!(
                engine
                    .apply_event("i1-ok", "GO", json!({}), None, None, None, None)
                    .unwrap()
                    .to_state,
                "done"
            );

            engine
                .create_instance("i1-raw", "m", 1, json!({ "s": r#"a\"b"# }), None)
                .unwrap();
            assert!(matches!(
                engine.apply_event("i1-raw", "GO", json!({}), None, None, None, None),
                Err(CoreError::GuardFailed { .. })
            ));

            let records = engine.machine_records().unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].guard_syntax, GUARD_SYNTAX_STRICT);
            serde_json::to_string(&records).unwrap()
        };

        // Restart from WAL: PutMachine carries guard_syntax = 1, so Strict semantics remain.
        {
            let reopened = StateMachineEngine::new(wal_config).unwrap();
            reopened
                .create_instance("i2-ok", "m", 1, json!({ "s": "a\"b" }), None)
                .unwrap();
            assert_eq!(
                reopened
                    .apply_event("i2-ok", "GO", json!({}), None, None, None, None)
                    .unwrap()
                    .to_state,
                "done"
            );

            reopened
                .create_instance("i2-raw", "m", 1, json!({ "s": r#"a\"b"# }), None)
                .unwrap();
            assert!(matches!(
                reopened.apply_event("i2-raw", "GO", json!({}), None, None, None, None),
                Err(CoreError::GuardFailed { .. })
            ));
        }

        // Snapshot/compaction recovery without WAL PutMachine entries also preserves Strict mode.
        let snap_dir = TempDir::new().unwrap();
        let records: Vec<MachineRecord> = serde_json::from_str(&persisted_records_json).unwrap();
        assert_eq!(records[0].guard_syntax, GUARD_SYNTAX_STRICT);
        let recovered = StateMachineEngine::new_with_recovery(
            WalConfig::new(snap_dir.path()).with_fsync_policy(FsyncPolicy::EveryWrite),
            RecoveryState {
                machines: records,
                snapshots: Vec::new(),
                machines_wal_offset: 0,
            },
        )
        .unwrap();

        recovered
            .create_instance("i3-ok", "m", 1, json!({ "s": "a\"b" }), None)
            .unwrap();
        assert_eq!(
            recovered
                .apply_event("i3-ok", "GO", json!({}), None, None, None, None)
                .unwrap()
                .to_state,
            "done"
        );

        recovered
            .create_instance("i3-raw", "m", 1, json!({ "s": r#"a\"b"# }), None)
            .unwrap();
        assert!(matches!(
            recovered.apply_event("i3-raw", "GO", json!({}), None, None, None, None),
            Err(CoreError::GuardFailed { .. })
        ));
    }

    #[test]
    fn test_strict_guard_escape_survives_replication_and_failover() {
        let primary_dir = TempDir::new().unwrap();
        let replica_dir = TempDir::new().unwrap();
        let replica_wal =
            WalConfig::new(replica_dir.path()).with_fsync_policy(FsyncPolicy::EveryWrite);

        let def = json!({
            "states": ["open", "done"],
            "initial": "open",
            "transitions": [{
                "from": "open",
                "event": "GO",
                "to": "done",
                "guard": r#"ctx.s == "a\"b""#
            }]
        });

        let primary = StateMachineEngine::new(
            WalConfig::new(primary_dir.path()).with_fsync_policy(FsyncPolicy::EveryWrite),
        )
        .unwrap();
        primary.put_machine("m", 1, &def).unwrap();

        let entries = primary
            .wal()
            .read_from(rstmdb_wal::WalOffset::from_u64(0), None)
            .unwrap();
        assert_eq!(entries.len(), 1);

        {
            let replica = StateMachineEngine::new(replica_wal.clone()).unwrap();
            for (_seq, offset, entry) in entries {
                // Round-trip through JSON to match replication wire framing.
                let wire = serde_json::to_string(&entry).unwrap();
                let wire_entry: WalEntry = serde_json::from_str(&wire).unwrap();
                replica
                    .apply_replicated_entry(offset.as_u64(), wire_entry)
                    .unwrap();
            }

            // Failover: promoted replica evaluates guards in Strict mode.
            replica
                .create_instance("r-ok", "m", 1, json!({ "s": "a\"b" }), None)
                .unwrap();
            assert_eq!(
                replica
                    .apply_event("r-ok", "GO", json!({}), None, None, None, None)
                    .unwrap()
                    .to_state,
                "done"
            );

            replica
                .create_instance("r-raw", "m", 1, json!({ "s": r#"a\"b"# }), None)
                .unwrap();
            assert!(matches!(
                replica.apply_event("r-raw", "GO", json!({}), None, None, None, None),
                Err(CoreError::GuardFailed { .. })
            ));
        }

        // Restarting the replica from its local WAL keeps Strict mode too.
        let restarted = StateMachineEngine::new(replica_wal).unwrap();
        restarted
            .create_instance("r2-ok", "m", 1, json!({ "s": "a\"b" }), None)
            .unwrap();
        assert_eq!(
            restarted
                .apply_event("r2-ok", "GO", json!({}), None, None, None, None)
                .unwrap()
                .to_state,
            "done"
        );
    }

    fn legacy_backslash_definition() -> Value {
        json!({
            "states": ["open", "done"],
            "initial": "open",
            "transitions": [{
                "from": "open",
                "event": "GO",
                "to": "done",
                "guard": r#"ctx.path == "C:\dir""#
            }]
        })
    }

    /// Opens an engine whose WAL holds a pre-upgrade `put_machine` entry
    /// (no `guard_syntax` field) for `legacy_m:1`.
    fn engine_with_legacy_machine(dir: &TempDir) -> StateMachineEngine {
        let wal_config = WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::EveryWrite);
        {
            let wal = Wal::open(wal_config.clone()).unwrap();
            let entry: WalEntry = serde_json::from_value(json!({
                "type": "put_machine",
                "machine": "legacy_m",
                "version": 1,
                "definition_hash": "legacy-hash",
                "definition": legacy_backslash_definition()
            }))
            .unwrap();
            wal.append(&entry).unwrap();
        }
        StateMachineEngine::new(wal_config).unwrap()
    }

    #[test]
    fn test_reput_of_legacy_definition_after_upgrade_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let engine = engine_with_legacy_machine(&dir);
        let stored = engine.get_machine("legacy_m", 1).unwrap();
        assert_eq!(stored.guard_parse_mode(), GuardParseMode::Legacy);

        let (checksum, created) = engine
            .put_machine("legacy_m", 1, &legacy_backslash_definition())
            .expect("re-PUT of the stored definition must stay idempotent");
        assert!(!created);
        assert_eq!(checksum, stored.checksum);

        // The stored definition keeps its legacy meaning.
        let still = engine.get_machine("legacy_m", 1).unwrap();
        assert_eq!(still.guard_parse_mode(), GuardParseMode::Legacy);
        engine
            .create_instance("i-1", "legacy_m", 1, json!({ "path": r"C:\dir" }), None)
            .unwrap();
        let res = engine
            .apply_event("i-1", "GO", json!({}), None, None, None, None)
            .unwrap();
        assert_eq!(res.to_state, "done");
    }

    #[test]
    fn test_reput_of_legacy_definition_in_atomic_batch_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let engine = engine_with_legacy_machine(&dir);

        let results = engine
            .apply_batch_atomic(&[BatchOp::PutMachine {
                machine: "legacy_m".to_string(),
                version: 1,
                definition: legacy_backslash_definition(),
            }])
            .expect("re-PUT inside an atomic batch must stay idempotent");
        assert!(matches!(
            results.as_slice(),
            [BatchOpResult::PutMachine { created: false, .. }]
        ));
    }

    #[test]
    fn test_changed_definition_under_legacy_version_still_conflicts() {
        let dir = TempDir::new().unwrap();
        let engine = engine_with_legacy_machine(&dir);

        let mut changed = legacy_backslash_definition();
        changed["transitions"][0]["guard"] = json!(r#"ctx.path == "C:\other""#);
        let err = engine.put_machine("legacy_m", 1, &changed).unwrap_err();
        assert!(
            matches!(err, CoreError::MachineVersionExists { .. }),
            "{err:?}"
        );

        // A new version is parsed with the current (strict) rules.
        let err = engine.put_machine("legacy_m", 2, &changed).unwrap_err();
        assert!(matches!(err, CoreError::InvalidGuard { .. }), "{err:?}");
    }

    #[test]
    fn test_recovery_rejects_unknown_guard_syntax() {
        let dir = TempDir::new().unwrap();
        let record: MachineRecord = serde_json::from_value(json!({
            "machine": "future_m",
            "version": 1,
            "definition": sample_definition(),
            "guard_syntax": 2
        }))
        .unwrap();
        let result = StateMachineEngine::new_with_recovery(
            WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::EveryWrite),
            RecoveryState {
                machines: vec![record],
                snapshots: Vec::new(),
                machines_wal_offset: 0,
            },
        );
        match result {
            Err(CoreError::InvalidDefinition { reason }) => {
                assert!(reason.contains("guard_syntax 2"), "{reason}");
                assert!(reason.contains("future_m:1"), "{reason}");
            }
            Err(other) => panic!("unexpected error: {other:?}"),
            Ok(_) => panic!("unknown guard_syntax must not load"),
        }
    }

    #[test]
    fn test_replay_skips_unknown_guard_syntax() {
        let dir = TempDir::new().unwrap();
        let wal_config = WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::EveryWrite);
        {
            let wal = Wal::open(wal_config.clone()).unwrap();
            wal.append(&WalEntry::PutMachine {
                machine: "future_m".to_string(),
                version: 1,
                definition_hash: "h".to_string(),
                definition: sample_definition(),
                guard_syntax: 2,
            })
            .unwrap();
        }
        let engine = StateMachineEngine::new(wal_config).unwrap();
        assert!(engine.get_machine("future_m", 1).is_err());
    }

    // =========================================================================
    // Tombstone purge tests
    // =========================================================================

    fn tombstone_engine(recreate: bool) -> (TempDir, StateMachineEngine) {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let engine = StateMachineEngine::new(config)
            .unwrap()
            .with_allow_instance_recreate(recreate);
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        (dir, engine)
    }

    /// Like `tombstone_engine(true)` without per-write fsyncs or tiny
    /// segments, for tests that write thousands of entries.
    fn bulk_tombstone_engine() -> (TempDir, StateMachineEngine) {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::Never);
        let engine = StateMachineEngine::new(config).unwrap();
        engine
            .put_machine("order", 1, &sample_definition())
            .unwrap();
        (dir, engine)
    }

    fn deleted_at_of(engine: &StateMachineEngine, id: &str) -> i64 {
        engine
            .instances_for_snapshot()
            .into_iter()
            .find(|(i, _)| i.id == id)
            .and_then(|(i, _)| i.deleted_at)
            .expect("tombstone with deleted_at")
    }

    #[test]
    fn purge_removes_tombstone_after_cutoff_only() {
        let (_dir, engine) = tombstone_engine(true);
        engine
            .create_instance("a", "order", 1, json!({}), None)
            .unwrap();
        engine.delete_instance("a", None).unwrap();
        let t = deleted_at_of(&engine, "a");

        assert_eq!(engine.purge_tombstones(t - 1), 0);
        assert!(engine.contains_instance("a"));
        assert_eq!(engine.tombstone_count(), 1);
        assert_eq!(engine.purge_tombstones(t), 1);
        assert!(!engine.contains_instance("a"));
        assert_eq!(engine.tombstone_count(), 0);
    }

    #[test]
    fn purge_keeps_live_instances() {
        let (_dir, engine) = tombstone_engine(true);
        engine
            .create_instance("b", "order", 1, json!({}), None)
            .unwrap();
        assert_eq!(engine.purge_tombstones(i64::MAX), 0);
        assert!(engine.get_instance("b").is_ok());
    }

    #[test]
    fn purge_clears_idempotency_cache() {
        let (_dir, engine) = tombstone_engine(true);
        engine
            .create_instance("a", "order", 1, json!({}), None)
            .unwrap();
        let first = engine
            .apply_event("a", "PAY", json!({}), None, None, None, Some("k"))
            .unwrap();
        assert!(first.applied);
        engine.delete_instance("a", None).unwrap();
        assert_eq!(engine.purge_tombstones(i64::MAX), 1);
        assert!(engine.idempotency_records("a").is_empty());
        engine
            .create_instance("a", "order", 1, json!({}), None)
            .unwrap();
        let again = engine
            .apply_event("a", "PAY", json!({}), None, None, None, Some("k"))
            .unwrap();
        assert!(again.applied);
    }

    #[test]
    fn purge_skips_recreated_instance() {
        // The re-create happens before the purge scan, so this only covers the
        // recheck of a live instance. Safety in the scan->recheck window comes
        // from the exclusive write_gate (every writer holds it shared), not
        // from this test: do not weaken the gate on the strength of it.
        let (_dir, engine) = tombstone_engine(true);
        engine
            .create_instance("a", "order", 1, json!({}), None)
            .unwrap();
        engine.delete_instance("a", None).unwrap();
        engine
            .create_instance("a", "order", 1, json!({}), None)
            .unwrap();
        assert_eq!(engine.purge_tombstones(i64::MAX), 0);
        assert!(engine.get_instance("a").is_ok());
    }

    /// The delete time is written to the WAL, so replaying the delete after a
    /// restart (no snapshot) keeps it instead of restarting the retention
    /// clock.
    #[test]
    fn replayed_delete_keeps_original_delete_time() {
        let (dir, engine) = tombstone_engine(true);
        engine
            .create_instance("a", "order", 1, json!({}), None)
            .unwrap();
        engine.delete_instance("a", None).unwrap();
        let t = deleted_at_of(&engine, "a");
        drop(engine);
        std::thread::sleep(std::time::Duration::from_millis(5));

        let engine = reopen_with(&dir, RecoveryState::default()).with_allow_instance_recreate(true);
        assert_eq!(deleted_at_of(&engine, "a"), t);
    }

    /// A replica applying a replicated delete takes the primary's delete
    /// time; an entry from an older primary (no time) falls back to now.
    #[test]
    fn replicated_delete_uses_the_entry_delete_time() {
        let (_dir, engine) = tombstone_engine(true);
        for id in ["a", "b"] {
            engine
                .create_instance(id, "order", 1, json!({}), None)
                .unwrap();
        }
        engine
            .apply_replicated_entry(
                0,
                WalEntry::DeleteInstance {
                    instance_id: "a".to_string(),
                    idempotency_key: None,
                    deleted_at: Some(1_234),
                },
            )
            .unwrap();
        assert_eq!(deleted_at_of(&engine, "a"), 1_234);

        let before = crate::instance::now_ms();
        engine
            .apply_replicated_entry(
                0,
                WalEntry::DeleteInstance {
                    instance_id: "b".to_string(),
                    idempotency_key: None,
                    deleted_at: None,
                },
            )
            .unwrap();
        assert!(deleted_at_of(&engine, "b") >= before);
    }

    #[test]
    fn instance_counts_splits_live_and_tombstones() {
        let (_dir, engine) = tombstone_engine(true);
        for id in ["a", "b", "c"] {
            engine
                .create_instance(id, "order", 1, json!({}), None)
                .unwrap();
        }
        engine.delete_instance("b", None).unwrap();
        assert_eq!(engine.instance_counts(), (2, 1));
    }

    /// More tombstones than one write-gate batch are all purged.
    #[test]
    fn purge_spans_several_batches() {
        let (_dir, engine) = bulk_tombstone_engine();
        let n = PURGE_BATCH * 2 + 7;
        for i in 0..n {
            let id = format!("t-{i}");
            engine
                .create_instance(&id, "order", 1, json!({}), None)
                .unwrap();
            engine.delete_instance(&id, None).unwrap();
        }
        engine
            .create_instance("live", "order", 1, json!({}), None)
            .unwrap();
        assert_eq!(engine.purge_tombstones(i64::MAX), n);
        assert_eq!(engine.tombstone_count(), 0);
        assert!(engine.get_instance("live").is_ok());
    }

    /// Ids re-created between the candidate scan and the purge (the window
    /// a sweep leaves while it deletes snapshots) are re-checked and kept,
    /// including when a creator runs concurrently with the purge itself.
    #[test]
    fn purge_with_stale_candidates_keeps_recreated_instances() {
        let (_dir, engine) = bulk_tombstone_engine();
        let n = PURGE_BATCH + 300;
        let ids: Vec<String> = (0..n).map(|i| format!("r-{i}")).collect();
        for id in &ids {
            engine
                .create_instance(id, "order", 1, json!({}), None)
                .unwrap();
            engine.delete_instance(id, None).unwrap();
        }
        let expired = engine.expired_tombstones(i64::MAX);
        assert_eq!(expired.len(), n);

        // Every 4th id is re-created before the purge, every 4th + 2 while
        // it runs; the rest stay tombstones.
        for id in ids.iter().step_by(4) {
            engine
                .create_instance(id, "order", 1, json!({}), None)
                .unwrap();
        }
        std::thread::scope(|scope| {
            scope.spawn(|| engine.purge_tombstone_ids(&expired, i64::MAX));
            scope.spawn(|| {
                for id in ids.iter().skip(2).step_by(4) {
                    engine
                        .create_instance(id, "order", 1, json!({}), None)
                        .unwrap();
                }
            });
        });

        for (i, id) in ids.iter().enumerate() {
            match i % 4 {
                0 | 2 => {
                    let inst = engine.get_instance(id).expect("re-created instance lost");
                    assert!(!inst.is_deleted());
                }
                _ => assert!(!engine.contains_instance(id)),
            }
        }
    }

    #[test]
    fn recreate_blocked_in_window_allowed_after_purge() {
        let (_dir, engine) = tombstone_engine(false);
        engine
            .create_instance("a", "order", 1, json!({}), None)
            .unwrap();
        engine.delete_instance("a", None).unwrap();
        let err = engine
            .create_instance("a", "order", 1, json!({}), None)
            .unwrap_err();
        assert!(matches!(err, CoreError::InstanceExists { .. }));
        assert_eq!(engine.purge_tombstones(i64::MAX), 1);
        assert!(engine
            .create_instance("a", "order", 1, json!({}), None)
            .is_ok());
    }

    #[test]
    fn delete_after_purge_is_not_found() {
        let (_dir, engine) = tombstone_engine(true);
        engine
            .create_instance("a", "order", 1, json!({}), None)
            .unwrap();
        engine.delete_instance("a", None).unwrap();
        assert_eq!(engine.purge_tombstones(i64::MAX), 1);
        let err = engine.delete_instance("a", None).unwrap_err();
        assert!(matches!(err, CoreError::InstanceNotFound { .. }));
    }

    #[test]
    fn apply_with_cached_key_after_purge_is_not_found() {
        let (_dir, engine) = tombstone_engine(true);
        engine
            .create_instance("a", "order", 1, json!({}), None)
            .unwrap();
        engine
            .apply_event("a", "PAY", json!({}), None, None, None, Some("k"))
            .unwrap();
        engine.delete_instance("a", None).unwrap();
        assert_eq!(engine.purge_tombstones(i64::MAX), 1);
        let err = engine
            .apply_event("a", "PAY", json!({}), None, None, None, Some("k"))
            .unwrap_err();
        assert!(matches!(err, CoreError::InstanceNotFound { .. }));
    }

    #[test]
    fn create_retry_with_same_key_after_purge_creates_new_instance() {
        let (_dir, engine) = tombstone_engine(false);
        let (old, _) = engine
            .create_instance("a", "order", 1, json!({"n": 1}), Some("k"))
            .unwrap();
        engine
            .apply_event("a", "PAY", json!({}), None, None, None, None)
            .unwrap();
        engine.delete_instance("a", None).unwrap();
        assert_eq!(engine.purge_tombstones(i64::MAX), 1);

        // The purge dropped the old create record, so the key is free again.
        let (created, _) = engine
            .create_instance("a", "order", 1, json!({"n": 1}), Some("k"))
            .unwrap();
        assert!(created.last_wal_offset > old.last_wal_offset);
        assert_eq!(created.state, "created");
        assert!(!created.is_deleted());
        let live = engine.get_instance("a").unwrap();
        assert_eq!(live.state, "created");
        assert_eq!(live.ctx, json!({"n": 1}));

        // A second retry replays the new create instead of failing.
        let (replayed, _) = engine
            .create_instance("a", "order", 1, json!({"n": 1}), Some("k"))
            .unwrap();
        assert_eq!(replayed.last_wal_offset, created.last_wal_offset);
        assert_eq!(replayed.state, "created");
        assert_eq!(engine.instance_count(), 1);
    }
}
