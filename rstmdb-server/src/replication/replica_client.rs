//! Replica-side replication client.
//!
//! Connects to a primary server, receives WAL entry stream, and applies entries locally.
//! Supports optional TLS and uses exponential backoff with jitter for reconnects.

use crate::config::ReplicationConfig;
use crate::replication::protocol::ReplicationMessage;
use crate::replication::ReplicationCursor;
use crate::tls::create_replication_tls_connector;
use pin_project_lite::pin_project;
use rstmdb_core::{CoreError, StateMachineEngine};
use rstmdb_protocol::{Decoder, Encoder};
use rstmdb_wal::{WalEntry, WalOffset};
use rustls::pki_types::ServerName;
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

pin_project! {
    /// Client-side stream that can be plain TCP or TLS.
    #[project = ReplicaStreamProj]
    enum ReplicaStream {
        Plain { #[pin] stream: TcpStream },
        Tls { #[pin] stream: Box<TlsStream<TcpStream>> },
    }
}

impl AsyncRead for ReplicaStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.project() {
            ReplicaStreamProj::Plain { stream } => stream.poll_read(cx, buf),
            ReplicaStreamProj::Tls { stream } => stream.poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ReplicaStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.project() {
            ReplicaStreamProj::Plain { stream } => stream.poll_write(cx, buf),
            ReplicaStreamProj::Tls { stream } => stream.poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            ReplicaStreamProj::Plain { stream } => stream.poll_flush(cx),
            ReplicaStreamProj::Tls { stream } => stream.poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            ReplicaStreamProj::Plain { stream } => stream.poll_shutdown(cx),
            ReplicaStreamProj::Tls { stream } => stream.poll_shutdown(cx),
        }
    }
}

/// What [`ReplicaClient::process_replicated_entry`] did with an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryOutcome {
    /// Offset already applied in this process; ignored.
    Duplicate,
    /// Already in the local WAL past a lagging cursor; not re-applied.
    Skipped,
    /// Appended to the local WAL and applied.
    Applied,
}

/// Why [`ReplicaClient::process_replicated_entry`] did not consume an entry.
#[derive(Debug)]
enum ProcessError {
    /// Local apply failed; the entry is not held. Reconnect and retry.
    Apply(CoreError),
    /// The client is halted; replication must not continue.
    Halted(String),
}

impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProcessError::Apply(e) => write!(f, "{}", e),
            ProcessError::Halted(r) => write!(f, "replication halted: {}", r),
        }
    }
}

/// A local WAL record held past the persisted cursor, awaiting the primary's
/// resend of the same entry.
struct HeldRecord {
    sequence: u64,
    offset: u64,
    /// The record's raw WAL payload: exactly `serde_json::to_vec` of the
    /// entry as first received. Compared byte-for-byte against `to_vec` of the
    /// resent entry, which parses from the same wire bytes. Comparing parsed
    /// values instead would put the held side through one extra text
    /// round-trip. The workspace enables serde_json's `float_roundtrip`, so
    /// that round-trip is exact today, but the byte comparison does not depend
    /// on it: a parser that changed a float would otherwise halt a healthy
    /// replica.
    payload: Vec<u8>,
}

/// Replica-side client that connects to the primary and applies streamed entries.
pub struct ReplicaClient {
    config: ReplicationConfig,
    engine: Arc<StateMachineEngine>,
    upstream: String,
    auth_token: Option<String>,
    /// Pre-built TLS connector (if TLS is enabled).
    tls: Option<(TlsConnector, ServerName<'static>)>,
    /// Last local sequence successfully applied.
    last_applied_sequence: Arc<AtomicU64>,
    /// Highest **primary** WAL offset we've applied. Sent to the primary on
    /// reconnect so its catchup can filter by offset (monotonic on disk)
    /// instead of sequence (which can be non-monotonic under concurrent writes).
    last_applied_primary_offset: Arc<AtomicU64>,
    /// Current primary sequence (from heartbeats).
    primary_sequence: Arc<AtomicU64>,
    /// Timestamp (Unix ms) of the last entry we applied (from the primary).
    last_applied_ts_ms: Arc<AtomicU64>,
    /// Timestamp (Unix ms) of the primary's most recent write (from heartbeats).
    primary_latest_write_ts_ms: Arc<AtomicU64>,
    /// Number of consecutive failed reconnect attempts (for backoff).
    reconnect_attempts: Arc<AtomicU32>,
    /// Local WAL records `(sequence, offset)` held past the persisted cursor
    /// (a crash left the cursor behind the WAL), oldest first. The primary
    /// resends everything after the cursor's offset in offset order, so the
    /// next `pending_skip.len()` new entries are exactly these records: they
    /// are skipped, not re-applied. Counted from actual records, never from
    /// sequence arithmetic: a failed append can burn a sequence number.
    pending_skip: parking_lot::Mutex<VecDeque<HeldRecord>>,
    /// Primary offset of the last cursor stored on disk (where a crash
    /// would resume), reported to the primary in ACKs.
    persisted_primary_offset: AtomicU64,
    /// Set when replication must stop for good (see [`Self::halted`]).
    halted: parking_lot::Mutex<Option<String>>,
    /// Receives the halt reason so `/health` and metrics can report it.
    metrics: Option<Arc<crate::metrics::Metrics>>,
    /// Local WAL record `(sequence, offset)` holding the entry at
    /// `last_applied_primary_offset`: the local half of the cursor.
    cursor_local_sequence: AtomicU64,
    cursor_local_offset: AtomicU64,
    /// Persist the cursor after this many applied entries...
    persist_every_entries: u64,
    /// ...or once this much time has passed since the last persist.
    persist_every: Duration,
    /// Cursor persist bookkeeping. Also held for the duration of a persist,
    /// so two stores never race on the cursor's fixed temp file.
    persist_state: parking_lot::Mutex<PersistState>,
}

struct PersistState {
    /// Entries consumed (applied or skipped) since the last persist.
    unpersisted: u64,
    /// When the cursor was last persisted (or a persist last attempted).
    last: Instant,
}

/// Default cursor persist cadence: every 1000 entries or once per second.
const DEFAULT_PERSIST_EVERY_ENTRIES: u64 = 1000;
const DEFAULT_PERSIST_EVERY: Duration = Duration::from_secs(1);

impl ReplicaClient {
    /// Creates a new replica client.
    pub fn new(
        config: ReplicationConfig,
        engine: Arc<StateMachineEngine>,
        upstream: String,
        auth_token: Option<String>,
    ) -> Result<Self, String> {
        let last_seq = engine.wal().next_sequence().saturating_sub(1);
        let (resume, halted) = match initial_position(&engine) {
            Ok(resume) => (resume, None),
            Err(reason) => {
                tracing::error!("Replication halted: {}", reason);
                (Resume::default(), Some(reason))
            }
        };

        // Derive the server host for SNI from `upstream` (strip port).
        let server_host = upstream
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(upstream.as_str());

        let tls = if config.tls_enabled {
            let connector = create_replication_tls_connector(&config, server_host)
                .map_err(|e| format!("failed to build replication TLS connector: {}", e))?;
            Some(connector)
        } else {
            None
        };

        Ok(Self {
            config,
            engine,
            upstream,
            auth_token,
            tls,
            last_applied_sequence: Arc::new(AtomicU64::new(last_seq)),
            last_applied_primary_offset: Arc::new(AtomicU64::new(resume.primary_offset)),
            primary_sequence: Arc::new(AtomicU64::new(0)),
            last_applied_ts_ms: Arc::new(AtomicU64::new(0)),
            primary_latest_write_ts_ms: Arc::new(AtomicU64::new(0)),
            reconnect_attempts: Arc::new(AtomicU32::new(0)),
            pending_skip: parking_lot::Mutex::new(resume.skip),
            persisted_primary_offset: AtomicU64::new(resume.primary_offset),
            halted: parking_lot::Mutex::new(halted),
            metrics: None,
            cursor_local_sequence: AtomicU64::new(resume.local_sequence),
            cursor_local_offset: AtomicU64::new(resume.local_offset),
            persist_every_entries: DEFAULT_PERSIST_EVERY_ENTRIES,
            persist_every: DEFAULT_PERSIST_EVERY,
            persist_state: parking_lot::Mutex::new(PersistState {
                unpersisted: 0,
                last: Instant::now(),
            }),
        })
    }

    /// Attaches a metrics handle that is told when replication halts.
    pub fn with_metrics(mut self, metrics: Arc<crate::metrics::Metrics>) -> Self {
        // A client can start halted (bad cursor); report that too.
        if let Some(reason) = self.halted() {
            metrics.set_replication_error(Some(reason));
        }
        self.metrics = Some(metrics);
        self
    }

    /// Sets the cursor persist cadence: after `every_entries` consumed entries
    /// or once `every` has elapsed since the last persist, whichever is first.
    /// The cursor is also persisted when a connection ends and on shutdown.
    pub fn with_cursor_persist(mut self, every_entries: u64, every: Duration) -> Self {
        self.persist_every_entries = every_entries.max(1);
        self.persist_every = every;
        self
    }

    /// Runs the replication client loop with automatic reconnection.
    pub async fn run(&self, mut shutdown: tokio::sync::broadcast::Receiver<()>) {
        loop {
            if let Some(reason) = self.halted() {
                tracing::error!(
                    "Replication halted, not reconnecting until restart: {}",
                    reason
                );
                let _ = shutdown.recv().await;
                self.persist_cursor();
                tracing::info!("Replica client shutting down");
                return;
            }
            tokio::select! {
                _ = self.connect_and_stream() => {
                    self.persist_cursor();
                    if self.halted().is_some() {
                        continue;
                    }
                    let attempts = self.reconnect_attempts.fetch_add(1, Ordering::AcqRel) + 1;
                    let delay = backoff_with_jitter(
                        self.config.reconnect_delay(),
                        self.config.reconnect_max_delay(),
                        attempts,
                    );
                    tracing::warn!(
                        "Replication connection lost (attempt #{}), reconnecting in {:?}",
                        attempts, delay
                    );
                    tokio::time::sleep(delay).await;
                }
                _ = shutdown.recv() => {
                    // The stream future is dropped at an await point, never
                    // mid-apply, so the position atomics are consistent here.
                    self.persist_cursor();
                    tracing::info!("Replica client shutting down");
                    return;
                }
            }
        }
    }

    /// Connects to the primary and streams entries.
    async fn connect_and_stream(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        tracing::info!("Connecting to primary at {}", self.upstream);

        let tcp = TcpStream::connect(&self.upstream).await?;
        let mut stream = if let Some((connector, server_name)) = &self.tls {
            tracing::debug!("Upgrading to TLS");
            let tls_stream = connector.connect(server_name.clone(), tcp).await?;
            ReplicaStream::Tls {
                stream: Box::new(tls_stream),
            }
        } else {
            ReplicaStream::Plain { stream: tcp }
        };
        tracing::info!("Connected to primary");

        // Send auth handshake. We send BOTH last_sequence (replica's local
        // sequence, legacy) and last_primary_offset (highest primary offset
        // we've applied). The primary prefers the offset filter.
        let last_seq = self.last_applied_sequence.load(Ordering::Acquire);
        let last_primary_offset = self.last_applied_primary_offset.load(Ordering::Acquire);
        let auth_msg = ReplicationMessage::ReplicateAuth {
            auth_token: self.auth_token.clone(),
            last_sequence: last_seq,
            last_primary_offset,
        };
        Self::send_message(&mut stream, &auth_msg).await?;

        // Read sync response
        let mut decoder = Decoder::new();
        let mut buf = [0u8; super::REPLICATION_READ_BUF_SIZE];

        let sync_resp = loop {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Err("connection closed during handshake".into());
            }
            decoder.extend(&buf[..n]);
            if let Some(payload) = decoder.decode_raw()? {
                break ReplicationMessage::from_bytes(&payload)?;
            }
        };

        match sync_resp {
            ReplicationMessage::ReplicateSyncResponse {
                ok,
                primary_sequence,
                error,
                code,
            } => {
                if !ok {
                    let halt_reason = match code.as_deref() {
                        Some(super::protocol::SYNC_CODE_OFFSET_TOO_OLD) => Some(format!(
                            "{}: {}; the replica is behind the primary's compacted WAL \
                             history and must be rebuilt by restoring a recent primary \
                             backup (snapshots + WAL) into its data dir",
                            super::protocol::SYNC_CODE_OFFSET_TOO_OLD,
                            error.as_deref().unwrap_or_default()
                        )),
                        Some(super::protocol::SYNC_CODE_CURSOR_AHEAD_OF_PRIMARY) => Some(format!(
                            "{}: {}; verify this replica follows the right primary, then \
                             delete wal/replication_cursor.json in its data dir and restart it",
                            super::protocol::SYNC_CODE_CURSOR_AHEAD_OF_PRIMARY,
                            error.as_deref().unwrap_or_default()
                        )),
                        _ => None,
                    };
                    if let Some(reason) = halt_reason {
                        // Record the primary's position first so lag and
                        // REPLICATION_STATUS do not report a halted replica
                        // as caught up.
                        self.primary_sequence
                            .store(primary_sequence, Ordering::Release);
                        tracing::error!("Replication halted: {}", reason);
                        self.halt(reason);
                        return Ok(());
                    }
                    return Err(format!(
                        "primary rejected connection: {}",
                        error.unwrap_or_default()
                    )
                    .into());
                }
                self.primary_sequence
                    .store(primary_sequence, Ordering::Release);
                tracing::info!(
                    "Handshake complete: primary_sequence={}, our_last_sequence={}",
                    primary_sequence,
                    last_seq
                );
                // Successful handshake — reset backoff counter
                self.reconnect_attempts.store(0, Ordering::Release);
            }
            _ => return Err("unexpected handshake response".into()),
        }

        // Persisted cursor offset last reported to the primary.
        let mut reported_persisted = 0u64;

        // Stream entries
        loop {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Err("connection closed by primary".into());
            }
            tracing::debug!("Received {} bytes from primary", n);
            decoder.extend(&buf[..n]);

            while let Some(payload) = decoder.decode_raw()? {
                let msg = ReplicationMessage::from_bytes(&payload)?;
                match msg {
                    ReplicationMessage::ReplicateEntry {
                        sequence,
                        offset,
                        entry,
                        timestamp_ms,
                    } => {
                        match self.process_replicated_entry(offset, entry, timestamp_ms) {
                            Ok(outcome) => {
                                if outcome == EntryOutcome::Applied {
                                    tracing::info!(
                                        "Applied replicated entry: primary_seq={}, primary_offset={}",
                                        sequence,
                                        offset
                                    );
                                }
                                // ACK every outcome: a duplicate or skipped
                                // entry is already held locally, and the
                                // primary's sync barrier (if any) must resolve.
                                let persisted = self.persisted_primary_offset();
                                let ack = ReplicationMessage::ReplicateAck {
                                    sequence,
                                    applied_offset: offset,
                                    persisted_offset: Some(persisted),
                                };
                                Self::send_message(&mut stream, &ack).await?;
                                reported_persisted = persisted;
                            }
                            Err(ProcessError::Halted(reason)) => {
                                return Err(reason.into());
                            }
                            Err(ProcessError::Apply(e)) => {
                                // A failed apply means this entry is NOT durable
                                // locally. We must not skip it and carry on: the
                                // next successful apply would fetch_max our
                                // offset past the gap, so a reconnect would never
                                // re-request it — silent, permanent divergence,
                                // while the primary still counts us as a healthy
                                // replica. Instead, surface the error and tear
                                // the connection down. `run()` reconnects with
                                // backoff and catch-up resumes from our last
                                // durable offset (unchanged, since this entry
                                // never applied), giving the entry another chance
                                // if the fault was transient — and making a
                                // persistent fault loud (visible disconnect)
                                // rather than silent.
                                tracing::error!(
                                    "Failed to apply replicated entry seq={}: {} — \
                                     dropping connection to avoid silent divergence",
                                    sequence,
                                    e
                                );
                                return Err(format!(
                                    "failed to apply replicated entry seq={}: {}",
                                    sequence, e
                                )
                                .into());
                            }
                        }
                    }

                    ReplicationMessage::ReplicateHeartbeat {
                        primary_sequence,
                        timestamp_ms: _,
                        primary_latest_write_ts_ms,
                    } => {
                        tracing::debug!("Heartbeat from primary: sequence={}", primary_sequence);
                        self.primary_sequence
                            .store(primary_sequence, Ordering::Release);
                        if primary_latest_write_ts_ms > 0 {
                            self.primary_latest_write_ts_ms
                                .store(primary_latest_write_ts_ms, Ordering::Release);
                        }
                        // Let an idle replica's cursor catch up with the time
                        // cadence even when no further entries arrive, and tell
                        // the primary, which keeps history from that point.
                        self.maybe_persist_cursor();
                        let persisted = self.persisted_primary_offset();
                        if persisted > reported_persisted {
                            let ack = ReplicationMessage::ReplicateAck {
                                sequence: self.last_applied_sequence.load(Ordering::Acquire),
                                applied_offset: self.last_applied_primary_offset(),
                                persisted_offset: Some(persisted),
                            };
                            Self::send_message(&mut stream, &ack).await?;
                            reported_persisted = persisted;
                        }
                    }

                    _ => {
                        tracing::debug!("Unexpected message from primary");
                    }
                }
            }
        }
    }

    /// Bookkeeping for one streamed entry: offset dedupe, apply, and the
    /// position atomics. Network I/O (the ACK) stays with the caller, which
    /// ACKs every `Ok` outcome.
    fn process_replicated_entry(
        &self,
        offset: u64,
        entry: WalEntry,
        timestamp_ms: u64,
    ) -> Result<EntryOutcome, ProcessError> {
        if let Some(reason) = self.halted() {
            return Err(ProcessError::Halted(reason));
        }
        // Idempotency: if we've already applied this primary offset, skip.
        // Catch-up and live streaming can legitimately overlap (primary
        // catchup reads the whole WAL while the live tailer also fans out from
        // a stale pos.next_offset). Without this dedup, the replica's WAL
        // would double each overlapping entry.
        let already_applied = self.last_applied_primary_offset.load(Ordering::Acquire);
        if offset != 0 && offset <= already_applied {
            tracing::debug!(
                "Skipped duplicate replicated entry: primary_offset={} already_applied={}",
                offset,
                already_applied,
            );
            return Ok(EntryOutcome::Duplicate);
        }

        // Resuming from a lagging cursor: the local WAL already holds records
        // past the cursor. Every entry reaching this point is new (the dedupe
        // above passed), and the primary resends in offset order, so the next
        // entry should be the oldest held record. That 1:1 mapping breaks if
        // the WAL holds a record the primary never sent once (an orphan left
        // by a failed replay and retried), so verify the content: skip only
        // an exact match, and halt on a mismatch rather than drop or
        // duplicate an entry.
        let held = {
            let mut q = self.pending_skip.lock();
            match q.front() {
                None => None,
                Some(h) => {
                    let matches = serde_json::to_vec(&entry)
                        .map(|bytes| bytes == h.payload)
                        .unwrap_or(false);
                    if matches {
                        q.pop_front()
                    } else {
                        let reason = format!(
                            "local WAL diverges from primary: primary entry at offset {} \
                             does not match local record seq={} offset={} held past the \
                             replication cursor",
                            offset, h.sequence, h.offset
                        );
                        q.clear();
                        drop(q);
                        tracing::error!("{}; halting replication", reason);
                        self.halt(reason.clone());
                        return Err(ProcessError::Halted(reason));
                    }
                }
            }
        };
        if let Some(HeldRecord {
            sequence: local_seq,
            offset: local_offset,
            ..
        }) = held
        {
            self.cursor_local_sequence
                .store(local_seq, Ordering::Release);
            self.cursor_local_offset
                .store(local_offset, Ordering::Release);
            self.last_applied_primary_offset
                .fetch_max(offset, Ordering::Release);
            if timestamp_ms > 0 {
                self.last_applied_ts_ms
                    .store(timestamp_ms, Ordering::Release);
            }
            tracing::debug!(
                "Skipped replicated entry already in local WAL: primary_offset={}",
                offset
            );
            self.record_progress();
            return Ok(EntryOutcome::Skipped);
        }

        // Apply the entry, passing the primary's offset so the replica's
        // in-memory state reflects primary offsets.
        let (local_seq, local_offset) = self
            .engine
            .apply_replicated_entry(offset, entry)
            .map_err(ProcessError::Apply)?;
        self.last_applied_sequence
            .store(local_seq, Ordering::Release);
        self.cursor_local_sequence
            .store(local_seq, Ordering::Release);
        self.cursor_local_offset
            .store(local_offset, Ordering::Release);
        // Track highest primary offset — used on reconnect to drive
        // offset-based catchup AND for in-line dedup above.
        self.last_applied_primary_offset
            .fetch_max(offset, Ordering::Release);
        if timestamp_ms > 0 {
            self.last_applied_ts_ms
                .store(timestamp_ms, Ordering::Release);
        }
        self.record_progress();
        Ok(EntryOutcome::Applied)
    }

    /// Counts one consumed entry and persists the cursor when the cadence is
    /// due.
    fn record_progress(&self) {
        let due = {
            let mut st = self.persist_state.lock();
            st.unpersisted += 1;
            st.unpersisted >= self.persist_every_entries || st.last.elapsed() >= self.persist_every
        };
        if due {
            self.persist_cursor();
        }
    }

    /// Persists the cursor if entries are unpersisted and the time cadence
    /// is due.
    fn maybe_persist_cursor(&self) {
        let due = {
            let st = self.persist_state.lock();
            st.unpersisted > 0 && st.last.elapsed() >= self.persist_every
        };
        if due {
            self.persist_cursor();
        }
    }

    /// Writes the replica cursor: syncs the local WAL first, so the cursor
    /// never points past entries that are durable locally. Failures are
    /// logged and never stop replication (a lagging cursor is safe; the
    /// skip counter absorbs it on restart).
    fn persist_cursor(&self) {
        let mut st = self.persist_state.lock();
        let primary_offset = self.last_applied_primary_offset.load(Ordering::Acquire);
        if primary_offset == 0 {
            // No primary position yet: nothing to record.
            return;
        }
        // The local record matching `primary_offset` (while skips are pending
        // this is the last skipped record, not the WAL head).
        let local_sequence = self.cursor_local_sequence.load(Ordering::Acquire);
        let local_offset = self.cursor_local_offset.load(Ordering::Acquire);
        if local_offset == 0 {
            return;
        }
        // `last` rate-limits retries; `unpersisted` is cleared only once the
        // cursor is stored, so a failed persist is retried on the next tick.
        st.last = Instant::now();
        if let Err(e) = self.engine.wal().sync() {
            tracing::warn!("Replica cursor not persisted: WAL sync failed: {}", e);
            return;
        }
        let cursor = ReplicationCursor {
            primary_offset,
            local_sequence,
            local_offset,
        };
        match cursor.store(self.engine.wal().dir()) {
            Ok(()) => {
                st.unpersisted = 0;
                self.persisted_primary_offset
                    .fetch_max(primary_offset, Ordering::Release);
            }
            Err(e) => tracing::warn!("Failed to persist replica cursor: {}", e),
        }
    }

    /// Why replication stopped for good, if it did (local WAL diverged from
    /// the primary). A halted client applies nothing and stops reconnecting.
    pub fn halted(&self) -> Option<String> {
        self.halted.lock().clone()
    }

    /// Enters the halted state (the first reason wins).
    fn halt(&self, reason: String) {
        let mut h = self.halted.lock();
        if h.is_none() {
            if let Some(m) = &self.metrics {
                m.set_replication_error(Some(reason.clone()));
            }
            *h = Some(reason);
        }
    }

    /// Primary WAL offset of the cursor last stored on disk.
    pub fn persisted_primary_offset(&self) -> u64 {
        self.persisted_primary_offset.load(Ordering::Acquire)
    }

    /// Highest primary WAL offset this replica holds.
    pub fn last_applied_primary_offset(&self) -> u64 {
        self.last_applied_primary_offset.load(Ordering::Acquire)
    }

    /// Entries past the persisted cursor still to be skipped on resume.
    pub fn pending_skip(&self) -> u64 {
        self.pending_skip.lock().len() as u64
    }

    /// Sends a single replication message to the primary.
    async fn send_message(
        stream: &mut ReplicaStream,
        msg: &ReplicationMessage,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let bytes = serde_json::to_vec(msg)?;
        let frame = Encoder::encode_raw(&bytes);
        stream.write_all(&frame).await?;
        Ok(())
    }

    /// Returns the upstream primary address this replica is dialing.
    pub fn primary_addr(&self) -> &str {
        &self.upstream
    }

    /// Returns the last applied sequence number.
    pub fn last_applied_sequence(&self) -> u64 {
        self.last_applied_sequence.load(Ordering::Acquire)
    }

    /// Returns the current primary sequence number (from heartbeats).
    pub fn primary_sequence(&self) -> u64 {
        self.primary_sequence.load(Ordering::Acquire)
    }

    /// Returns the replication lag in entries.
    pub fn lag_entries(&self) -> u64 {
        let primary = self.primary_sequence.load(Ordering::Acquire);
        let local = self.last_applied_sequence.load(Ordering::Acquire);
        primary.saturating_sub(local)
    }

    /// Returns the replication lag in seconds, computed as the difference
    /// between the primary's most recent write timestamp (from heartbeats)
    /// and the timestamp of the last entry we applied.
    ///
    /// Returns 0 if we're fully caught up, if no heartbeat has been received
    /// yet, or if we haven't applied any entries (so no basis for comparison).
    pub fn lag_seconds(&self) -> f64 {
        let primary_ts = self.primary_latest_write_ts_ms.load(Ordering::Acquire);
        let applied_ts = self.last_applied_ts_ms.load(Ordering::Acquire);

        // No data yet to compute time-based lag
        if primary_ts == 0 || applied_ts == 0 {
            return 0.0;
        }

        // If caught up by sequence, lag is 0 regardless of timestamps
        if self.lag_entries() == 0 {
            return 0.0;
        }

        primary_ts.saturating_sub(applied_ts) as f64 / 1000.0
    }
}

/// Where a (re)started replica resumes.
#[derive(Default)]
struct Resume {
    /// Primary offset to announce; `0` selects the primary's sequence filter.
    primary_offset: u64,
    /// Local record matching `primary_offset` (0 when there is none).
    local_sequence: u64,
    local_offset: u64,
    /// Local records held past the cursor, to skip when the primary resends.
    skip: VecDeque<HeldRecord>,
}

/// Resume position from the persisted cursor.
///
/// No cursor file (a fresh replica, or the first start after an upgrade)
/// selects the sequence-filter path (`Resume::default()`). A cursor that
/// exists but cannot be trusted is an error, and the replica halts: the
/// sequence path is only approximate (local sequences can run ahead of the
/// primary's), so silently falling back to it could skip primary entries.
fn initial_position(engine: &StateMachineEngine) -> Result<Resume, String> {
    const REBUILD: &str = "rebuild this replica: stop it, empty its data dir and \
                           restore a recent primary backup (snapshots + WAL) into it";
    let wal = engine.wal();
    let cursor = match ReplicationCursor::load(wal.dir()) {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(Resume::default()),
        Err(e) => {
            return Err(format!(
                "cannot read replication cursor in {}: {}; {}",
                wal.dir().display(),
                e,
                REBUILD
            ))
        }
    };
    if cursor.primary_offset == 0 {
        // Offset 0 makes the primary filter by sequence, which already
        // excludes everything held locally: skipping on top would drop data.
        return Ok(Resume::default());
    }
    if cursor.local_offset == 0 {
        return Err(format!(
            "replication cursor has no local offset (primary_offset={}); {}",
            cursor.primary_offset, REBUILD
        ));
    }
    let records = wal
        .read_payloads_from(WalOffset::from_u64(cursor.local_offset), None)
        .map_err(|e| {
            format!(
                "cannot read the local WAL after the replication cursor: {}; {}",
                e, REBUILD
            )
        })?;
    // The cursor must name a record the WAL holds. Otherwise (e.g. a WAL
    // restored from an older backup) resuming from it would skip entries.
    match records.first() {
        Some((seq, off, _))
            if off.as_u64() == cursor.local_offset && *seq == cursor.local_sequence => {}
        _ => {
            return Err(format!(
                "replication cursor does not match the local WAL \
                 (local_sequence={}, local_offset={}); {}",
                cursor.local_sequence, cursor.local_offset, REBUILD
            ))
        }
    }
    let skip: VecDeque<HeldRecord> = records
        .into_iter()
        .filter(|(_, off, _)| off.as_u64() > cursor.local_offset)
        .map(|(seq, off, payload)| HeldRecord {
            sequence: seq,
            offset: off.as_u64(),
            payload: payload.to_vec(),
        })
        .collect();
    tracing::info!(
        "Resuming from replica cursor: primary_offset={}, local_sequence={}, \
         local_offset={}, entries to skip={}",
        cursor.primary_offset,
        cursor.local_sequence,
        cursor.local_offset,
        skip.len()
    );
    Ok(Resume {
        primary_offset: cursor.primary_offset,
        local_sequence: cursor.local_sequence,
        local_offset: cursor.local_offset,
        skip,
    })
}

/// Computes a capped exponential backoff with full jitter.
///
/// The delay doubles with each attempt up to `max`, then full jitter picks a
/// uniform random value in `[0, capped]`. This is the "full jitter" strategy
/// recommended by AWS for avoiding thundering-herd reconnects.
fn backoff_with_jitter(base: Duration, max: Duration, attempt: u32) -> Duration {
    // Cap exponent to avoid overflow on u64
    let exp = attempt.min(30);
    let factor = 1u64 << exp; // 2^exp
    let base_ms = base.as_millis() as u64;
    let max_ms = max.as_millis() as u64;

    let capped = base_ms.saturating_mul(factor).min(max_ms);

    // Full jitter using a simple hash-based PRNG seeded by current nanos.
    let jittered = if capped == 0 {
        0
    } else {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        // Splitmix64-style mixing
        let mut x = seed ^ (attempt as u64).wrapping_mul(0x9E3779B97F4A7C15);
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D049BB133111EB);
        x ^= x >> 31;
        x % (capped + 1)
    };

    Duration::from_millis(jittered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replication::ReplicationCursor;
    use rstmdb_wal::{FsyncPolicy, WalConfig, WalEntry, WalOffset};
    use serde_json::json;
    use tempfile::TempDir;

    /// Builds `n_instances + 1` real primary WAL entries (one machine plus
    /// `n_instances` creates) as `(primary_offset, entry)` pairs.
    fn primary_entries(n_instances: usize) -> (TempDir, Vec<(u64, WalEntry)>) {
        let dir = TempDir::new().unwrap();
        let cfg = WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::Never);
        let primary = StateMachineEngine::new(cfg).unwrap();
        let def = json!({
            "states": ["a", "b"],
            "initial": "a",
            "transitions": [{"from": "a", "event": "GO", "to": "b"}]
        });
        primary.put_machine("m", 1, &def).unwrap();
        for i in 0..n_instances {
            primary
                .create_instance(&format!("i-{i}"), "m", 1, json!({}), None)
                .unwrap();
        }
        let entries = primary
            .wal()
            .read_from(WalOffset::new(0, 0), None)
            .unwrap()
            .into_iter()
            .map(|(_, off, e)| (off.as_u64(), e))
            .collect();
        (dir, entries)
    }

    fn replica_engine(dir: &std::path::Path) -> Arc<StateMachineEngine> {
        let cfg = WalConfig::new(dir).with_fsync_policy(FsyncPolicy::Never);
        Arc::new(StateMachineEngine::new(cfg).unwrap())
    }

    fn client(engine: Arc<StateMachineEngine>) -> ReplicaClient {
        ReplicaClient::new(
            ReplicationConfig::default(),
            engine,
            "127.0.0.1:1".to_string(),
            None,
        )
        .unwrap()
        .with_cursor_persist(u64::MAX, Duration::from_secs(3600))
    }

    fn last_local(engine: &StateMachineEngine) -> u64 {
        engine.wal().next_sequence() - 1
    }

    #[test]
    fn cursor_never_ahead_of_durable_wal() {
        let (_p, entries) = primary_entries(5);
        let dir = TempDir::new().unwrap();
        let engine = replica_engine(dir.path());
        let c = client(engine.clone());
        let mut last_offset = 0;
        for (off, e) in entries.iter().take(4).cloned() {
            assert_eq!(
                c.process_replicated_entry(off, e, 0).unwrap(),
                EntryOutcome::Applied
            );
            last_offset = off;
        }
        let fsyncs_before = engine.wal().stats().fsyncs;
        c.persist_cursor();
        assert!(
            engine.wal().stats().fsyncs > fsyncs_before,
            "persist_cursor must sync the WAL before writing the cursor"
        );
        let cursor = ReplicationCursor::load(dir.path()).unwrap().unwrap();
        assert_eq!(cursor.local_sequence, last_local(&engine));
        assert_eq!(cursor.primary_offset, last_offset);
        let head = engine
            .wal()
            .read_from(WalOffset::new(0, 0), None)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(cursor.local_offset, head.1.as_u64());
    }

    /// A failed persist keeps the entries counted as unpersisted, so the
    /// next heartbeat retries it even on an idle replica.
    #[test]
    fn failed_cursor_persist_is_retried() {
        let (_p, entries) = primary_entries(2);
        let dir = TempDir::new().unwrap();
        let engine = replica_engine(dir.path());
        let c = client(engine).with_cursor_persist(u64::MAX, Duration::ZERO);

        // The cursor cannot be renamed into place: every persist fails.
        let path = ReplicationCursor::path(dir.path());
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("blocker"), b"x").unwrap();
        let mut last_offset = 0;
        for (off, e) in entries.iter().cloned() {
            c.process_replicated_entry(off, e, 0).unwrap();
            last_offset = off;
        }
        c.persist_cursor();
        std::fs::remove_dir_all(&path).unwrap();
        assert!(ReplicationCursor::load(dir.path()).unwrap().is_none());

        // No new entries: only a retry can write the cursor now.
        c.maybe_persist_cursor();
        let cursor = ReplicationCursor::load(dir.path()).unwrap();
        assert_eq!(cursor.map(|c| c.primary_offset), Some(last_offset));
    }

    #[test]
    fn duplicate_offset_is_not_applied() {
        let (_p, entries) = primary_entries(2);
        let dir = TempDir::new().unwrap();
        let engine = replica_engine(dir.path());
        let c = client(engine.clone());
        for (off, e) in entries.iter().cloned() {
            c.process_replicated_entry(off, e, 0).unwrap();
        }
        let (off, e) = entries[1].clone();
        assert_eq!(
            c.process_replicated_entry(off, e, 0).unwrap(),
            EntryOutcome::Duplicate
        );
        assert_eq!(last_local(&engine), 3);
    }

    /// Crash with a lagging cursor: the restarted client skips exactly the
    /// entries it already holds past the cursor, then applies the rest.
    #[test]
    fn lagging_cursor_skips_exactly_entries_already_held() {
        let (_p, entries) = primary_entries(9); // 10 entries
        let dir = TempDir::new().unwrap();
        {
            let engine = replica_engine(dir.path());
            let c = client(engine.clone());
            for (off, e) in entries.iter().take(3).cloned() {
                c.process_replicated_entry(off, e, 0).unwrap();
            }
            c.persist_cursor(); // cursor at entry 3
            for (off, e) in entries.iter().skip(3).take(4).cloned() {
                c.process_replicated_entry(off, e, 0).unwrap();
            }
            // crash: no persist; WAL holds 7 entries
        }
        let engine = replica_engine(dir.path());
        assert_eq!(last_local(&engine), 7);
        let c = client(engine.clone());
        assert_eq!(c.last_applied_primary_offset(), entries[2].0);
        // The primary resends everything after the cursor's offset.
        let outcomes: Vec<_> = entries
            .iter()
            .skip(3)
            .cloned()
            .map(|(off, e)| c.process_replicated_entry(off, e, 0).unwrap())
            .collect();
        assert_eq!(
            outcomes,
            [
                vec![EntryOutcome::Skipped; 4],
                vec![EntryOutcome::Applied; 3]
            ]
            .concat()
        );
        assert_eq!(last_local(&engine), 10);
        assert_eq!(c.last_applied_primary_offset(), entries[9].0);
        assert_eq!(engine.get_all_instances().len(), 9);
    }

    /// A persist while skips are still pending must record the local
    /// sequence that matches the consumed primary offset, not the WAL head.
    #[test]
    fn persist_mid_skip_records_matching_local_sequence() {
        let (_p, entries) = primary_entries(9);
        let dir = TempDir::new().unwrap();
        {
            let engine = replica_engine(dir.path());
            let c = client(engine.clone());
            for (off, e) in entries.iter().take(3).cloned() {
                c.process_replicated_entry(off, e, 0).unwrap();
            }
            c.persist_cursor();
            for (off, e) in entries.iter().skip(3).take(4).cloned() {
                c.process_replicated_entry(off, e, 0).unwrap();
            }
        }
        {
            let engine = replica_engine(dir.path());
            let c = client(engine.clone());
            // Consume 2 of the 4 pending skips, then persist and crash.
            for (off, e) in entries.iter().skip(3).take(2).cloned() {
                assert_eq!(
                    c.process_replicated_entry(off, e, 0).unwrap(),
                    EntryOutcome::Skipped
                );
            }
            c.persist_cursor();
            let cursor = ReplicationCursor::load(dir.path()).unwrap().unwrap();
            assert_eq!(cursor.primary_offset, entries[4].0);
            assert_eq!(cursor.local_sequence, 5);
        }
        let engine = replica_engine(dir.path());
        let c = client(engine.clone());
        for (off, e) in entries.iter().skip(5).cloned() {
            c.process_replicated_entry(off, e, 0).unwrap();
        }
        assert_eq!(last_local(&engine), 10);
        assert_eq!(engine.get_all_instances().len(), 9);
    }

    /// Asserts `c` started halted on a cursor problem, left the cursor file
    /// in place, and resumes from nowhere.
    fn assert_halted_on_cursor(c: &ReplicaClient, dir: &std::path::Path, needle: &str) {
        let reason = c.halted().expect("replica must halt on a bad cursor");
        assert!(reason.contains(needle), "reason: {reason}");
        assert!(reason.contains("rebuild"), "reason: {reason}");
        assert_eq!(c.last_applied_primary_offset(), 0);
        assert_eq!(c.pending_skip(), 0);
        assert!(ReplicationCursor::path(dir).exists(), "cursor must be kept");
    }

    /// A cursor claiming more local entries than the WAL holds (e.g. a WAL
    /// restored from an older backup) cannot be trusted, and the sequence
    /// path could skip primary entries if local sequences ran ahead: halt.
    #[test]
    fn cursor_ahead_of_wal_halts() {
        let dir = TempDir::new().unwrap();
        let engine = replica_engine(dir.path());
        ReplicationCursor {
            primary_offset: 12345,
            local_sequence: 50,
            local_offset: WalOffset::new(7, 4096).as_u64(),
        }
        .store(dir.path())
        .unwrap();
        let c = client(engine);
        assert_halted_on_cursor(&c, dir.path(), "does not match the local WAL");
    }

    /// An unreadable cursor file is not the same as a missing one: halt.
    #[test]
    fn corrupt_cursor_halts_and_reports_metrics() {
        let dir = TempDir::new().unwrap();
        let engine = replica_engine(dir.path());
        std::fs::write(ReplicationCursor::path(dir.path()), b"{\"primary_").unwrap();
        let metrics = Arc::new(crate::metrics::Metrics::new().unwrap());
        let c = client(engine).with_metrics(metrics.clone());
        assert_halted_on_cursor(&c, dir.path(), "cannot read");
        let err = metrics.check_health().unwrap_err();
        assert!(err.contains("cannot read"), "health: {err}");
    }

    /// A cursor with primary offset 0 carries no position (the primary would
    /// use the sequence filter), so it must not arm the skip counter.
    #[test]
    fn cursor_with_zero_offset_is_ignored() {
        let (_p, entries) = primary_entries(2);
        let dir = TempDir::new().unwrap();
        {
            let engine = replica_engine(dir.path());
            let c = client(engine);
            for (off, e) in entries.iter().cloned() {
                c.process_replicated_entry(off, e, 0).unwrap();
            }
        }
        ReplicationCursor {
            primary_offset: 0,
            local_sequence: 1,
            local_offset: 0,
        }
        .store(dir.path())
        .unwrap();
        let c = client(replica_engine(dir.path()));
        assert_eq!(c.last_applied_primary_offset(), 0);
        assert_eq!(c.pending_skip(), 0);
    }

    /// A cursor with a primary position but no local offset cannot locate
    /// its local record (no released version wrote such a file): halt
    /// rather than guess.
    #[test]
    fn cursor_without_local_offset_halts() {
        let (_p, entries) = primary_entries(2);
        let dir = TempDir::new().unwrap();
        {
            let engine = replica_engine(dir.path());
            let c = client(engine);
            for (off, e) in entries.iter().cloned() {
                c.process_replicated_entry(off, e, 0).unwrap();
            }
        }
        ReplicationCursor {
            primary_offset: entries[0].0,
            local_sequence: 1,
            local_offset: 0,
        }
        .store(dir.path())
        .unwrap();
        let c = client(replica_engine(dir.path()));
        assert_halted_on_cursor(&c, dir.path(), "no local offset");
    }

    /// A failed WAL append can consume a sequence number without writing a
    /// record. The skip count must be the number of records actually held
    /// past the cursor, not a sequence difference, or a primary entry that
    /// was never applied gets skipped after a crash.
    #[test]
    fn sequence_hole_in_local_wal_does_not_overcount_skips() {
        let (_p, entries) = primary_entries(9); // 10 entries
        let dir = TempDir::new().unwrap();
        {
            let engine = replica_engine(dir.path());
            let c = client(engine.clone());
            for (off, e) in entries.iter().take(3).cloned() {
                c.process_replicated_entry(off, e, 0).unwrap();
            }
            c.persist_cursor(); // cursor at entry 3 (local seq 3)

            // Burn local sequence 4: the append fails after the sequence is
            // allocated and before any record is written.
            engine
                .wal()
                .set_append_hook(Arc::new(|_| panic!("simulated failed append")));
            let burned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                engine.wal().append(&entries[3].1)
            }));
            assert!(burned.is_err());
            engine.wal().clear_append_hook();

            // Entries 4 and 5 land as local sequences 5 and 6.
            for (off, e) in entries.iter().skip(3).take(2).cloned() {
                assert_eq!(
                    c.process_replicated_entry(off, e, 0).unwrap(),
                    EntryOutcome::Applied
                );
            }
            assert_eq!(last_local(&engine), 6);
            // crash: no persist
        }
        let engine = replica_engine(dir.path());
        assert_eq!(last_local(&engine), 6, "hole survives reopen");
        let c = client(engine.clone());
        assert_eq!(c.pending_skip(), 2, "2 records held past the cursor");
        let outcomes: Vec<_> = entries
            .iter()
            .skip(3)
            .cloned()
            .map(|(off, e)| c.process_replicated_entry(off, e, 0).unwrap())
            .collect();
        assert_eq!(
            outcomes,
            [
                vec![EntryOutcome::Skipped; 2],
                vec![EntryOutcome::Applied; 5]
            ]
            .concat()
        );
        assert_eq!(c.last_applied_primary_offset(), entries[9].0);
        assert_eq!(engine.get_all_instances().len(), 9, "no entry dropped");
    }

    /// Orphan record: a replicated entry was appended but its replay failed,
    /// so the client retried it in-process and the local WAL holds it twice.
    /// After a crash the held records no longer map 1:1 onto the primary's
    /// resend. The replica must halt on the mismatch, never skip a primary
    /// entry it does not hold.
    ///
    /// Replay is lenient for every entry type, so the orphan is constructed
    /// directly: a raw WAL append with no replay leaves exactly the on-disk
    /// state of "append succeeded, replay failed".
    #[test]
    fn orphan_record_after_retry_and_crash_halts_instead_of_dropping() {
        let (_p, entries) = primary_entries(9); // 10 entries
        let dir = TempDir::new().unwrap();
        {
            let engine = replica_engine(dir.path());
            let c = client(engine.clone());
            for (off, e) in entries.iter().take(3).cloned() {
                c.process_replicated_entry(off, e, 0).unwrap();
            }
            c.persist_cursor(); // cursor at entry 3
                                // Entry 4: append succeeded, replay failed (orphan, atomics not
                                // advanced) ...
            engine.wal().append(&entries[3].1).unwrap();
            // ... so the primary resends it and the retry applies it again.
            for (off, e) in entries.iter().skip(3).take(2).cloned() {
                assert_eq!(
                    c.process_replicated_entry(off, e, 0).unwrap(),
                    EntryOutcome::Applied
                );
            }
            assert_eq!(last_local(&engine), 6); // e1 e2 e3 | e4 e4 e5
                                                // crash: no persist
        }
        let engine = replica_engine(dir.path());
        let c = client(engine.clone());
        assert_eq!(c.pending_skip(), 3);
        assert_eq!(c.halted(), None);

        let (off, e) = entries[3].clone();
        assert_eq!(
            c.process_replicated_entry(off, e, 0).unwrap(),
            EntryOutcome::Skipped
        );
        // Entry 5 meets the second copy of entry 4: divergence, not a skip.
        let (off5, e) = entries[4].clone();
        assert!(c.process_replicated_entry(off5, e, 0).is_err());
        let reason = c.halted().expect("replica must halt on divergence");
        assert!(reason.contains(&off5.to_string()), "reason: {reason}");
        assert_eq!(c.pending_skip(), 0);
        // Halted: nothing more is applied, and the position does not move.
        let before = last_local(&engine);
        for (off, e) in entries.iter().skip(5).cloned() {
            assert!(c.process_replicated_entry(off, e, 0).is_err());
        }
        assert_eq!(last_local(&engine), before);
        assert_eq!(c.last_applied_primary_offset(), entries[3].0);
    }

    /// A float that serde_json without `float_roundtrip` parsed inexactly, so
    /// it changed on every JSON text round-trip. The held record is re-read
    /// from the replica's WAL (one more round-trip than the resent entry); a
    /// replica restart with such values in flight must neither halt nor
    /// change them.
    #[test]
    fn float_that_drifted_on_reparse_does_not_halt() {
        let x = 7.296_267_179_458_751e-246_f64;
        let pdir = TempDir::new().unwrap();
        let primary = StateMachineEngine::new(
            WalConfig::new(pdir.path()).with_fsync_policy(FsyncPolicy::Never),
        )
        .unwrap();
        let def = json!({
            "states": ["a", "b"],
            "initial": "a",
            "transitions": [{"from": "a", "event": "GO", "to": "b"}]
        });
        primary.put_machine("m", 1, &def).unwrap();
        for i in 0..3 {
            primary
                .create_instance(&format!("f-{i}"), "m", 1, json!({ "x": x, "i": i }), None)
                .unwrap();
        }
        // What the replica receives: the primary's WAL entry, sent as JSON
        // text and parsed (identically on first receipt and on resend).
        let entries: Vec<(u64, WalEntry)> = primary
            .wal()
            .read_from(WalOffset::new(0, 0), None)
            .unwrap()
            .into_iter()
            .map(|(_, off, e)| {
                let wire = serde_json::to_vec(&e).unwrap();
                (off.as_u64(), serde_json::from_slice(&wire).unwrap())
            })
            .collect();
        // With `float_roundtrip`, the primary WAL and the wire keep the value
        // exact, and one more text round-trip does not change it.
        let reparsed: WalEntry =
            serde_json::from_slice(&serde_json::to_vec(&entries[1].1).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&entries[1].1).unwrap(),
            serde_json::to_value(&reparsed).unwrap(),
            "a JSON round-trip changed a float: is serde_json's float_roundtrip enabled?"
        );
        let WalEntry::CreateInstance { initial_ctx, .. } = &entries[1].1 else {
            panic!("expected CreateInstance, got {:?}", entries[1].1);
        };
        assert_eq!(initial_ctx["x"].as_f64(), Some(x));

        let dir = TempDir::new().unwrap();
        {
            let engine = replica_engine(dir.path());
            let c = client(engine);
            let (off, e) = entries[0].clone();
            c.process_replicated_entry(off, e, 0).unwrap();
            c.persist_cursor();
            for (off, e) in entries.iter().skip(1).cloned() {
                c.process_replicated_entry(off, e, 0).unwrap();
            }
            // crash: no persist
        }
        let c = client(replica_engine(dir.path()));
        assert_eq!(c.pending_skip(), 3);
        for (off, e) in entries.iter().skip(1).cloned() {
            assert_eq!(
                c.process_replicated_entry(off, e, 0).unwrap(),
                EntryOutcome::Skipped
            );
        }
        assert_eq!(c.halted(), None);
    }

    /// The skipped entry must match the held local record, not just occupy
    /// its slot in the resend order.
    #[test]
    fn skip_with_mismatched_content_halts() {
        let (_p, entries) = primary_entries(5);
        let dir = TempDir::new().unwrap();
        {
            let engine = replica_engine(dir.path());
            let c = client(engine.clone());
            for (off, e) in entries.iter().take(2).cloned() {
                c.process_replicated_entry(off, e, 0).unwrap();
            }
            c.persist_cursor();
            // The local WAL holds entry 4 where the primary will send entry 3.
            let (off, e) = entries[3].clone();
            c.process_replicated_entry(off, e, 0).unwrap();
        }
        let c = client(replica_engine(dir.path()));
        assert_eq!(c.pending_skip(), 1);
        let (off, e) = entries[2].clone();
        assert!(c.process_replicated_entry(off, e, 0).is_err());
        assert!(c.halted().is_some());
    }

    /// A halted client stops reconnecting and only waits for shutdown.
    #[tokio::test]
    async fn halted_client_does_not_reconnect() {
        let dir = TempDir::new().unwrap();
        let c = Arc::new(client(replica_engine(dir.path())));
        c.halt("test divergence".to_string());
        let (tx, rx) = tokio::sync::broadcast::channel(1);
        let runner = c.clone();
        let handle = tokio::spawn(async move { runner.run(rx).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!handle.is_finished(), "run must wait for shutdown");
        assert_eq!(c.reconnect_attempts.load(Ordering::Acquire), 0);
        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(c.halted().as_deref(), Some("test divergence"));
    }

    #[test]
    fn persist_cadence_by_entry_count() {
        let (_p, entries) = primary_entries(4);
        let dir = TempDir::new().unwrap();
        let engine = replica_engine(dir.path());
        let c = client(engine).with_cursor_persist(2, Duration::from_secs(3600));
        let mut it = entries.into_iter();
        let (off, e) = it.next().unwrap();
        c.process_replicated_entry(off, e, 0).unwrap();
        assert!(ReplicationCursor::load(dir.path()).unwrap().is_none());
        let (off2, e) = it.next().unwrap();
        c.process_replicated_entry(off2, e, 0).unwrap();
        let cursor = ReplicationCursor::load(dir.path()).unwrap().unwrap();
        assert_eq!(cursor.primary_offset, off2);
        assert_eq!(cursor.local_sequence, 2);
    }

    #[test]
    fn test_backoff_is_bounded() {
        let base = Duration::from_millis(100);
        let max = Duration::from_secs(10);

        for attempt in 1..20 {
            let delay = backoff_with_jitter(base, max, attempt);
            assert!(
                delay <= max,
                "attempt {}: delay {:?} > max {:?}",
                attempt,
                delay,
                max
            );
        }
    }

    #[test]
    fn test_backoff_grows_then_caps() {
        let base = Duration::from_millis(100);
        let max = Duration::from_secs(10);

        // With full jitter, delay is in [0, capped]. The *maximum possible*
        // capped value grows exponentially then saturates at `max`.
        // After attempt ~7 (100ms * 2^7 = 12800ms > 10s), capped == max.
        // We sample many times and check the max observed is plausible.
        let mut max_observed_low = Duration::ZERO;
        let mut max_observed_high = Duration::ZERO;
        for _ in 0..200 {
            let d1 = backoff_with_jitter(base, max, 1);
            let d10 = backoff_with_jitter(base, max, 10);
            max_observed_low = max_observed_low.max(d1);
            max_observed_high = max_observed_high.max(d10);
        }

        // Attempt 1: capped at 200ms, so max observed should be <= 200ms
        assert!(max_observed_low <= Duration::from_millis(200));
        // Attempt 10: should reach closer to max
        assert!(max_observed_high > Duration::from_secs(1));
    }

    #[test]
    fn test_backoff_never_panics_on_large_attempt() {
        let base = Duration::from_secs(1);
        let max = Duration::from_secs(60);
        // Very large attempt number must not overflow
        let delay = backoff_with_jitter(base, max, u32::MAX);
        assert!(delay <= max);
    }
}
