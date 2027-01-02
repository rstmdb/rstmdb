//! Command handlers.

use crate::auth::TokenValidator;
use crate::backup::{BackupOpError, BackupRegistry, CHUNK_SIZE};
use crate::broadcast::{EventBroadcaster, EventFilter, InstanceEvent};
use crate::config::AuthConfig;
use crate::error::ServerError;
use crate::metrics::Metrics;
use crate::replication::{ReplicaClient, ReplicationManager};
use crate::session::{Session, SessionState, WireMode};
use base64::Engine as _;
use parking_lot::Mutex as PlMutex;
use rstmdb_core::engine::{ApplyResult, BatchError, BatchOp, BatchOpResult};
use rstmdb_core::instance::InstanceSnapshot;
use rstmdb_core::StateMachineEngine;
use rstmdb_protocol::message::*;
use rstmdb_protocol::ErrorCode;
use rstmdb_protocol::PROTOCOL_VERSION;
use rstmdb_storage::SnapshotStore;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use tokio::sync::broadcast;

/// Server capabilities and limits.
#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub features: Vec<String>,
    pub max_frame_bytes: u32,
    pub max_batch_ops: u32,
}

impl Default for ServerInfo {
    fn default() -> Self {
        Self {
            name: "rstmdb".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            features: vec![
                "idempotency".to_string(),
                // Idempotency keys survive restarts and WAL compaction, and
                // CREATE_INSTANCE honors them.
                "durable_idempotency".to_string(),
                "batch".to_string(),
                "wal_read".to_string(),
            ],
            max_frame_bytes: 16 * 1024 * 1024,
            max_batch_ops: 100,
        }
    }
}

/// Command handler that dispatches RCP requests to the engine.
///
/// # Examples
///
/// ```
/// use rstmdb_server::handler::{CommandHandler, ServerInfo};
/// use rstmdb_core::StateMachineEngine;
/// use rstmdb_wal::{WalConfig, FsyncPolicy};
/// use rstmdb_protocol::{Request, Operation};
/// use rstmdb_server::session::Session;
/// use serde_json::json;
/// use std::sync::Arc;
/// use std::net::{SocketAddr, IpAddr, Ipv4Addr};
///
/// let dir = tempfile::TempDir::new().unwrap();
/// let engine = Arc::new(StateMachineEngine::new(
///     WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::EveryWrite),
/// ).unwrap());
/// let handler = CommandHandler::new(engine);
///
/// let mut session = Session::new(
///     SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345),
///     false,
/// );
///
/// // Ping
/// let response = handler.handle(&mut session, &Request::new("1", Operation::Ping));
/// assert!(response.is_ok());
/// ```
pub struct CommandHandler {
    engine: Arc<StateMachineEngine>,
    snapshot_store: Option<Arc<SnapshotStore>>,
    info: ServerInfo,
    /// Token validator for authentication.
    token_validator: Option<TokenValidator>,
    /// Whether authentication is required.
    auth_required: bool,
    /// Maximum number of versions per machine (0 = unlimited).
    max_machine_versions: u32,
    /// Event broadcaster for watch subscriptions.
    broadcaster: Option<Arc<EventBroadcaster>>,
    /// Metrics for request tracking.
    metrics: Option<Arc<Metrics>>,
    /// Whether the FLUSH_ALL operation is allowed.
    allow_flush_all: bool,
    /// Whether this handler is in read-only mode (replica).
    read_only: bool,
    /// Replication manager (primary mode). Set after construction via
    /// `set_replication_manager`; read-only thereafter.
    replication_manager: OnceLock<Arc<ReplicationManager>>,
    /// Replica client (replica mode). Set after construction via
    /// `set_replica_client`; read-only thereafter.
    replica_client: OnceLock<Arc<ReplicaClient>>,
    /// In-progress hot backups (BackupBegin/Chunk/End).
    backup_registry: Arc<BackupRegistry>,
    /// Shared gate: held during backup staging so auto-compaction cannot delete
    /// a WAL segment mid-copy. Set by the server binary; unset in tests.
    compaction_gate: OnceLock<Arc<PlMutex<()>>>,
}

impl CommandHandler {
    /// Creates a new command handler.
    pub fn new(engine: Arc<StateMachineEngine>) -> Self {
        Self {
            engine,
            snapshot_store: None,
            info: ServerInfo::default(),
            token_validator: None,
            auth_required: false,
            max_machine_versions: 0,
            broadcaster: None,
            metrics: None,
            allow_flush_all: false,
            read_only: false,
            replication_manager: OnceLock::new(),
            replica_client: OnceLock::new(),
            backup_registry: Arc::new(BackupRegistry::new()),
            compaction_gate: OnceLock::new(),
        }
    }

    /// Creates a new command handler with authentication.
    pub fn with_auth(engine: Arc<StateMachineEngine>, auth_config: &AuthConfig) -> Self {
        let token_validator = if auth_config.required && !auth_config.token_hashes.is_empty() {
            Some(TokenValidator::new(auth_config.token_hashes.clone()))
        } else {
            None
        };

        Self {
            engine,
            snapshot_store: None,
            info: ServerInfo::default(),
            token_validator,
            auth_required: auth_config.required,
            max_machine_versions: 0,
            broadcaster: None,
            metrics: None,
            allow_flush_all: false,
            read_only: false,
            replication_manager: OnceLock::new(),
            replica_client: OnceLock::new(),
            backup_registry: Arc::new(BackupRegistry::new()),
            compaction_gate: OnceLock::new(),
        }
    }

    /// Creates a new command handler with snapshot support.
    pub fn with_snapshots(
        engine: Arc<StateMachineEngine>,
        snapshot_dir: impl AsRef<Path>,
    ) -> Result<Self, ServerError> {
        let snapshot_store = SnapshotStore::open(snapshot_dir)?;
        Ok(Self {
            engine,
            snapshot_store: Some(Arc::new(snapshot_store)),
            info: ServerInfo::default(),
            token_validator: None,
            auth_required: false,
            max_machine_versions: 0,
            broadcaster: None,
            metrics: None,
            allow_flush_all: false,
            read_only: false,
            replication_manager: OnceLock::new(),
            replica_client: OnceLock::new(),
            backup_registry: Arc::new(BackupRegistry::new()),
            compaction_gate: OnceLock::new(),
        })
    }

    /// Creates a new command handler with snapshots and authentication.
    pub fn with_snapshots_and_auth(
        engine: Arc<StateMachineEngine>,
        snapshot_dir: impl AsRef<Path>,
        auth_config: &AuthConfig,
    ) -> Result<Self, ServerError> {
        let snapshot_store = Arc::new(SnapshotStore::open(snapshot_dir)?);
        Ok(Self::with_snapshot_store_and_auth(
            engine,
            snapshot_store,
            auth_config,
        ))
    }

    /// Creates a command handler sharing an already-open snapshot store.
    ///
    /// The server must use a single `SnapshotStore` per data directory: each
    /// store keeps its own in-memory index and rewrites `index.json`, so two
    /// stores on one directory would overwrite each other's entries.
    pub fn with_snapshot_store_and_auth(
        engine: Arc<StateMachineEngine>,
        snapshot_store: Arc<SnapshotStore>,
        auth_config: &AuthConfig,
    ) -> Self {
        let token_validator = if auth_config.required && !auth_config.token_hashes.is_empty() {
            Some(TokenValidator::new(auth_config.token_hashes.clone()))
        } else {
            None
        };

        Self {
            engine,
            snapshot_store: Some(snapshot_store),
            info: ServerInfo::default(),
            token_validator,
            auth_required: auth_config.required,
            max_machine_versions: 0,
            broadcaster: None,
            metrics: None,
            allow_flush_all: false,
            read_only: false,
            replication_manager: OnceLock::new(),
            replica_client: OnceLock::new(),
            backup_registry: Arc::new(BackupRegistry::new()),
            compaction_gate: OnceLock::new(),
        }
    }

    /// Creates a new command handler with custom server info.
    pub fn with_info(engine: Arc<StateMachineEngine>, info: ServerInfo) -> Self {
        Self {
            engine,
            snapshot_store: None,
            info,
            token_validator: None,
            auth_required: false,
            max_machine_versions: 0,
            broadcaster: None,
            metrics: None,
            allow_flush_all: false,
            read_only: false,
            replication_manager: OnceLock::new(),
            replica_client: OnceLock::new(),
            backup_registry: Arc::new(BackupRegistry::new()),
            compaction_gate: OnceLock::new(),
        }
    }

    /// Sets the event broadcaster for watch subscriptions.
    pub fn with_broadcaster(mut self, broadcaster: Arc<EventBroadcaster>) -> Self {
        self.broadcaster = Some(broadcaster);
        self
    }

    /// Sets the metrics instance.
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Sets the maximum number of versions per machine (0 = unlimited).
    pub fn with_max_machine_versions(mut self, max: u32) -> Self {
        self.max_machine_versions = max;
        self
    }

    /// Enables or disables the FLUSH_ALL operation.
    pub fn with_allow_flush_all(mut self, allow: bool) -> Self {
        self.allow_flush_all = allow;
        self
    }

    /// Sets the handler to read-only mode (for replicas).
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Sets the replication manager (for primaries). Can only be set once.
    /// Subsequent calls are silently ignored.
    pub fn set_replication_manager(&self, manager: Arc<ReplicationManager>) {
        let _ = self.replication_manager.set(manager);
    }

    /// Sets the replica client (for replicas). Used by
    /// `handle_replication_status` to report this replica's lag and primary
    /// connection state. Can only be set once.
    pub fn set_replica_client(&self, client: Arc<ReplicaClient>) {
        let _ = self.replica_client.set(client);
    }

    /// Shares the compaction gate so staging and auto-compaction are mutually
    /// exclusive. Idempotent; a second call is ignored.
    pub fn set_compaction_gate(&self, gate: Arc<PlMutex<()>>) {
        let _ = self.compaction_gate.set(gate);
    }

    /// The backup registry (used by the server's TTL sweep task).
    pub fn backup_registry(&self) -> &Arc<BackupRegistry> {
        &self.backup_registry
    }

    /// Releases all backups owned by a session (call on session close).
    pub fn release_session_backups(&self, session_id: &str) {
        self.backup_registry.release_session(session_id);
    }

    /// Data directory = the WAL directory's parent.
    fn data_dir(&self) -> std::path::PathBuf {
        self.engine
            .wal()
            .dir()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.engine.wal().dir().to_path_buf())
    }

    fn backup_err_to_server(e: BackupOpError) -> ServerError {
        match e {
            BackupOpError::NotFound => ServerError::NotFound("no such backup id".into()),
            BackupOpError::NotOwner => {
                ServerError::InvalidRequest("backup id belongs to another session".into())
            }
            BackupOpError::AlreadyActive => {
                ServerError::InvalidRequest("session already has an active backup".into())
            }
            BackupOpError::BadRange => {
                ServerError::InvalidRequest("chunk range out of bounds".into())
            }
            other => ServerError::Internal(other.to_string()),
        }
    }

    /// Returns a reference to the broadcaster, if set.
    pub fn broadcaster(&self) -> Option<&Arc<EventBroadcaster>> {
        self.broadcaster.as_ref()
    }

    /// Returns a reference to the metrics, if set.
    pub fn metrics(&self) -> Option<&Arc<Metrics>> {
        self.metrics.as_ref()
    }

    /// Updates gauge metrics from current engine state.
    pub fn update_gauge_metrics(&self) {
        if let Some(ref metrics) = self.metrics {
            crate::metrics::refresh_engine_gauges(&self.engine, metrics);
        }
    }

    /// Runs a write request. Under `every_write` a write waits for an
    /// fsync, so it runs off the async runtime: the other requests keep
    /// their workers, and the writers that share one group fsync are not
    /// capped at the worker count (#59). Other policies rarely wait, and
    /// leaving the worker costs more than it saves there.
    fn write<R>(&self, f: impl FnOnce() -> R) -> R {
        if self.engine.wal().fsync_policy() == rstmdb_wal::FsyncPolicy::EveryWrite {
            crate::blocking::off_runtime(f)
        } else {
            f()
        }
    }

    /// Returns whether an operation is a write (mutating) operation.
    pub fn is_write_operation(op: &Operation) -> bool {
        matches!(
            op,
            Operation::PutMachine
                | Operation::CreateInstance
                | Operation::ApplyEvent
                | Operation::DeleteInstance
                | Operation::Batch
                | Operation::FlushAll
                | Operation::Compact
        )
    }

    /// Returns whether authentication is required for an operation.
    fn requires_auth(&self, op: &Operation) -> bool {
        if !self.auth_required {
            return false;
        }
        // Commands that do NOT require auth (even when auth_required=true)
        !matches!(
            op,
            Operation::Hello |   // Must complete handshake
            Operation::Auth |    // Must be able to authenticate
            Operation::Ping |    // Health checks should work
            Operation::Bye // Graceful disconnect
        )
    }

    /// Handles a request and returns a response.
    pub fn handle(&self, session: &mut Session, request: &Request) -> Response {
        session.record_request();

        let op_name = Self::operation_name(&request.op);

        // Start timing for metrics
        let timer = self.metrics.as_ref().map(|m| {
            m.request_duration
                .with_label_values(&[op_name])
                .start_timer()
        });

        // AUTH ENFORCEMENT: Check if command requires authentication
        if self.requires_auth(&request.op) && !session.is_authenticated() {
            // Record metrics
            if let Some(ref metrics) = self.metrics {
                metrics.requests_total.with_label_values(&[op_name]).inc();
                metrics
                    .errors_total
                    .with_label_values(&["UNAUTHORIZED"])
                    .inc();
            }
            drop(timer); // Observation happens on drop
            return Response::error(
                &request.id,
                ResponseError::new(
                    ErrorCode::Unauthorized,
                    "authentication required".to_string(),
                ),
            );
        }

        // READ-ONLY ENFORCEMENT: Reject write operations on replicas
        if self.read_only && Self::is_write_operation(&request.op) {
            if let Some(ref metrics) = self.metrics {
                metrics.requests_total.with_label_values(&[op_name]).inc();
                metrics
                    .errors_total
                    .with_label_values(&["READ_ONLY_MODE"])
                    .inc();
            }
            drop(timer);
            return Response::error(
                &request.id,
                ResponseError::new(
                    ErrorCode::ReadOnlyMode,
                    "server is in read-only mode (replica)".to_string(),
                ),
            );
        }

        let result = match request.op {
            Operation::Hello => self.handle_hello(session, &request.params),
            Operation::Auth => self.handle_auth(session, &request.params),
            Operation::Ping => self.handle_ping(),
            Operation::Bye => self.handle_bye(session),
            Operation::Info => self.handle_info(),
            Operation::ReplicationStatus => self.handle_replication_status(),
            Operation::PutMachine => self.write(|| self.handle_put_machine(&request.params)),
            Operation::GetMachine => self.handle_get_machine(&request.params),
            Operation::ListMachines => self.handle_list_machines(&request.params),
            Operation::CreateInstance => {
                self.write(|| self.handle_create_instance(&request.params))
            }
            Operation::GetInstance => self.handle_get_instance(&request.params),
            Operation::ListInstances => self.handle_list_instances(&request.params),
            Operation::DeleteInstance => {
                self.write(|| self.handle_delete_instance(&request.params))
            }
            Operation::ApplyEvent => self.write(|| self.handle_apply_event(&request.params)),
            Operation::Batch => self.write(|| self.handle_batch(session, &request.params)),
            Operation::SnapshotInstance => {
                crate::blocking::off_runtime(|| self.handle_snapshot_instance(&request.params))
            }
            Operation::WalRead => self.handle_wal_read(&request.params),
            Operation::WalStats => self.handle_wal_stats(),
            Operation::Compact => {
                crate::blocking::off_runtime(|| self.handle_compact(&request.params))
            }
            Operation::WatchInstance => self.handle_watch_instance_cmd(session, &request.params),
            Operation::WatchAll => self.handle_watch_all_cmd(session, &request.params),
            Operation::Unwatch => self.handle_unwatch(session, &request.params),
            Operation::BackupBegin => {
                crate::blocking::off_runtime(|| self.handle_backup_begin(session, &request.params))
            }
            Operation::BackupChunk => self.handle_backup_chunk(session, &request.params),
            Operation::BackupEnd => self.handle_backup_end(session, &request.params),
            Operation::FlushAll => crate::blocking::off_runtime(|| self.handle_flush_all()),
            Operation::Replicate | Operation::ReplicateAck => Err(ServerError::InvalidRequest(
                "replication operations are handled internally".to_string(),
            )),
        };

        // Record metrics
        if let Some(ref metrics) = self.metrics {
            metrics.requests_total.with_label_values(&[op_name]).inc();
            if let Err(ref e) = result {
                let error_code = Self::error_code_name(e.error_code());
                metrics.errors_total.with_label_values(&[error_code]).inc();
            }
        }
        drop(timer); // Observation happens on drop

        match result {
            Ok(value) => Response::ok(&request.id, value),
            Err(e) => Response::error(&request.id, Self::response_error(&e)),
        }
    }

    /// Builds the protocol error for a failed request.
    fn response_error(e: &ServerError) -> ResponseError {
        let mut error = ResponseError::new(e.error_code(), e.to_string());
        // A fail-closed WAL (detached segment, failed write or fsync) refuses
        // every write until the server is restarted: retrying cannot succeed.
        let wal = match e {
            ServerError::Wal(w)
            | ServerError::Core(rstmdb_core::CoreError::Wal(w))
            | ServerError::Storage(rstmdb_storage::StorageError::Wal(w)) => Some(w),
            _ => None,
        };
        if wal.is_some_and(|w| w.is_fail_closed()) {
            error.retryable = false;
        }
        if let ServerError::AtomicBatchFailed {
            index,
            committed,
            op_code,
            ..
        } = e
        {
            error = error
                .with_detail("failed_op_index", *index as u64)
                .with_detail("failed_op_code", op_code.to_string())
                .with_detail("committed_ops", *committed as u64);
            // Retrying a partially committed batch would apply its prefix twice.
            if *committed > 0 {
                error.retryable = false;
            }
        }
        error
    }

    /// Returns the string name for an operation.
    fn operation_name(op: &Operation) -> &'static str {
        match op {
            Operation::Hello => "HELLO",
            Operation::Auth => "AUTH",
            Operation::Ping => "PING",
            Operation::Bye => "BYE",
            Operation::Info => "INFO",
            Operation::ReplicationStatus => "REPLICATION_STATUS",
            Operation::PutMachine => "PUT_MACHINE",
            Operation::GetMachine => "GET_MACHINE",
            Operation::ListMachines => "LIST_MACHINES",
            Operation::CreateInstance => "CREATE_INSTANCE",
            Operation::GetInstance => "GET_INSTANCE",
            Operation::ListInstances => "LIST_INSTANCES",
            Operation::DeleteInstance => "DELETE_INSTANCE",
            Operation::ApplyEvent => "APPLY_EVENT",
            Operation::Batch => "BATCH",
            Operation::SnapshotInstance => "SNAPSHOT_INSTANCE",
            Operation::WalRead => "WAL_READ",
            Operation::WalStats => "WAL_STATS",
            Operation::Compact => "COMPACT",
            Operation::WatchInstance => "WATCH_INSTANCE",
            Operation::WatchAll => "WATCH_ALL",
            Operation::Unwatch => "UNWATCH",
            Operation::BackupBegin => "BACKUP_BEGIN",
            Operation::BackupChunk => "BACKUP_CHUNK",
            Operation::BackupEnd => "BACKUP_END",
            Operation::FlushAll => "FLUSH_ALL",
            Operation::Replicate => "REPLICATE",
            Operation::ReplicateAck => "REPLICATE_ACK",
        }
    }

    /// Returns the string name for an error code.
    fn error_code_name(code: ErrorCode) -> &'static str {
        code.as_str()
    }

    fn handle_hello(&self, session: &mut Session, params: &Value) -> Result<Value, ServerError> {
        let hello: HelloParams = serde_json::from_value(params.clone())
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;

        // Check protocol version
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(ServerError::InvalidRequest(format!(
                "unsupported protocol version: {}",
                hello.protocol_version
            )));
        }

        // Negotiate wire mode
        let wire_mode = if hello.wire_modes.contains(&"binary_json".to_string()) {
            WireMode::BinaryJson
        } else if hello.wire_modes.contains(&"jsonl".to_string()) {
            WireMode::Jsonl
        } else {
            WireMode::BinaryJson
        };

        // Negotiate features
        let supported_features: HashSet<_> = self.info.features.iter().cloned().collect();
        let client_features: HashSet<_> = hello.features.into_iter().collect();
        let negotiated: HashSet<_> = supported_features
            .intersection(&client_features)
            .cloned()
            .collect();

        session.complete_handshake(
            hello.protocol_version,
            wire_mode,
            hello.client_name,
            negotiated.clone(),
        );

        let result = HelloResult {
            protocol_version: PROTOCOL_VERSION,
            wire_mode: match wire_mode {
                WireMode::BinaryJson => "binary_json".to_string(),
                WireMode::Jsonl => "jsonl".to_string(),
            },
            server_name: self.info.name.clone(),
            server_version: self.info.version.clone(),
            features: negotiated.into_iter().collect(),
        };

        Ok(serde_json::to_value(result)?)
    }

    fn handle_auth(&self, session: &mut Session, params: &Value) -> Result<Value, ServerError> {
        let auth: AuthParams = serde_json::from_value(params.clone())
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;

        // Validate method
        if auth.method != "bearer" {
            return Err(ServerError::AuthFailed(format!(
                "unsupported auth method: {}",
                auth.method
            )));
        }

        // If no validator configured, auth is disabled - accept any non-empty token
        // (This provides backward compatibility when auth_required=false)
        if self.token_validator.is_none() {
            if !auth.token.is_empty() {
                session.set_authenticated(true);
                session.set_state(SessionState::Authenticated);
                return Ok(json!({"authenticated": true}));
            } else {
                return Err(ServerError::AuthFailed("empty token".to_string()));
            }
        }

        // Validate token against configured hashes
        let validator = self.token_validator.as_ref().unwrap();
        if validator.validate(&auth.token) {
            session.set_authenticated(true);
            session.set_state(SessionState::Authenticated);
            Ok(json!({"authenticated": true}))
        } else {
            Err(ServerError::AuthFailed("invalid token".to_string()))
        }
    }

    fn handle_ping(&self) -> Result<Value, ServerError> {
        Ok(json!({"pong": true}))
    }

    fn handle_bye(&self, session: &mut Session) -> Result<Value, ServerError> {
        session.set_state(SessionState::Closing);
        Ok(json!({"goodbye": true}))
    }

    fn handle_info(&self) -> Result<Value, ServerError> {
        // Re-checks the open WAL segment against the file at its path (one
        // stat), so a deleted or replaced WAL shows here before any write.
        let wal = match self.engine.wal().check_writable() {
            Ok(()) => json!({"writable": true, "error": null}),
            Err(e) => json!({"writable": false, "error": e.to_string()}),
        };
        Ok(json!({
            "server_name": self.info.name,
            "server_version": self.info.version,
            "protocol_version": PROTOCOL_VERSION,
            "features": self.info.features,
            "max_frame_bytes": self.info.max_frame_bytes,
            "max_batch_ops": self.info.max_batch_ops,
            "wal": wal,
        }))
    }

    fn handle_replication_status(&self) -> Result<Value, ServerError> {
        if let Some(mgr) = self.replication_manager.get() {
            let primary_seq = self.engine.wal().next_sequence().saturating_sub(1);
            let replicas: Vec<Value> = mgr
                .replica_stats()
                .into_iter()
                .map(|(id, acked, lag)| {
                    json!({
                        "replica_id": id,
                        "last_acked_sequence": acked,
                        "lag_entries": lag,
                    })
                })
                .collect();
            return Ok(json!({
                "role": "primary",
                "mode": if mgr.is_sync() { "sync" } else { "async" },
                "primary_sequence": primary_seq,
                "connected_replicas": mgr.connected_replica_count(),
                "replicas": replicas,
            }));
        }

        if let Some(client) = self.replica_client.get() {
            return Ok(json!({
                "role": "replica",
                "upstream": client.primary_addr(),
                "last_applied_sequence": client.last_applied_sequence(),
                "primary_sequence": client.primary_sequence(),
                "lag_entries": client.lag_entries(),
                "lag_seconds": client.lag_seconds(),
                "halted": client.halted(),
            }));
        }

        Ok(json!({ "role": "standalone" }))
    }

    fn handle_put_machine(&self, params: &Value) -> Result<Value, ServerError> {
        let p: PutMachineParams = serde_json::from_value(params.clone())
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;

        // Check if version limit would be exceeded
        if self.max_machine_versions > 0 {
            let versions = self.engine.get_machine_versions(&p.machine);
            // Only check if this is a new version (not an update to existing)
            if !versions.contains(&p.version)
                && versions.len() >= self.max_machine_versions as usize
            {
                return Err(ServerError::MachineVersionLimitExceeded(format!(
                    "machine '{}' already has {} versions (limit: {})",
                    p.machine,
                    versions.len(),
                    self.max_machine_versions
                )));
            }
        }

        let (checksum, created) = self
            .engine
            .put_machine(&p.machine, p.version, &p.definition)?;

        // Update gauge metrics
        self.update_gauge_metrics();

        let result = PutMachineResult {
            machine: p.machine,
            version: p.version,
            stored_checksum: checksum,
            created,
        };

        Ok(serde_json::to_value(result)?)
    }

    fn handle_get_machine(&self, params: &Value) -> Result<Value, ServerError> {
        let p: GetMachineParams = serde_json::from_value(params.clone())
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;

        let definition = self.engine.get_machine(&p.machine, p.version)?;

        let result = GetMachineResult {
            definition: definition.to_json(),
            checksum: definition.checksum.clone(),
        };

        Ok(serde_json::to_value(result)?)
    }

    fn handle_list_machines(&self, _params: &Value) -> Result<Value, ServerError> {
        let machines = self.engine.list_machines();
        let mut items: Vec<_> = machines
            .into_iter()
            .map(|(name, versions)| {
                json!({
                    "machine": name,
                    "versions": versions,
                })
            })
            .collect();

        // Sort machines alphabetically by name
        items.sort_by(|a, b| {
            let name_a = a["machine"].as_str().unwrap_or("");
            let name_b = b["machine"].as_str().unwrap_or("");
            name_a.cmp(name_b)
        });

        Ok(json!({
            "items": items,
        }))
    }

    fn handle_create_instance(&self, params: &Value) -> Result<Value, ServerError> {
        let p: CreateInstanceParams = serde_json::from_value(params.clone())
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;

        let instance_id = p
            .instance_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        let (instance, _seq) = self.engine.create_instance(
            &instance_id,
            &p.machine,
            p.version,
            p.initial_ctx,
            p.idempotency_key.as_deref(),
        )?;

        // Update gauge metrics
        self.update_gauge_metrics();

        let result = CreateInstanceResult {
            instance_id: instance.id,
            state: instance.state,
            wal_offset: instance.last_wal_offset,
        };

        Ok(serde_json::to_value(result)?)
    }

    fn handle_get_instance(&self, params: &Value) -> Result<Value, ServerError> {
        let p: GetInstanceParams = serde_json::from_value(params.clone())
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;

        let instance = self.engine.get_instance(&p.instance_id)?;

        let result = GetInstanceResult {
            machine: instance.machine,
            version: instance.version,
            state: instance.state,
            ctx: instance.ctx,
            last_event_id: instance.last_event_id,
            last_wal_offset: instance.last_wal_offset,
        };

        Ok(serde_json::to_value(result)?)
    }

    fn handle_list_instances(&self, params: &Value) -> Result<Value, ServerError> {
        let p: ListInstancesParams = if params.is_null() {
            ListInstancesParams::default()
        } else {
            serde_json::from_value(params.clone())
                .map_err(|e| ServerError::InvalidRequest(e.to_string()))?
        };

        let all_instances = self.engine.get_all_instances();

        // Apply filters
        let filtered: Vec<_> = all_instances
            .into_iter()
            .filter(|i| {
                // Filter by machine if specified
                if let Some(ref machine) = p.machine {
                    if &i.machine != machine {
                        return false;
                    }
                }
                // Filter by state if specified
                if let Some(ref state) = p.state {
                    if &i.state != state {
                        return false;
                    }
                }
                true
            })
            .collect();

        let total = filtered.len() as u64;

        // Apply pagination
        let offset = p.offset.unwrap_or(0) as usize;
        let limit = p.limit.unwrap_or(100) as usize;

        let paginated: Vec<_> = filtered.into_iter().skip(offset).take(limit).collect();

        let has_more = (offset + paginated.len()) < total as usize;

        // Convert to summaries (without ctx for efficiency)
        let instances: Vec<InstanceSummary> = paginated
            .into_iter()
            .map(|i| InstanceSummary {
                id: i.id,
                machine: i.machine,
                version: i.version,
                state: i.state,
                created_at: i.created_at,
                updated_at: i.updated_at,
                last_wal_offset: i.last_wal_offset,
            })
            .collect();

        let result = ListInstancesResult {
            instances,
            total,
            has_more,
        };

        Ok(serde_json::to_value(result)?)
    }

    fn handle_delete_instance(&self, params: &Value) -> Result<Value, ServerError> {
        let instance_id = params["instance_id"]
            .as_str()
            .ok_or_else(|| ServerError::InvalidRequest("missing instance_id".to_string()))?;

        let idempotency_key = params["idempotency_key"].as_str();

        let wal_offset = self.engine.delete_instance(instance_id, idempotency_key)?;

        // Update gauge metrics
        self.update_gauge_metrics();

        Ok(json!({
            "instance_id": instance_id,
            "deleted": true,
            "wal_offset": wal_offset,
        }))
    }

    fn handle_apply_event(&self, params: &Value) -> Result<Value, ServerError> {
        let p: ApplyEventParams = serde_json::from_value(params.clone())
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;

        // Get instance info before applying (for notification)
        let instance = self.engine.get_instance(&p.instance_id)?;

        let result = self.engine.apply_event(
            &p.instance_id,
            &p.event,
            p.payload.clone(),
            p.expected_state.as_deref(),
            p.expected_wal_offset,
            p.event_id.as_deref(),
            p.idempotency_key.as_deref(),
        )?;

        // Notify watchers if event was actually applied
        if result.applied {
            self.notify_applied(
                &p.instance_id,
                &instance.machine,
                instance.version,
                &p.event,
                p.payload,
                &result,
            );

            // Update gauge metrics after successful apply
            self.update_gauge_metrics();
        }

        let apply_result = ApplyEventResult {
            from_state: result.from_state,
            to_state: result.to_state,
            ctx: Some(result.ctx),
            wal_offset: result.wal_offset,
            applied: result.applied,
            event_id: p.event_id,
        };

        Ok(serde_json::to_value(apply_result)?)
    }

    /// Notifies watchers of an applied event.
    fn notify_applied(
        &self,
        instance_id: &str,
        machine: &str,
        version: u32,
        event: &str,
        payload: Value,
        result: &ApplyResult,
    ) {
        if let Some(broadcaster) = &self.broadcaster {
            broadcaster.notify(InstanceEvent {
                instance_id: instance_id.to_string(),
                machine: machine.to_string(),
                version,
                wal_offset: result.wal_offset,
                from_state: result.from_state.clone(),
                to_state: result.to_state.clone(),
                event: event.to_string(),
                payload,
                ctx: result.ctx.clone(),
            });
        }
    }

    fn handle_batch(&self, session: &mut Session, params: &Value) -> Result<Value, ServerError> {
        let mode = params["mode"].as_str().unwrap_or("best_effort");
        let ops = params["ops"]
            .as_array()
            .ok_or_else(|| ServerError::InvalidRequest("missing ops array".to_string()))?;

        if ops.len() > self.info.max_batch_ops as usize {
            return Err(ServerError::InvalidRequest(format!(
                "batch size {} exceeds limit {}",
                ops.len(),
                self.info.max_batch_ops
            )));
        }

        if mode == "atomic" {
            return self.handle_atomic_batch(ops);
        }

        let mut results = Vec::new();

        for op in ops {
            let op_type = op["op"]
                .as_str()
                .ok_or_else(|| ServerError::InvalidRequest("missing op type".to_string()))?;

            let request = Request {
                msg_type: "request".to_string(),
                id: "batch".to_string(),
                op: serde_json::from_value(json!(op_type))
                    .map_err(|e| ServerError::InvalidRequest(e.to_string()))?,
                params: op["params"].clone(),
            };

            let response = self.handle(session, &request);

            results.push(json!({
                "status": if response.is_ok() { "ok" } else { "error" },
                "result": response.result,
                "error": response.error,
            }));
        }

        Ok(json!({
            "results": results,
        }))
    }

    /// `atomic` batch mode: every op is parsed and validated up front before
    /// any is applied, then all are committed in order under the engine write
    /// gate. On validation failure nothing is applied; however, this is not
    /// crash-atomic — each op writes its own WAL record, so readers outside
    /// the write gate and replication streams see entries as they are written,
    /// and a mid-commit WAL write failure or crash leaves a prefix applied
    /// (reported via `committed_ops` on I/O error).
    fn handle_atomic_batch(&self, ops: &[Value]) -> Result<Value, ServerError> {
        let total = ops.len();
        let rejected = |index: usize, e: ServerError| {
            let op_code = e.error_code();
            ServerError::AtomicBatchFailed {
                index,
                committed: 0,
                rejected: true,
                op_code,
                message: format!(
                    "atomic batch rejected at op {} ({}): {}; no operations were applied",
                    index, op_code, e
                ),
            }
        };

        let mut batch_ops = Vec::with_capacity(total);
        for (index, op) in ops.iter().enumerate() {
            batch_ops.push(Self::parse_atomic_op(op).map_err(|e| rejected(index, e))?);
        }
        self.check_atomic_batch(&batch_ops)
            .map_err(|(index, e)| rejected(index, e))?;

        let results = match self.engine.apply_batch_atomic(&batch_ops) {
            Ok(results) => results,
            Err(BatchError::Rejected { index, error }) => {
                return Err(rejected(index, ServerError::Core(error)));
            }
            Err(BatchError::CommitFailed { index, error }) => {
                let e = ServerError::Core(error);
                let op_code = e.error_code();
                return Err(ServerError::AtomicBatchFailed {
                    index,
                    committed: index,
                    rejected: false,
                    op_code,
                    message: format!(
                        "atomic batch failed at op {} ({}) after committing {} of {} operations: {}",
                        index, op_code, index, total, e
                    ),
                });
            }
        };

        let mut out = Vec::with_capacity(results.len());
        for (op, result) in batch_ops.into_iter().zip(results) {
            let value = match (op, result) {
                (
                    BatchOp::PutMachine {
                        machine, version, ..
                    },
                    BatchOpResult::PutMachine { checksum, created },
                ) => serde_json::to_value(PutMachineResult {
                    machine,
                    version,
                    stored_checksum: checksum,
                    created,
                })?,
                (
                    BatchOp::CreateInstance { .. },
                    BatchOpResult::CreateInstance { instance, .. },
                ) => serde_json::to_value(CreateInstanceResult {
                    instance_id: instance.id,
                    state: instance.state,
                    wal_offset: instance.last_wal_offset,
                })?,
                (
                    BatchOp::ApplyEvent {
                        instance_id,
                        event,
                        payload,
                        event_id,
                        ..
                    },
                    BatchOpResult::ApplyEvent {
                        result,
                        machine,
                        version,
                    },
                ) => {
                    if result.applied {
                        self.notify_applied(
                            &instance_id,
                            &machine,
                            version,
                            &event,
                            payload,
                            &result,
                        );
                    }
                    serde_json::to_value(ApplyEventResult {
                        from_state: result.from_state,
                        to_state: result.to_state,
                        ctx: Some(result.ctx),
                        wal_offset: result.wal_offset,
                        applied: result.applied,
                        event_id,
                    })?
                }
                (
                    BatchOp::DeleteInstance { instance_id, .. },
                    BatchOpResult::DeleteInstance { wal_offset },
                ) => json!({
                    "instance_id": instance_id,
                    "deleted": true,
                    "wal_offset": wal_offset,
                }),
                _ => {
                    return Err(ServerError::InvalidRequest(
                        "atomic batch result does not match its operation".to_string(),
                    ))
                }
            };
            out.push(json!({
                "status": "ok",
                "result": value,
                "error": Value::Null,
            }));
        }

        self.update_gauge_metrics();

        Ok(json!({
            "results": out,
        }))
    }

    /// Parses one op of an atomic batch. Only write operations are allowed.
    fn parse_atomic_op(op: &Value) -> Result<BatchOp, ServerError> {
        let op_type = op["op"]
            .as_str()
            .ok_or_else(|| ServerError::InvalidRequest("missing op type".to_string()))?;
        let operation: Operation = serde_json::from_value(json!(op_type))
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;
        let params = op["params"].clone();
        let invalid = |e: serde_json::Error| ServerError::InvalidRequest(e.to_string());

        match operation {
            Operation::PutMachine => {
                let p: PutMachineParams = serde_json::from_value(params).map_err(invalid)?;
                Ok(BatchOp::PutMachine {
                    machine: p.machine,
                    version: p.version,
                    definition: p.definition,
                })
            }
            Operation::CreateInstance => {
                let p: CreateInstanceParams = serde_json::from_value(params).map_err(invalid)?;
                Ok(BatchOp::CreateInstance {
                    instance_id: p
                        .instance_id
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    machine: p.machine,
                    version: p.version,
                    initial_ctx: p.initial_ctx,
                    idempotency_key: p.idempotency_key,
                })
            }
            Operation::ApplyEvent => {
                let p: ApplyEventParams = serde_json::from_value(params).map_err(invalid)?;
                Ok(BatchOp::ApplyEvent {
                    instance_id: p.instance_id,
                    event: p.event,
                    payload: p.payload,
                    expected_state: p.expected_state,
                    expected_wal_offset: p.expected_wal_offset,
                    event_id: p.event_id,
                    idempotency_key: p.idempotency_key,
                })
            }
            Operation::DeleteInstance => {
                let instance_id = params["instance_id"]
                    .as_str()
                    .ok_or_else(|| ServerError::InvalidRequest("missing instance_id".to_string()))?;
                Ok(BatchOp::DeleteInstance {
                    instance_id: instance_id.to_string(),
                    idempotency_key: params["idempotency_key"].as_str().map(str::to_string),
                })
            }
            other => Err(ServerError::InvalidRequest(format!(
                "{} is not allowed in an atomic batch (allowed: PUT_MACHINE, CREATE_INSTANCE, APPLY_EVENT, DELETE_INSTANCE)",
                Self::operation_name(&other)
            ))),
        }
    }

    /// Server-level checks for an atomic batch that the engine does not make
    /// (the machine version limit). Returns the index of the failing op.
    fn check_atomic_batch(&self, ops: &[BatchOp]) -> Result<(), (usize, ServerError)> {
        let mut new_versions: HashMap<&str, HashSet<u32>> = HashMap::new();

        for (index, op) in ops.iter().enumerate() {
            if let BatchOp::PutMachine {
                machine, version, ..
            } = op
            {
                if self.max_machine_versions == 0 {
                    continue;
                }
                let mut versions: HashSet<u32> = self
                    .engine
                    .get_machine_versions(machine)
                    .into_iter()
                    .collect();
                let added = new_versions.entry(machine.as_str()).or_default();
                versions.extend(added.iter().copied());
                if !versions.contains(version)
                    && versions.len() >= self.max_machine_versions as usize
                {
                    return Err((
                        index,
                        ServerError::MachineVersionLimitExceeded(format!(
                            "machine '{}' already has {} versions (limit: {})",
                            machine,
                            versions.len(),
                            self.max_machine_versions
                        )),
                    ));
                }
                added.insert(*version);
            }
        }
        Ok(())
    }

    fn handle_snapshot_instance(&self, params: &Value) -> Result<Value, ServerError> {
        // Not a WAL write (so not in `is_write_operation`, which also drives the
        // sync-replication wait), but replicas must not persist snapshots: their
        // instance offsets are the primary's, and recovery after promotion would
        // compare them against the local WAL.
        if self.read_only {
            return Err(ServerError::ReadOnlyMode);
        }

        // Refuse persisting snapshots once the WAL is detached from disk.
        self.engine.wal().check_writable()?;

        let instance_id = params["instance_id"]
            .as_str()
            .ok_or_else(|| ServerError::InvalidRequest("missing instance_id".to_string()))?;

        // Snapshot store writes stay out of compaction passes and hot-backup
        // staging: a pass computes its boundary from the store, so a snapshot
        // written mid-pass could leave the store behind what it then deletes.
        // Taken before reading the instance so the snapshot is never older
        // than one a pass already wrote (the store also refuses that).
        let _held = self.compaction_gate.get().map(|g| g.lock());

        let instance = self.engine.get_instance(instance_id)?;
        let snapshot_id = format!("snap-{}", uuid::Uuid::new_v4());

        // If we have a snapshot store, persist the snapshot
        if let Some(store) = &self.snapshot_store {
            let snapshot = InstanceSnapshot::from_instance(&instance, &snapshot_id)
                .with_idempotency(self.engine.idempotency_records(instance_id));
            // Never persist a snapshot ahead of the WAL entries it covers.
            self.engine.wal().sync()?;
            let meta = store.create_snapshot(&snapshot)?;

            Ok(json!({
                "instance_id": instance_id,
                "snapshot_id": meta.snapshot_id,
                "wal_offset": meta.wal_offset,
                "size_bytes": meta.size_bytes,
                "checksum": meta.checksum,
            }))
        } else {
            // No snapshot store configured, return basic info
            Ok(json!({
                "instance_id": instance_id,
                "snapshot_id": snapshot_id,
                "wal_offset": instance.last_wal_offset,
            }))
        }
    }

    fn handle_flush_all(&self) -> Result<Value, ServerError> {
        if !self.allow_flush_all {
            return Err(ServerError::InvalidRequest(
                "FLUSH_ALL is disabled. Set storage.allow_flush_all=true in config to enable."
                    .to_string(),
            ));
        }

        // Keep compaction out until the store is cleared: a pass in between
        // would snapshot pre-flush state that recovery then has to discard.
        let _held = self.compaction_gate.get().map(|g| g.lock());

        // Durable from here: the FlushAll marker is fsynced. If clearing the
        // store fails, recovery still ignores and discards the stale files.
        let flushed = self.engine.flush_all()?;
        self.update_gauge_metrics();

        if let Some(store) = &self.snapshot_store {
            store.clear()?;
        }

        Ok(json!({
            "flushed": true,
            "instances_removed": flushed.instances_removed,
            "machines_removed": flushed.machines_removed,
        }))
    }

    fn handle_backup_begin(&self, session: &Session, params: &Value) -> Result<Value, ServerError> {
        let compression = match params["compression"].as_str().unwrap_or("gzip") {
            "none" => rstmdb_backup::Compression::None,
            "gzip" | "" => rstmdb_backup::Compression::Gzip,
            other => {
                return Err(ServerError::InvalidRequest(format!(
                    "unknown compression '{other}' (want gzip|none)"
                )))
            }
        };
        let data_dir = self.data_dir();
        let (head_offset, head_seq) = crate::backup_head(&data_dir);
        let role = if self.read_only { "replica" } else { "primary" };
        let meta = rstmdb_backup::ManifestMeta {
            rstmdb_version: env!("CARGO_PKG_VERSION").to_string(),
            wal_head_offset: head_offset,
            wal_head_sequence: head_seq,
            machine_count: None,
            instance_count: Some(self.engine.get_all_instances().len() as u64),
            source: Some(serde_json::json!({ "role": role, "mode": "hot" })),
        };

        let outcome = self
            .backup_registry
            .begin(
                session.id.as_str(),
                &data_dir,
                meta,
                compression,
                self.compaction_gate.get(),
            )
            .map_err(Self::backup_err_to_server)?;

        Ok(serde_json::json!({
            "backup_id": outcome.backup_id,
            "manifest": outcome.manifest,
            "total_bytes": outcome.total_bytes,
            "chunk_size": outcome.chunk_size,
        }))
    }

    fn handle_backup_chunk(&self, session: &Session, params: &Value) -> Result<Value, ServerError> {
        let backup_id = params["backup_id"]
            .as_str()
            .ok_or_else(|| ServerError::InvalidRequest("missing backup_id".into()))?;
        let offset = params["offset"].as_u64().unwrap_or(0);
        let len = params["len"].as_u64().unwrap_or(CHUNK_SIZE);

        let (bytes, eof) = self
            .backup_registry
            .read_chunk(backup_id, session.id.as_str(), offset, len)
            .map_err(Self::backup_err_to_server)?;

        Ok(serde_json::json!({
            "bytes": base64::engine::general_purpose::STANDARD.encode(&bytes),
            "eof": eof,
        }))
    }

    fn handle_backup_end(&self, session: &Session, params: &Value) -> Result<Value, ServerError> {
        let backup_id = params["backup_id"]
            .as_str()
            .ok_or_else(|| ServerError::InvalidRequest("missing backup_id".into()))?;
        self.backup_registry
            .end(backup_id, session.id.as_str())
            .map_err(Self::backup_err_to_server)?;
        Ok(serde_json::json!({ "ok": true }))
    }

    fn handle_compact(&self, params: &Value) -> Result<Value, ServerError> {
        let force_snapshot = params["force_snapshot"].as_bool().unwrap_or(false);

        let snapshot_store = self.snapshot_store.as_ref().ok_or_else(|| {
            ServerError::InvalidRequest("snapshot store not configured".to_string())
        })?;

        // Hold the shared gate (if any) for the duration of the snapshot +
        // compact pass so hot-backup staging can't observe a WAL/snapshot
        // mid-mutate. Mirrors CompactionManager::run_compaction.
        let _held = self.compaction_gate.get().map(|g| g.lock());

        let mode = if force_snapshot {
            crate::compaction::SnapshotMode::Changed
        } else {
            crate::compaction::SnapshotMode::MissingOnly
        };
        // Keep the segments connected replicas still need (primary only).
        let replicas = self
            .replication_manager
            .get()
            .map(|m| m.compaction_floor_source());
        let pass = crate::compaction::snapshot_and_compact_for_replicas(
            &self.engine,
            snapshot_store,
            mode,
            replicas.as_ref(),
        )?;
        let snapshots_created = pass.snapshots_created;
        let segments_deleted = pass.segments_deleted;
        // Estimate bytes reclaimed (segment_size * deleted_count)
        let bytes_reclaimed = (segments_deleted as u64) * 64 * 1024 * 1024; // Approximate
        drop(_held);

        // Report current state
        let total_snapshots = snapshot_store.snapshot_count();
        let wal_segments = self.engine.wal().segment_ids().len();

        Ok(json!({
            "snapshots_created": snapshots_created,
            "segments_deleted": segments_deleted,
            "bytes_reclaimed": bytes_reclaimed,
            "total_snapshots": total_snapshots,
            "wal_segments": wal_segments,
        }))
    }

    fn handle_wal_read(&self, params: &Value) -> Result<Value, ServerError> {
        let from_offset = params["from_offset"]
            .as_u64()
            .ok_or_else(|| ServerError::InvalidRequest("missing from_offset".to_string()))?;

        let limit = params["limit"].as_u64().map(|l| l as usize);

        let wal = self.engine.wal();
        let entries = wal.read_from(rstmdb_wal::WalOffset::from_u64(from_offset), limit)?;

        let records: Vec<_> = entries
            .into_iter()
            .map(|(seq, offset, entry)| {
                json!({
                    "sequence": seq,
                    "offset": offset.as_u64(),
                    "entry": entry,
                })
            })
            .collect();

        let next_offset = records.last().map(|r| r["offset"].as_u64().unwrap() + 1);

        Ok(json!({
            "records": records,
            "next_offset": next_offset,
        }))
    }

    fn handle_wal_stats(&self) -> Result<Value, ServerError> {
        let wal = self.engine.wal();
        let stats = wal.stats();
        let segment_ids = wal.segment_ids();
        let total_size = wal.total_size();
        let next_sequence = wal.next_sequence();
        // Entry count is next_sequence - 1 (sequence starts at 1)
        let entry_count = next_sequence.saturating_sub(1);
        let latest_offset = wal.latest_offset().map(|o| o.as_u64());

        Ok(json!({
            "entry_count": entry_count,
            "segment_count": segment_ids.len(),
            "total_size_bytes": total_size,
            "latest_offset": latest_offset,
            "io_stats": {
                "bytes_written": stats.bytes_written,
                "bytes_read": stats.bytes_read,
                "writes": stats.writes,
                "reads": stats.reads,
                "fsyncs": stats.fsyncs,
            }
        }))
    }

    /// Internal handler for WATCH_INSTANCE that returns the receiver.
    fn handle_watch_instance_cmd(
        &self,
        session: &mut Session,
        params: &Value,
    ) -> Result<Value, ServerError> {
        let p: WatchInstanceParams = serde_json::from_value(params.clone())
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;

        // Verify instance exists and get current state
        let instance = self.engine.get_instance(&p.instance_id)?;

        let broadcaster = self.broadcaster.as_ref().ok_or_else(|| {
            ServerError::InvalidRequest("streaming not enabled on this server".to_string())
        })?;

        let (subscription_id, _receiver) =
            broadcaster.subscribe_instance(&p.instance_id, p.include_ctx);

        session.add_instance_subscription(subscription_id.clone(), p.instance_id.clone());

        let result = WatchInstanceResult {
            subscription_id,
            instance_id: p.instance_id,
            current_state: instance.state,
            current_wal_offset: instance.last_wal_offset,
        };

        Ok(serde_json::to_value(result)?)
    }

    /// Handles WATCH_INSTANCE and returns the receiver for streaming.
    /// This is called by the server to get both the response and the receiver.
    pub fn handle_watch_instance(
        &self,
        session: &mut Session,
        params: &Value,
    ) -> Result<(Value, broadcast::Receiver<InstanceEvent>), ServerError> {
        let p: WatchInstanceParams = serde_json::from_value(params.clone())
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;

        // Verify instance exists and get current state
        let instance = self.engine.get_instance(&p.instance_id)?;

        let broadcaster = self.broadcaster.as_ref().ok_or_else(|| {
            ServerError::InvalidRequest("streaming not enabled on this server".to_string())
        })?;

        let (subscription_id, receiver) =
            broadcaster.subscribe_instance(&p.instance_id, p.include_ctx);

        session.add_instance_subscription(subscription_id.clone(), p.instance_id.clone());

        // Update subscription metrics
        if let Some(ref metrics) = self.metrics {
            metrics
                .subscriptions_active
                .with_label_values(&["instance"])
                .inc();
        }

        let result = WatchInstanceResult {
            subscription_id,
            instance_id: p.instance_id,
            current_state: instance.state,
            current_wal_offset: instance.last_wal_offset,
        };

        Ok((serde_json::to_value(result)?, receiver))
    }

    /// Internal handler for WATCH_ALL that returns the value only.
    fn handle_watch_all_cmd(
        &self,
        session: &mut Session,
        params: &Value,
    ) -> Result<Value, ServerError> {
        let p: WatchAllParams = if params.is_null() {
            WatchAllParams::default()
        } else {
            serde_json::from_value(params.clone())
                .map_err(|e| ServerError::InvalidRequest(e.to_string()))?
        };

        let broadcaster = self.broadcaster.as_ref().ok_or_else(|| {
            ServerError::InvalidRequest("streaming not enabled on this server".to_string())
        })?;

        let filter = EventFilter {
            machines: p.machines,
            from_states: p.from_states,
            to_states: p.to_states,
            events: p.events,
        };

        let (subscription_id, _receiver) = broadcaster.subscribe_all(filter, p.include_ctx);

        session.add_all_subscription(subscription_id.clone());

        // Get current WAL head offset
        let wal_offset = self
            .engine
            .wal()
            .latest_offset()
            .map(|o| o.as_u64())
            .unwrap_or(0);

        let result = WatchAllResult {
            subscription_id,
            wal_offset,
        };

        Ok(serde_json::to_value(result)?)
    }

    /// Handles WATCH_ALL and returns the receiver for streaming.
    /// This is called by the server to get both the response and the receiver.
    pub fn handle_watch_all(
        &self,
        session: &mut Session,
        params: &Value,
    ) -> Result<(Value, broadcast::Receiver<InstanceEvent>, EventFilter), ServerError> {
        let p: WatchAllParams = if params.is_null() {
            WatchAllParams::default()
        } else {
            serde_json::from_value(params.clone())
                .map_err(|e| ServerError::InvalidRequest(e.to_string()))?
        };

        let broadcaster = self.broadcaster.as_ref().ok_or_else(|| {
            ServerError::InvalidRequest("streaming not enabled on this server".to_string())
        })?;

        let filter = EventFilter {
            machines: p.machines,
            from_states: p.from_states,
            to_states: p.to_states,
            events: p.events,
        };

        let (subscription_id, receiver) = broadcaster.subscribe_all(filter.clone(), p.include_ctx);

        session.add_all_subscription(subscription_id.clone());

        // Update subscription metrics
        if let Some(ref metrics) = self.metrics {
            metrics
                .subscriptions_active
                .with_label_values(&["all"])
                .inc();
        }

        // Get current WAL head offset
        let wal_offset = self
            .engine
            .wal()
            .latest_offset()
            .map(|o| o.as_u64())
            .unwrap_or(0);

        let result = WatchAllResult {
            subscription_id,
            wal_offset,
        };

        Ok((serde_json::to_value(result)?, receiver, filter))
    }

    fn handle_unwatch(&self, session: &mut Session, params: &Value) -> Result<Value, ServerError> {
        let p: UnwatchParams = serde_json::from_value(params.clone())
            .map_err(|e| ServerError::InvalidRequest(e.to_string()))?;

        // Remove from session and get type for metrics
        let removed_type = session.remove_subscription(&p.subscription_id);

        // Update subscription metrics
        if let Some(ref metrics) = self.metrics {
            match &removed_type {
                Some(crate::session::SessionSubscriptionType::Instance { .. }) => {
                    metrics
                        .subscriptions_active
                        .with_label_values(&["instance"])
                        .dec();
                }
                Some(crate::session::SessionSubscriptionType::All) => {
                    metrics
                        .subscriptions_active
                        .with_label_values(&["all"])
                        .dec();
                }
                None => {}
            }
        }

        // Also remove from broadcaster if present
        if let Some(broadcaster) = &self.broadcaster {
            broadcaster.unsubscribe(&p.subscription_id);
        }

        let result = UnwatchResult {
            subscription_id: p.subscription_id,
            removed: removed_type.is_some(),
        };

        Ok(serde_json::to_value(result)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broadcast::EventBroadcaster;
    use rstmdb_wal::{FsyncPolicy, WalConfig};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use tempfile::TempDir;

    fn test_handler() -> (TempDir, CommandHandler, Session) {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let engine = Arc::new(StateMachineEngine::new(config).unwrap());
        let handler = CommandHandler::new(engine);
        let session = Session::new(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12345),
            false,
        );
        (dir, handler, session)
    }

    fn test_session() -> Session {
        Session::new(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12345),
            false,
        )
    }

    fn test_handler_with_broadcaster() -> (TempDir, CommandHandler, Session) {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let engine = Arc::new(StateMachineEngine::new(config).unwrap());
        let broadcaster = Arc::new(EventBroadcaster::new(16));
        let handler = CommandHandler::new(engine).with_broadcaster(broadcaster);
        let session = Session::new(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12345),
            false,
        );
        (dir, handler, session)
    }

    #[test]
    fn test_hello() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::Hello).with_params(json!({
            "protocol_version": 1,
            "client_name": "test",
            "wire_modes": ["binary_json"],
            "features": ["idempotency"]
        }));

        let response = handler.handle(&mut session, &request);
        assert!(response.is_ok());
        assert_eq!(session.state(), SessionState::Authenticated);
    }

    #[test]
    fn test_ping_pong() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::Ping);
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        assert_eq!(response.result.unwrap()["pong"], true);
    }

    #[test]
    fn test_put_and_get_machine() {
        let (_dir, handler, mut session) = test_handler();

        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created", "paid"],
                "initial": "created",
                "transitions": [{"from": "created", "event": "PAY", "to": "paid"}]
            }
        }));

        let response = handler.handle(&mut session, &put_request);
        assert!(response.is_ok());

        let get_request = Request::new("2", Operation::GetMachine).with_params(json!({
            "machine": "order",
            "version": 1
        }));

        let response = handler.handle(&mut session, &get_request);
        assert!(response.is_ok());
    }

    #[test]
    fn test_create_and_apply() {
        let (_dir, handler, mut session) = test_handler();

        // Put machine
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created", "paid"],
                "initial": "created",
                "transitions": [{"from": "created", "event": "PAY", "to": "paid"}]
            }
        }));
        handler.handle(&mut session, &put_request);

        // Create instance
        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-1",
            "machine": "order",
            "version": 1
        }));
        let response = handler.handle(&mut session, &create_request);
        assert!(response.is_ok());

        // Apply event
        let apply_request = Request::new("3", Operation::ApplyEvent).with_params(json!({
            "instance_id": "i-1",
            "event": "PAY"
        }));
        let response = handler.handle(&mut session, &apply_request);
        assert!(response.is_ok());

        let result = response.result.unwrap();
        assert_eq!(result["from_state"], "created");
        assert_eq!(result["to_state"], "paid");
    }

    #[test]
    fn test_info() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::Info);
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["server_name"], "rstmdb");
        assert!(result["features"].as_array().is_some());
        assert_eq!(result["wal"]["writable"], true);
        assert!(result["wal"]["error"].is_null());
    }

    #[test]
    fn test_bye() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::Bye);
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        assert_eq!(session.state(), SessionState::Closing);
    }

    #[test]
    fn test_auth_success() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::Auth).with_params(json!({
            "method": "bearer",
            "token": "secret-token"
        }));
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        assert!(session.is_authenticated());
    }

    #[test]
    fn test_auth_failure_empty_token() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::Auth).with_params(json!({
            "method": "bearer",
            "token": ""
        }));
        let response = handler.handle(&mut session, &request);

        assert!(response.is_error());
    }

    #[test]
    fn test_list_machines() {
        let (_dir, handler, mut session) = test_handler();

        // Put a machine first
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "workflow",
            "version": 1,
            "definition": {
                "states": ["pending", "done"],
                "initial": "pending",
                "transitions": [{"from": "pending", "event": "COMPLETE", "to": "done"}]
            }
        }));
        handler.handle(&mut session, &put_request);

        let request = Request::new("2", Operation::ListMachines);
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        let items = result["items"].as_array().unwrap();
        assert!(!items.is_empty());
    }

    #[test]
    fn test_list_machines_sorted_alphabetically() {
        let (_dir, handler, mut session) = test_handler();

        // Create machines in non-alphabetical order
        let machines = ["zebra", "apple", "mango", "banana"];
        for name in machines {
            let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
                "machine": name,
                "version": 1,
                "definition": {
                    "states": ["pending", "done"],
                    "initial": "pending",
                    "transitions": [{"from": "pending", "event": "COMPLETE", "to": "done"}]
                }
            }));
            handler.handle(&mut session, &put_request);
        }

        // List machines
        let request = Request::new("2", Operation::ListMachines);
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        let items = result["items"].as_array().unwrap();

        // Verify they are sorted alphabetically
        let names: Vec<&str> = items
            .iter()
            .map(|item| item["machine"].as_str().unwrap())
            .collect();

        assert_eq!(names, vec!["apple", "banana", "mango", "zebra"]);
    }

    #[test]
    fn test_get_machine_not_found() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::GetMachine).with_params(json!({
            "machine": "nonexistent",
            "version": 1
        }));
        let response = handler.handle(&mut session, &request);

        assert!(response.is_error());
    }

    #[test]
    fn test_get_instance_not_found() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::GetInstance).with_params(json!({
            "instance_id": "nonexistent"
        }));
        let response = handler.handle(&mut session, &request);

        assert!(response.is_error());
    }

    #[test]
    fn test_list_instances() {
        let (_dir, handler, mut session) = test_handler();

        // Setup: put machine
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created", "paid"],
                "initial": "created",
                "transitions": [{"from": "created", "event": "PAY", "to": "paid"}]
            }
        }));
        handler.handle(&mut session, &put_request);

        // Create multiple instances
        for i in 1..=5 {
            let create_request = Request::new(format!("{}", i + 1), Operation::CreateInstance)
                .with_params(json!({
                    "instance_id": format!("order-{}", i),
                    "machine": "order",
                    "version": 1
                }));
            handler.handle(&mut session, &create_request);
        }

        // Apply event to some instances to change their state
        for i in 1..=3 {
            let apply_request = Request::new(format!("{}", i + 10), Operation::ApplyEvent)
                .with_params(json!({
                    "instance_id": format!("order-{}", i),
                    "event": "PAY"
                }));
            handler.handle(&mut session, &apply_request);
        }

        // List all instances
        let list_request = Request::new("20", Operation::ListInstances);
        let response = handler.handle(&mut session, &list_request);
        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["total"], 5);
        assert_eq!(result["instances"].as_array().unwrap().len(), 5);

        // Filter by state = "paid"
        let list_request = Request::new("21", Operation::ListInstances).with_params(json!({
            "state": "paid"
        }));
        let response = handler.handle(&mut session, &list_request);
        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["total"], 3);

        // Filter by state = "created"
        let list_request = Request::new("22", Operation::ListInstances).with_params(json!({
            "state": "created"
        }));
        let response = handler.handle(&mut session, &list_request);
        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["total"], 2);

        // Test pagination
        let list_request = Request::new("23", Operation::ListInstances).with_params(json!({
            "limit": 2
        }));
        let response = handler.handle(&mut session, &list_request);
        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["total"], 5);
        assert_eq!(result["instances"].as_array().unwrap().len(), 2);
        assert_eq!(result["has_more"], true);

        // Test offset
        let list_request = Request::new("24", Operation::ListInstances).with_params(json!({
            "limit": 2,
            "offset": 4
        }));
        let response = handler.handle(&mut session, &list_request);
        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["instances"].as_array().unwrap().len(), 1);
        assert_eq!(result["has_more"], false);
    }

    #[test]
    fn test_delete_instance() {
        let (_dir, handler, mut session) = test_handler();

        // Setup: put machine and create instance
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created", "paid"],
                "initial": "created",
                "transitions": [{"from": "created", "event": "PAY", "to": "paid"}]
            }
        }));
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-delete-test",
            "machine": "order",
            "version": 1
        }));
        handler.handle(&mut session, &create_request);

        // Delete instance
        let delete_request = Request::new("3", Operation::DeleteInstance).with_params(json!({
            "instance_id": "i-delete-test"
        }));
        let response = handler.handle(&mut session, &delete_request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["deleted"], true);
    }

    #[test]
    fn test_batch_best_effort() {
        let (_dir, handler, mut session) = test_handler();

        // Setup: put machine
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "batch_test",
            "version": 1,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        let batch_request = Request::new("2", Operation::Batch).with_params(json!({
            "mode": "best_effort",
            "ops": [
                {"op": "CREATE_INSTANCE", "params": {"instance_id": "b1", "machine": "batch_test", "version": 1}},
                {"op": "CREATE_INSTANCE", "params": {"instance_id": "b2", "machine": "batch_test", "version": 1}}
            ]
        }));
        let response = handler.handle(&mut session, &batch_request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["status"], "ok");
        assert_eq!(results[1]["status"], "ok");
    }

    #[test]
    fn test_batch_atomic_failure() {
        let (_dir, handler, mut session) = test_handler();

        // Batch with an invalid operation should fail atomically
        let batch_request = Request::new("1", Operation::Batch).with_params(json!({
            "mode": "atomic",
            "ops": [
                {"op": "GET_MACHINE", "params": {"machine": "nonexistent", "version": 1}}
            ]
        }));
        let response = handler.handle(&mut session, &batch_request);

        assert!(response.is_error());
    }

    fn setup_atomic_batch_fixture(handler: &CommandHandler, session: &mut Session) {
        let put_request = Request::new("s1", Operation::PutMachine).with_params(json!({
            "machine": "flow",
            "version": 1,
            "definition": {
                "states": ["a", "b", "c"],
                "initial": "a",
                "transitions": [
                    {"from": "a", "event": "NEXT", "to": "b"},
                    {"from": "b", "event": "NEXT", "to": "c"}
                ]
            }
        }));
        assert!(handler.handle(session, &put_request).is_ok());
        for id in ["x-1", "x-2"] {
            let create_request = Request::new("s2", Operation::CreateInstance).with_params(json!({
                "instance_id": id,
                "machine": "flow",
                "version": 1
            }));
            assert!(handler.handle(session, &create_request).is_ok());
        }
    }

    fn instance_state(handler: &CommandHandler, session: &mut Session, id: &str) -> Value {
        let request = Request::new("g", Operation::GetInstance).with_params(json!({
            "instance_id": id
        }));
        let response = handler.handle(session, &request);
        response.result.unwrap()["state"].clone()
    }

    #[test]
    fn test_batch_atomic_second_of_three_fails_leaves_first_unapplied() {
        let (_dir, handler, mut session) = test_handler();
        setup_atomic_batch_fixture(&handler, &mut session);
        let seq_before = handler.engine.wal().next_sequence();

        let batch_request = Request::new("1", Operation::Batch).with_params(json!({
            "mode": "atomic",
            "ops": [
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT"}},
                {"op": "APPLY_EVENT", "params": {"instance_id": "missing", "event": "NEXT"}},
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-2", "event": "NEXT"}}
            ]
        }));
        let response = handler.handle(&mut session, &batch_request);
        assert!(response.is_error());

        // Nothing was applied or written.
        assert_eq!(instance_state(&handler, &mut session, "x-1"), "a");
        assert_eq!(instance_state(&handler, &mut session, "x-2"), "a");
        assert_eq!(handler.engine.wal().next_sequence(), seq_before);

        // The error names the failing op and its own error code.
        let error = response.error.unwrap();
        assert_eq!(error.code, ErrorCode::BadRequest);
        assert!(error.message.contains("op 1"), "{}", error.message);
        assert!(
            error.message.contains("INSTANCE_NOT_FOUND"),
            "{}",
            error.message
        );
        assert_eq!(error.details["failed_op_index"], 1);
        assert_eq!(error.details["failed_op_code"], "INSTANCE_NOT_FOUND");
    }

    #[test]
    fn test_batch_atomic_invalid_transition_after_valid_ops_applies_nothing() {
        // The failure depends on the effect of earlier ops in the same batch:
        // x-1 goes a -> b -> c, then a third NEXT from c has no transition.
        let (_dir, handler, mut session) = test_handler();
        setup_atomic_batch_fixture(&handler, &mut session);
        let seq_before = handler.engine.wal().next_sequence();

        let batch_request = Request::new("1", Operation::Batch).with_params(json!({
            "mode": "atomic",
            "ops": [
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT"}},
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT"}},
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT"}}
            ]
        }));
        let response = handler.handle(&mut session, &batch_request);
        let error = response.error.expect("atomic batch must fail");
        assert_eq!(error.details["failed_op_index"], 2);
        assert_eq!(error.details["failed_op_code"], "INVALID_TRANSITION");

        assert_eq!(instance_state(&handler, &mut session, "x-1"), "a");
        assert_eq!(handler.engine.wal().next_sequence(), seq_before);
    }

    #[test]
    fn test_batch_atomic_all_succeed_applies_in_order() {
        let (_dir, handler, mut session) = test_handler();
        setup_atomic_batch_fixture(&handler, &mut session);

        let batch_request = Request::new("1", Operation::Batch).with_params(json!({
            "mode": "atomic",
            "ops": [
                {"op": "CREATE_INSTANCE", "params": {"instance_id": "x-3", "machine": "flow", "version": 1, "initial_ctx": {}}},
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-3", "event": "NEXT", "payload": {"k": 1}}},
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT"}},
                {"op": "DELETE_INSTANCE", "params": {"instance_id": "x-2"}}
            ]
        }));
        let response = handler.handle(&mut session, &batch_request);
        assert!(response.is_ok(), "{:?}", response.error);
        let result = response.result.unwrap();
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 4);
        assert!(results.iter().all(|r| r["status"] == "ok"));
        assert_eq!(results[0]["result"]["instance_id"], "x-3");
        assert_eq!(results[1]["result"]["to_state"], "b");
        assert_eq!(results[1]["result"]["ctx"]["k"], 1);
        assert_eq!(results[3]["result"]["deleted"], true);

        assert_eq!(instance_state(&handler, &mut session, "x-3"), "b");
        assert_eq!(instance_state(&handler, &mut session, "x-1"), "b");
        let get_deleted = Request::new("g", Operation::GetInstance).with_params(json!({
            "instance_id": "x-2"
        }));
        assert!(handler.handle(&mut session, &get_deleted).is_error());
    }

    #[test]
    fn test_batch_atomic_rejects_non_write_ops_before_applying() {
        let (_dir, handler, mut session) = test_handler();
        setup_atomic_batch_fixture(&handler, &mut session);

        let batch_request = Request::new("1", Operation::Batch).with_params(json!({
            "mode": "atomic",
            "ops": [
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT"}},
                {"op": "GET_INSTANCE", "params": {"instance_id": "x-1"}}
            ]
        }));
        let response = handler.handle(&mut session, &batch_request);
        let error = response
            .error
            .expect("read op must be rejected in atomic mode");
        assert_eq!(error.code, ErrorCode::BadRequest);
        assert_eq!(instance_state(&handler, &mut session, "x-1"), "a");
    }

    #[test]
    fn test_batch_atomic_rejects_offset_expectation_after_change() {
        let (_dir, handler, mut session) = test_handler();
        setup_atomic_batch_fixture(&handler, &mut session);
        let offset = handler.engine.get_instance("x-1").unwrap().last_wal_offset;

        let batch_request = Request::new("1", Operation::Batch).with_params(json!({
            "mode": "atomic",
            "ops": [
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT"}},
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT", "expected_wal_offset": offset}}
            ]
        }));
        let response = handler.handle(&mut session, &batch_request);
        let error = response.error.expect("offset expectation must be rejected");
        assert_eq!(error.code, ErrorCode::BadRequest);
        assert_eq!(error.details["failed_op_index"], 1);
        assert_eq!(error.details["failed_op_code"], "CONFLICT");
        assert_eq!(error.details["committed_ops"], 0);
        assert!(
            error.message.contains("WAL offset conflict"),
            "{}",
            error.message
        );
        assert_eq!(instance_state(&handler, &mut session, "x-1"), "a");
    }

    #[test]
    fn test_atomic_batch_idempotent_replay_does_not_block_expected_wal_offset() {
        let (_dir, handler, mut session) = test_handler();
        setup_atomic_batch_fixture(&handler, &mut session);
        handler
            .engine
            .apply_event("x-1", "NEXT", json!({}), None, None, None, Some("k1"))
            .unwrap();
        let offset = handler.engine.get_instance("x-1").unwrap().last_wal_offset;

        let batch_request = Request::new("1", Operation::Batch).with_params(json!({
            "mode": "atomic",
            "ops": [
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT", "payload": {}, "idempotency_key": "k1"}},
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT", "expected_wal_offset": offset}}
            ]
        }));
        let response = handler.handle(&mut session, &batch_request);
        assert!(
            response.error.is_none(),
            "unexpected error: {:?}",
            response.error
        );
        let result = response.result.unwrap();
        let results = result["results"].as_array().unwrap();
        assert_eq!(results[0]["result"]["applied"], false);
        assert_eq!(results[1]["result"]["applied"], true);
        assert_eq!(results[1]["result"]["to_state"], "c");
        assert_eq!(instance_state(&handler, &mut session, "x-1"), "c");
    }

    #[test]
    fn test_batch_best_effort_still_applies_around_failures() {
        let (_dir, handler, mut session) = test_handler();
        setup_atomic_batch_fixture(&handler, &mut session);

        let batch_request = Request::new("1", Operation::Batch).with_params(json!({
            "mode": "best_effort",
            "ops": [
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-1", "event": "NEXT"}},
                {"op": "APPLY_EVENT", "params": {"instance_id": "missing", "event": "NEXT"}},
                {"op": "APPLY_EVENT", "params": {"instance_id": "x-2", "event": "NEXT"}}
            ]
        }));
        let response = handler.handle(&mut session, &batch_request);
        let result = response.result.unwrap();
        let results = result["results"].as_array().unwrap();
        assert_eq!(results[0]["status"], "ok");
        assert_eq!(results[1]["status"], "error");
        assert_eq!(results[2]["status"], "ok");
        assert_eq!(instance_state(&handler, &mut session, "x-1"), "b");
        assert_eq!(instance_state(&handler, &mut session, "x-2"), "b");
    }

    #[test]
    fn test_batch_exceeds_limit() {
        let (_dir, handler, mut session) = test_handler();

        // Create 101 ops (exceeds default limit of 100)
        let ops: Vec<_> = (0..101)
            .map(|_| json!({"op": "PING", "params": {}}))
            .collect();

        let batch_request = Request::new("1", Operation::Batch).with_params(json!({
            "mode": "best_effort",
            "ops": ops
        }));
        let response = handler.handle(&mut session, &batch_request);

        assert!(response.is_error());
    }

    #[test]
    fn test_snapshot_instance() {
        let (_dir, handler, mut session) = test_handler();

        // Setup
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "snap",
            "version": 1,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-snap",
            "machine": "snap",
            "version": 1
        }));
        handler.handle(&mut session, &create_request);

        let request = Request::new("3", Operation::SnapshotInstance).with_params(json!({
            "instance_id": "i-snap"
        }));
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert!(result["snapshot_id"].as_str().unwrap().starts_with("snap-"));
    }

    #[test]
    fn test_wal_read() {
        let (_dir, handler, mut session) = test_handler();

        // Setup: create some WAL entries
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "wal_test",
            "version": 1,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        let request = Request::new("2", Operation::WalRead).with_params(json!({
            "from_offset": 0,
            "limit": 10
        }));
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert!(result["records"].as_array().is_some());
    }

    #[test]
    fn test_wal_stats() {
        let (_dir, handler, mut session) = test_handler();

        // Setup: create some WAL entries
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "stats_test",
            "version": 1,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        let request = Request::new("2", Operation::WalStats);
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert!(result["entry_count"].as_u64().unwrap() >= 1);
        assert!(result["segment_count"].as_u64().is_some());
        assert!(result["total_size_bytes"].as_u64().is_some());
        assert!(result["io_stats"]["writes"].as_u64().is_some());
        assert!(result["io_stats"]["fsyncs"].as_u64().is_some());
    }

    #[test]
    fn test_watch_and_unwatch() {
        let (_dir, handler, mut session) = test_handler_with_broadcaster();

        // Setup
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "watch_test",
            "version": 1,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-watch",
            "machine": "watch_test",
            "version": 1
        }));
        handler.handle(&mut session, &create_request);

        // Watch
        let watch_request = Request::new("3", Operation::WatchInstance).with_params(json!({
            "instance_id": "i-watch"
        }));
        let response = handler.handle(&mut session, &watch_request);
        assert!(response.is_ok());
        let result = response.result.unwrap();
        let subscription_id = result["subscription_id"].as_str().unwrap().to_string();
        assert_eq!(result["instance_id"], "i-watch");
        assert_eq!(result["current_state"], "init");

        // Unwatch
        let unwatch_request = Request::new("4", Operation::Unwatch).with_params(json!({
            "subscription_id": subscription_id
        }));
        let response = handler.handle(&mut session, &unwatch_request);
        assert!(response.is_ok());
        assert_eq!(response.result.unwrap()["removed"], true);
    }

    #[test]
    fn test_watch_all() {
        let (_dir, handler, mut session) = test_handler_with_broadcaster();

        // Watch all
        let watch_request = Request::new("1", Operation::WatchAll).with_params(json!({
            "machines": ["order"],
            "to_states": ["shipped"]
        }));
        let response = handler.handle(&mut session, &watch_request);
        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert!(result["subscription_id"]
            .as_str()
            .unwrap()
            .starts_with("sub-"));
        assert!(result["wal_offset"].as_u64().is_some());
    }

    #[test]
    fn test_watch_without_broadcaster_fails() {
        let (_dir, handler, mut session) = test_handler();

        // Setup
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "test",
            "version": 1,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-test",
            "machine": "test",
            "version": 1
        }));
        handler.handle(&mut session, &create_request);

        // Watch should fail without broadcaster
        let watch_request = Request::new("3", Operation::WatchInstance).with_params(json!({
            "instance_id": "i-test"
        }));
        let response = handler.handle(&mut session, &watch_request);
        assert!(response.is_error());
    }

    #[test]
    fn test_apply_event_with_expected_state() {
        let (_dir, handler, mut session) = test_handler();

        // Setup
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created", "paid", "shipped"],
                "initial": "created",
                "transitions": [
                    {"from": "created", "event": "PAY", "to": "paid"},
                    {"from": "paid", "event": "SHIP", "to": "shipped"}
                ]
            }
        }));
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-expected",
            "machine": "order",
            "version": 1
        }));
        handler.handle(&mut session, &create_request);

        // Apply with correct expected_state
        let apply_request = Request::new("3", Operation::ApplyEvent).with_params(json!({
            "instance_id": "i-expected",
            "event": "PAY",
            "expected_state": "created"
        }));
        let response = handler.handle(&mut session, &apply_request);
        assert!(response.is_ok());

        // Apply with wrong expected_state (should fail)
        let apply_request = Request::new("4", Operation::ApplyEvent).with_params(json!({
            "instance_id": "i-expected",
            "event": "SHIP",
            "expected_state": "created"  // wrong, it's "paid" now
        }));
        let response = handler.handle(&mut session, &apply_request);
        assert!(response.is_error());
    }

    #[test]
    fn test_apply_event_strict_guard_missing_field_is_guard_unknown() {
        let (_dir, handler, mut session) = test_handler();

        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "gate",
            "version": 1,
            "definition": {
                "states": ["open", "done"],
                "initial": "open",
                "strict_guards": true,
                "transitions": [
                    {"from": "open", "event": "CLOSE", "to": "done", "guard": "!ctx.blocked"}
                ]
            }
        }));
        assert!(handler.handle(&mut session, &put_request).is_ok());

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "g-1",
            "machine": "gate",
            "version": 1
        }));
        assert!(handler.handle(&mut session, &create_request).is_ok());

        let apply_request = Request::new("3", Operation::ApplyEvent).with_params(json!({
            "instance_id": "g-1",
            "event": "CLOSE"
        }));
        let response = handler.handle(&mut session, &apply_request);
        let error = response
            .error
            .expect("strict guard must reject a missing field");
        assert_eq!(error.code, ErrorCode::GuardUnknown);
        assert!(error.message.contains("ctx.blocked"));

        let get_request = Request::new("4", Operation::GetInstance).with_params(json!({
            "instance_id": "g-1"
        }));
        let response = handler.handle(&mut session, &get_request);
        assert_eq!(response.result.unwrap()["state"], "open");
    }

    #[test]
    fn test_max_machine_versions_limit() {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let engine = Arc::new(StateMachineEngine::new(config).unwrap());
        let handler = CommandHandler::new(engine).with_max_machine_versions(2);
        let mut session = Session::new(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12345),
            false,
        );

        // Create version 1
        let request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "limited",
            "version": 1,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_ok());

        // Create version 2
        let request = Request::new("2", Operation::PutMachine).with_params(json!({
            "machine": "limited",
            "version": 2,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_ok());

        // Create version 3 should fail (limit is 2)
        let request = Request::new("3", Operation::PutMachine).with_params(json!({
            "machine": "limited",
            "version": 3,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_error());

        // But re-submitting existing version 1 with same definition should work (idempotent)
        let request = Request::new("4", Operation::PutMachine).with_params(json!({
            "machine": "limited",
            "version": 1,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_ok());
        // Check that created=false (idempotent)
        let result = response.result.unwrap();
        assert_eq!(result["created"], false);
    }

    #[test]
    fn test_invalid_transition() {
        let (_dir, handler, mut session) = test_handler();

        // Setup
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created", "paid"],
                "initial": "created",
                "transitions": [{"from": "created", "event": "PAY", "to": "paid"}]
            }
        }));
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-invalid",
            "machine": "order",
            "version": 1
        }));
        handler.handle(&mut session, &create_request);

        // Apply invalid event
        let apply_request = Request::new("3", Operation::ApplyEvent).with_params(json!({
            "instance_id": "i-invalid",
            "event": "SHIP"  // not valid from "created" state
        }));
        let response = handler.handle(&mut session, &apply_request);
        assert!(response.is_error());
    }

    #[test]
    fn test_hello_unsupported_protocol_version() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::Hello).with_params(json!({
            "protocol_version": 999,
            "client_name": "test",
            "wire_modes": ["binary_json"],
            "features": []
        }));
        let response = handler.handle(&mut session, &request);

        assert!(response.is_error());
    }

    #[test]
    fn test_hello_jsonl_wire_mode() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::Hello).with_params(json!({
            "protocol_version": 1,
            "client_name": "test",
            "wire_modes": ["jsonl"],
            "features": []
        }));
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["wire_mode"], "jsonl");
    }

    #[test]
    fn test_create_instance_with_initial_ctx() {
        let (_dir, handler, mut session) = test_handler();

        // Setup
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created"],
                "initial": "created",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-ctx",
            "machine": "order",
            "version": 1,
            "initial_ctx": {"amount": 100, "user": "alice"}
        }));
        let response = handler.handle(&mut session, &create_request);
        assert!(response.is_ok());

        // Get and verify ctx
        let get_request = Request::new("3", Operation::GetInstance).with_params(json!({
            "instance_id": "i-ctx"
        }));
        let response = handler.handle(&mut session, &get_request);
        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["ctx"]["amount"], 100);
        assert_eq!(result["ctx"]["user"], "alice");
    }

    #[test]
    fn test_create_instance_auto_id() {
        let (_dir, handler, mut session) = test_handler();

        // Setup
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "auto",
            "version": 1,
            "definition": {
                "states": ["init"],
                "initial": "init",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        // Create without instance_id
        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "machine": "auto",
            "version": 1
        }));
        let response = handler.handle(&mut session, &create_request);
        assert!(response.is_ok());

        let result = response.result.unwrap();
        let instance_id = result["instance_id"].as_str().unwrap();
        assert!(!instance_id.is_empty());
    }

    // =========================================================================
    // Null params tests (client sends no params field)
    // =========================================================================

    #[test]
    fn test_list_instances_null_params() {
        let (_dir, handler, mut session) = test_handler();

        // Setup: put machine and create an instance
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created"],
                "initial": "created",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-null-test",
            "machine": "order",
            "version": 1
        }));
        handler.handle(&mut session, &create_request);

        // Send LIST_INSTANCES with null params (simulates missing params field on the wire)
        let mut request = Request::new("3", Operation::ListInstances);
        request.params = Value::Null;
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["instances"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_watch_all_null_params() {
        let (_dir, handler, mut session) = test_handler_with_broadcaster();

        // Send WATCH_ALL with null params
        let mut request = Request::new("1", Operation::WatchAll);
        request.params = Value::Null;
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert!(result["subscription_id"].is_string());
    }

    #[test]
    fn test_list_instances_empty_object_params() {
        let (_dir, handler, mut session) = test_handler();

        // Setup
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created"],
                "initial": "created",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-empty-test",
            "machine": "order",
            "version": 1
        }));
        handler.handle(&mut session, &create_request);

        // Send LIST_INSTANCES with empty object params (should also work)
        let request = Request::new("3", Operation::ListInstances).with_params(json!({}));
        let response = handler.handle(&mut session, &request);

        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["total"], 1);
    }

    // =========================================================================
    // Flush all tests
    // =========================================================================

    #[test]
    fn test_flush_all_disabled_by_default() {
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::FlushAll);
        let response = handler.handle(&mut session, &request);

        assert!(response.is_error());
        assert!(response
            .error
            .unwrap()
            .message
            .contains("FLUSH_ALL is disabled"));
    }

    #[test]
    fn test_flush_all_enabled() {
        let (_dir, handler, mut session) = test_handler();
        let handler = handler.with_allow_flush_all(true);

        // Setup: put machine and create instances
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created"],
                "initial": "created",
                "transitions": []
            }
        }));
        handler.handle(&mut session, &put_request);

        for i in 1..=3 {
            let create_request = Request::new(format!("{}", i + 1), Operation::CreateInstance)
                .with_params(json!({
                    "instance_id": format!("flush-{}", i),
                    "machine": "order",
                    "version": 1
                }));
            handler.handle(&mut session, &create_request);
        }

        // Verify instances exist
        let list_request = Request::new("10", Operation::ListInstances);
        let response = handler.handle(&mut session, &list_request);
        assert_eq!(response.result.unwrap()["total"], 3);

        // Flush all
        let flush_request = Request::new("11", Operation::FlushAll);
        let response = handler.handle(&mut session, &flush_request);
        assert!(response.is_ok());
        let result = response.result.unwrap();
        assert_eq!(result["flushed"], true);
        assert_eq!(result["instances_removed"], 3);
        assert_eq!(result["machines_removed"], 1);

        // Verify everything is gone
        let list_request = Request::new("12", Operation::ListInstances);
        let response = handler.handle(&mut session, &list_request);
        assert_eq!(response.result.unwrap()["total"], 0);

        let list_machines = Request::new("13", Operation::ListMachines);
        let response = handler.handle(&mut session, &list_machines);
        let result = response.result.unwrap();
        assert_eq!(result["items"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_flush_all_clears_snapshot_store_and_stays_flushed() {
        let dir = TempDir::new().unwrap();
        let wal_config = || {
            WalConfig::new(dir.path().join("wal"))
                .with_segment_size(4096)
                .with_fsync_policy(FsyncPolicy::EveryWrite)
        };
        let store = Arc::new(SnapshotStore::open(dir.path().join("snapshots")).unwrap());
        let engine = Arc::new(StateMachineEngine::new(wal_config()).unwrap());
        engine
            .put_machine(
                "order",
                1,
                &json!({"states": ["created"], "initial": "created", "transitions": []}),
            )
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();
        crate::compaction::snapshot_and_compact(
            &engine,
            &store,
            crate::compaction::SnapshotMode::Changed,
            || None,
        )
        .unwrap();
        assert_eq!(store.snapshot_count(), 1);

        let handler = CommandHandler::with_snapshot_store_and_auth(
            engine.clone(),
            store.clone(),
            &AuthConfig::default(),
        )
        .with_allow_flush_all(true);
        let mut session = test_session();
        let response = handler.handle(&mut session, &Request::new("1", Operation::FlushAll));
        assert!(response.is_ok());
        assert_eq!(store.snapshot_count(), 0);
        drop(handler);
        drop(engine);

        let store = SnapshotStore::open(dir.path().join("snapshots")).unwrap();
        let engine = StateMachineEngine::new_with_recovery(
            wal_config(),
            store.load_recovery_state().unwrap(),
        )
        .unwrap();
        assert_eq!(engine.instance_count(), 0);
        assert!(engine.get_machine("order", 1).is_err());
    }

    /// Engine with one instance, a snapshot store and a handler over both.
    fn snapshot_fixture() -> (TempDir, Arc<SnapshotStore>, CommandHandler) {
        let dir = TempDir::new().unwrap();
        let engine = Arc::new(
            StateMachineEngine::new(
                WalConfig::new(dir.path().join("wal"))
                    .with_segment_size(4096)
                    .with_fsync_policy(FsyncPolicy::EveryWrite),
            )
            .unwrap(),
        );
        engine
            .put_machine(
                "order",
                1,
                &json!({"states": ["created"], "initial": "created", "transitions": []}),
            )
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();
        let store = Arc::new(SnapshotStore::open(dir.path().join("snapshots")).unwrap());
        let handler = CommandHandler::with_snapshot_store_and_auth(
            engine,
            store.clone(),
            &AuthConfig::default(),
        );
        (dir, store, handler)
    }

    /// SNAPSHOT_INSTANCE syncs the WAL before persisting the snapshot, so the
    /// snapshot is never durable ahead of the entries it covers.
    #[test]
    fn test_snapshot_instance_syncs_wal_first() {
        let dir = TempDir::new().unwrap();
        let engine = Arc::new(
            StateMachineEngine::new(
                WalConfig::new(dir.path().join("wal")).with_fsync_policy(FsyncPolicy::Never),
            )
            .unwrap(),
        );
        engine
            .put_machine(
                "order",
                1,
                &json!({"states": ["created"], "initial": "created", "transitions": []}),
            )
            .unwrap();
        engine
            .create_instance("i-1", "order", 1, json!({}), None)
            .unwrap();
        let store = Arc::new(SnapshotStore::open(dir.path().join("snapshots")).unwrap());
        let handler = CommandHandler::with_snapshot_store_and_auth(
            engine.clone(),
            store,
            &AuthConfig::default(),
        );
        let before = engine.wal().stats().fsyncs;
        let mut session = test_session();
        let response = handler.handle(
            &mut session,
            &Request::new("1", Operation::SnapshotInstance)
                .with_params(json!({ "instance_id": "i-1" })),
        );
        assert!(response.is_ok());
        assert!(engine.wal().stats().fsyncs > before);
    }

    /// A manual snapshot built from older state than the store already holds
    /// (it read the instance before a compaction pass wrote a newer snapshot)
    /// must not replace it: that pass may have compacted the entries between.
    #[test]
    fn test_snapshot_instance_never_replaces_newer_snapshot() {
        let (_dir, store, handler) = snapshot_fixture();
        let mut newer = handler.engine.get_instance("i-1").unwrap();
        newer.last_wal_offset += 1_000_000;
        store
            .create_snapshot(&InstanceSnapshot::from_instance(&newer, "snap-newer"))
            .unwrap();

        let mut session = test_session();
        let response = handler.handle(
            &mut session,
            &Request::new("1", Operation::SnapshotInstance)
                .with_params(json!({ "instance_id": "i-1" })),
        );
        let result = response.result.expect("snapshot must succeed");
        assert_eq!(result["snapshot_id"], "snap-newer");
        assert_eq!(result["wal_offset"], newer.last_wal_offset);
        let meta = store.get_snapshot_meta("i-1").unwrap();
        assert_eq!(meta.snapshot_id, "snap-newer");
        assert_eq!(meta.wal_offset, newer.last_wal_offset);
    }

    /// Requests waiting for the compaction gate (here COMPACT, while a pass
    /// or backup holds it) must not occupy the async workers: with every
    /// worker of the runtime in such a request, the server stopped answering
    /// anything until the pass ended.
    #[test]
    fn gated_requests_do_not_starve_the_runtime() {
        let (_dir, _store, handler) = snapshot_fixture();
        let handler = Arc::new(handler);
        let gate = Arc::new(PlMutex::new(()));
        handler.set_compaction_gate(gate.clone());
        let held = gate.lock();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        for i in 0..4 {
            let h = handler.clone();
            rt.spawn(async move {
                let mut session = test_session();
                h.handle(
                    &mut session,
                    &Request::new(i.to_string(), Operation::Compact),
                );
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        let (tx, rx) = std::sync::mpsc::channel();
        let h = handler.clone();
        rt.spawn(async move {
            let mut session = test_session();
            let _ = tx.send(
                h.handle(&mut session, &Request::new("p", Operation::Ping))
                    .is_ok(),
            );
        });
        let pinged = rx.recv_timeout(std::time::Duration::from_secs(2));
        drop(held);
        rt.shutdown_timeout(std::time::Duration::from_secs(10));
        assert_eq!(
            pinged,
            Ok(true),
            "PING got no answer while COMPACTs waited for the gate"
        );
    }

    /// SNAPSHOT_INSTANCE writes the snapshot store, so it must not run inside
    /// a compaction pass (or hot-backup staging): it waits for the gate.
    #[test]
    fn test_snapshot_instance_waits_for_compaction_gate() {
        let (_dir, store, handler) = snapshot_fixture();
        let gate = Arc::new(PlMutex::new(()));
        handler.set_compaction_gate(gate.clone());

        let held = gate.lock();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut session = test_session();
                let response = handler.handle(
                    &mut session,
                    &Request::new("1", Operation::SnapshotInstance)
                        .with_params(json!({ "instance_id": "i-1" })),
                );
                tx.send(response.is_ok()).unwrap();
            });
            assert!(
                rx.recv_timeout(std::time::Duration::from_millis(300))
                    .is_err(),
                "SNAPSHOT_INSTANCE ran while the compaction gate was held"
            );
            assert_eq!(store.snapshot_count(), 0);
            drop(held);
            assert!(rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("SNAPSHOT_INSTANCE never finished after the gate was released"));
        });
        assert_eq!(store.snapshot_count(), 1);
    }

    #[test]
    fn test_strict_guards_survive_compaction_and_restart() {
        let dir = TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        let snap_dir = dir.path().join("snapshots");
        let wal_config = || {
            WalConfig::new(&wal_dir)
                .with_segment_size(4096)
                .with_fsync_policy(FsyncPolicy::EveryWrite)
        };
        let store = Arc::new(SnapshotStore::open(&snap_dir).unwrap());
        let engine = Arc::new(StateMachineEngine::new(wal_config()).unwrap());
        engine
            .put_machine(
                "gate",
                1,
                &json!({
                    "states": ["open", "done"],
                    "initial": "open",
                    "strict_guards": true,
                    "transitions": [
                        {"from": "open", "event": "CLOSE", "to": "done", "guard": "!ctx.blocked"}
                    ]
                }),
            )
            .unwrap();
        engine
            .create_instance("g-1", "gate", 1, json!({}), None)
            .unwrap();
        let pass = crate::compaction::snapshot_and_compact(
            &engine,
            &store,
            crate::compaction::SnapshotMode::Changed,
            || None,
        )
        .unwrap();
        assert_eq!(pass.snapshots_created, 1);
        drop(engine);

        // Clear the WAL directory to simulate segment deletion after compaction,
        // so recovery must come solely from machines.json and snapshots on disk.
        std::fs::remove_dir_all(&wal_dir).unwrap();
        std::fs::create_dir_all(&wal_dir).unwrap();

        let store = SnapshotStore::open(&snap_dir).unwrap();
        let recovery = store.load_recovery_state().unwrap();
        let engine =
            Arc::new(StateMachineEngine::new_with_recovery(wal_config(), recovery).unwrap());
        assert!(engine.get_machine("gate", 1).unwrap().strict_guards());

        let handler = CommandHandler::new(engine);
        let mut session = test_session();
        let response = handler.handle(
            &mut session,
            &Request::new("1", Operation::ApplyEvent).with_params(json!({
                "instance_id": "g-1",
                "event": "CLOSE"
            })),
        );
        let error = response
            .error
            .expect("strict guard must reject missing field after compaction");
        assert_eq!(error.code, ErrorCode::GuardUnknown);
        assert!(error.message.contains("ctx.blocked"), "{}", error.message);
    }

    #[test]
    fn test_flush_all_then_recreate() {
        let (_dir, handler, mut session) = test_handler();
        let handler = handler.with_allow_flush_all(true);

        // Setup
        let put_request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created", "paid"],
                "initial": "created",
                "transitions": [{"from": "created", "event": "PAY", "to": "paid"}]
            }
        }));
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("2", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-flush-recreate",
            "machine": "order",
            "version": 1
        }));
        handler.handle(&mut session, &create_request);

        // Flush
        let flush_request = Request::new("3", Operation::FlushAll);
        handler.handle(&mut session, &flush_request);

        // Re-register machine and create new instance with same ID
        handler.handle(&mut session, &put_request);

        let create_request = Request::new("5", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-flush-recreate",
            "machine": "order",
            "version": 1
        }));
        let response = handler.handle(&mut session, &create_request);
        assert!(response.is_ok());

        // Apply event to verify it works
        let apply_request = Request::new("6", Operation::ApplyEvent).with_params(json!({
            "instance_id": "i-flush-recreate",
            "event": "PAY"
        }));
        let response = handler.handle(&mut session, &apply_request);
        assert!(response.is_ok());
        assert_eq!(response.result.unwrap()["to_state"], "paid");
    }

    fn test_handler_read_only() -> (TempDir, CommandHandler, Session) {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path())
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let engine = Arc::new(StateMachineEngine::new(config).unwrap());
        let handler = CommandHandler::new(engine)
            .with_read_only(true)
            .with_allow_flush_all(true);
        let session = Session::new(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12345),
            false,
        );
        (dir, handler, session)
    }

    #[test]
    fn test_read_only_rejects_put_machine() {
        let (_dir, handler, mut session) = test_handler_read_only();

        let request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created"],
                "initial": "created",
                "transitions": []
            }
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_error());
        assert_eq!(response.error.unwrap().code, ErrorCode::ReadOnlyMode);
    }

    #[test]
    fn test_read_only_rejects_create_instance() {
        let (_dir, handler, mut session) = test_handler_read_only();

        let request = Request::new("1", Operation::CreateInstance).with_params(json!({
            "instance_id": "i-1",
            "machine": "order",
            "version": 1
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_error());
        assert_eq!(response.error.unwrap().code, ErrorCode::ReadOnlyMode);
    }

    #[test]
    fn test_read_only_rejects_apply_event() {
        let (_dir, handler, mut session) = test_handler_read_only();

        let request = Request::new("1", Operation::ApplyEvent).with_params(json!({
            "instance_id": "i-1",
            "event": "PAY"
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_error());
        assert_eq!(response.error.unwrap().code, ErrorCode::ReadOnlyMode);
    }

    #[test]
    fn test_read_only_rejects_delete_instance() {
        let (_dir, handler, mut session) = test_handler_read_only();

        let request = Request::new("1", Operation::DeleteInstance).with_params(json!({
            "instance_id": "i-1"
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_error());
        assert_eq!(response.error.unwrap().code, ErrorCode::ReadOnlyMode);
    }

    #[test]
    fn test_read_only_rejects_batch() {
        let (_dir, handler, mut session) = test_handler_read_only();

        let request = Request::new("1", Operation::Batch).with_params(json!({
            "ops": [{"op": "PING", "params": {}}]
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_error());
        assert_eq!(response.error.unwrap().code, ErrorCode::ReadOnlyMode);
    }

    #[test]
    fn test_read_only_rejects_flush_all() {
        let (_dir, handler, mut session) = test_handler_read_only();

        let request = Request::new("1", Operation::FlushAll);
        let response = handler.handle(&mut session, &request);
        assert!(response.is_error());
        assert_eq!(response.error.unwrap().code, ErrorCode::ReadOnlyMode);
    }

    #[test]
    fn test_read_only_rejects_compact() {
        let (_dir, handler, mut session) = test_handler_read_only();

        let request = Request::new("1", Operation::Compact).with_params(json!({}));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_error());
        assert_eq!(response.error.unwrap().code, ErrorCode::ReadOnlyMode);
    }

    /// A replica's instance offsets are the primary's, not its local WAL's, so a
    /// snapshot persisted there would mislead recovery after promotion.
    #[test]
    fn test_read_only_rejects_snapshot_instance() {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path().join("wal"))
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::EveryWrite);
        let engine = Arc::new(StateMachineEngine::new(config).unwrap());
        engine
            .put_machine(
                "m",
                1,
                &json!({"states": ["a"], "initial": "a", "transitions": []}),
            )
            .unwrap();
        engine
            .create_instance("i-1", "m", 1, json!({}), None)
            .unwrap();

        let snapshot_dir = dir.path().join("snapshots");
        let store = Arc::new(SnapshotStore::open(&snapshot_dir).unwrap());
        let handler = CommandHandler::with_snapshot_store_and_auth(
            engine,
            store.clone(),
            &AuthConfig::default(),
        )
        .with_read_only(true);
        let mut session = test_session();

        let request = Request::new("1", Operation::SnapshotInstance)
            .with_params(json!({"instance_id": "i-1"}));
        let response = handler.handle(&mut session, &request);

        assert!(response.is_error());
        assert_eq!(response.error.unwrap().code, ErrorCode::ReadOnlyMode);
        assert!(store.get_snapshot_meta("i-1").is_none());
    }

    #[test]
    fn test_read_only_allows_reads() {
        let (_dir, handler, mut session) = test_handler_read_only();

        // These should all succeed (not ReadOnlyMode)
        let ops = [
            Operation::Ping,
            Operation::Info,
            Operation::ListMachines,
            Operation::WalStats,
        ];

        for op in ops {
            let request = Request::new("1", op);
            let response = handler.handle(&mut session, &request);
            assert!(
                response.is_ok(),
                "{:?} should be allowed in read-only mode",
                op
            );
        }
    }

    #[test]
    fn test_read_only_allows_hello_and_bye() {
        let (_dir, handler, mut session) = test_handler_read_only();

        let hello = Request::new("1", Operation::Hello).with_params(json!({
            "protocol_version": 1,
            "client_name": "test",
            "wire_modes": ["binary_json"],
            "features": []
        }));
        let response = handler.handle(&mut session, &hello);
        assert!(response.is_ok());

        let bye = Request::new("2", Operation::Bye);
        let response = handler.handle(&mut session, &bye);
        assert!(response.is_ok());
    }

    #[test]
    fn test_read_only_allows_get_instance() {
        let (_dir, handler, mut session) = test_handler_read_only();

        // GetInstance should be allowed — it returns NotFound, not ReadOnlyMode
        let request = Request::new("1", Operation::GetInstance).with_params(json!({
            "instance_id": "nonexistent"
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_error());
        // Error should be NotFound, NOT ReadOnlyMode
        assert_eq!(response.error.unwrap().code, ErrorCode::InstanceNotFound);
    }

    #[test]
    fn test_read_only_allows_get_machine() {
        let (_dir, handler, mut session) = test_handler_read_only();

        let request = Request::new("1", Operation::GetMachine).with_params(json!({
            "machine": "nonexistent",
            "version": 1
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_error());
        assert_eq!(response.error.unwrap().code, ErrorCode::MachineNotFound);
    }

    #[test]
    fn test_is_write_operation_write_ops() {
        let write_ops = [
            Operation::PutMachine,
            Operation::CreateInstance,
            Operation::ApplyEvent,
            Operation::DeleteInstance,
            Operation::Batch,
            Operation::FlushAll,
            Operation::Compact,
        ];
        for op in write_ops {
            assert!(
                CommandHandler::is_write_operation(&op),
                "{:?} should be classified as a write operation",
                op
            );
        }
    }

    #[test]
    fn test_is_write_operation_read_ops() {
        let read_ops = [
            Operation::Hello,
            Operation::Auth,
            Operation::Ping,
            Operation::Bye,
            Operation::Info,
            Operation::GetMachine,
            Operation::ListMachines,
            Operation::GetInstance,
            Operation::ListInstances,
            Operation::SnapshotInstance,
            Operation::WalRead,
            Operation::WalStats,
            Operation::WatchInstance,
            Operation::WatchAll,
            Operation::Unwatch,
            Operation::Replicate,
            Operation::ReplicateAck,
        ];
        for op in read_ops {
            assert!(
                !CommandHandler::is_write_operation(&op),
                "{:?} should NOT be classified as a write operation",
                op
            );
        }
    }

    #[test]
    fn test_non_read_only_allows_writes() {
        // Verify that with read_only=false, writes succeed normally
        let (_dir, handler, mut session) = test_handler();

        let request = Request::new("1", Operation::PutMachine).with_params(json!({
            "machine": "order",
            "version": 1,
            "definition": {
                "states": ["created"],
                "initial": "created",
                "transitions": []
            }
        }));
        let response = handler.handle(&mut session, &request);
        assert!(response.is_ok());
    }

    // =========================================================================
    // REPLICATION_STATUS
    // =========================================================================

    #[test]
    fn test_replication_status_standalone() {
        let (_dir, handler, mut session) = test_handler();
        let req = Request::new("1", Operation::ReplicationStatus);
        let resp = handler.handle(&mut session, &req);
        assert!(resp.is_ok(), "standalone status should succeed");
        let result = resp.result.unwrap();
        assert_eq!(result["role"], "standalone");
    }

    #[test]
    fn test_replication_status_primary_no_replicas() {
        use crate::config::{ReplicationConfig, ReplicationRole};
        use crate::replication::ReplicationManager;

        // ReplicationManager::new spawns a tailer task so we need a runtime.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_dir, handler, mut session) = test_handler();

        rt.block_on(async {
            let config = ReplicationConfig {
                role: ReplicationRole::Primary,
                ..Default::default()
            };
            let (_tx, rx) = tokio::sync::broadcast::channel(1);
            let mgr = ReplicationManager::new(config, handler.engine.clone(), rx, None, None);
            handler.set_replication_manager(mgr);

            let req = Request::new("1", Operation::ReplicationStatus);
            let resp = handler.handle(&mut session, &req);
            assert!(resp.is_ok());
            let result = resp.result.unwrap();
            assert_eq!(result["role"], "primary");
            assert_eq!(result["mode"], "async");
            assert_eq!(result["connected_replicas"], 0);
            assert_eq!(
                result["replicas"].as_array().unwrap().len(),
                0,
                "no replicas expected"
            );
        });
    }

    #[test]
    fn test_replication_status_replica_shape() {
        use crate::config::{ReplicationConfig, ReplicationRole};
        use crate::replication::ReplicaClient;

        let (_dir, handler, mut session) = test_handler();

        // Build a ReplicaClient pointing at a bogus upstream (it never needs
        // to connect for the status path — we only read in-memory state).
        let config = ReplicationConfig {
            role: ReplicationRole::Replica,
            upstream: Some("127.0.0.1:1".to_string()),
            ..Default::default()
        };
        let client = ReplicaClient::new(
            config,
            handler.engine.clone(),
            "127.0.0.1:1".to_string(),
            None,
        )
        .unwrap();
        handler.set_replica_client(Arc::new(client));

        let req = Request::new("1", Operation::ReplicationStatus);
        let resp = handler.handle(&mut session, &req);
        assert!(resp.is_ok());
        let result = resp.result.unwrap();
        assert_eq!(result["role"], "replica");
        assert_eq!(result["upstream"], "127.0.0.1:1");
        // Fresh replica: no entries applied, no heartbeats — all zero.
        assert_eq!(result["last_applied_sequence"], 0);
        assert_eq!(result["primary_sequence"], 0);
        assert_eq!(result["lag_entries"], 0);
        assert_eq!(result["lag_seconds"].as_f64().unwrap(), 0.0);
        // Not halted: the field is present and null.
        assert!(result.get("halted").unwrap().is_null());
    }

    #[test]
    fn backup_begin_chunk_end_via_handler() {
        use rstmdb_protocol::{Operation, Request};

        let tmp = tempfile::TempDir::new().unwrap();
        let engine = std::sync::Arc::new(
            rstmdb_core::StateMachineEngine::new(
                rstmdb_wal::WalConfig::new(tmp.path().join("wal"))
                    .with_fsync_policy(rstmdb_wal::FsyncPolicy::EveryWrite),
            )
            .unwrap(),
        );
        engine
            .put_machine(
                "order",
                1,
                &serde_json::json!({
                    "states": ["created"],
                    "initial": "created",
                    "transitions": []
                }),
            )
            .unwrap();
        engine.wal().sync().unwrap();

        let handler = CommandHandler::new(engine);
        let mut session = test_session();

        // BEGIN
        let begin = handler.handle(
            &mut session,
            &Request::new("1", Operation::BackupBegin)
                .with_params(serde_json::json!({"compression": "none"})),
        );
        assert!(begin.is_ok(), "begin failed: {:?}", begin.error);
        let r = begin.result.unwrap();
        let backup_id = r["backup_id"].as_str().unwrap().to_string();
        let total: u64 = r["total_bytes"].as_u64().unwrap();
        assert!(total > 0);

        // CHUNK loop
        let mut assembled = Vec::new();
        let mut offset = 0u64;
        loop {
            let resp = handler.handle(
                &mut session,
                &Request::new("2", Operation::BackupChunk).with_params(serde_json::json!({
                    "backup_id": backup_id, "offset": offset, "len": CHUNK_SIZE
                })),
            );
            assert!(resp.is_ok());
            let body = resp.result.unwrap();
            let b64 = body["bytes"].as_str().unwrap();
            let bytes =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).unwrap();
            offset += bytes.len() as u64;
            assembled.extend_from_slice(&bytes);
            if body["eof"].as_bool().unwrap() {
                break;
            }
        }
        assert_eq!(offset, total);
        rstmdb_backup::verify_backup(std::io::Cursor::new(assembled)).unwrap();

        // END
        let end = handler.handle(
            &mut session,
            &Request::new("3", Operation::BackupEnd)
                .with_params(serde_json::json!({"backup_id": backup_id})),
        );
        assert!(end.is_ok());
    }
}
