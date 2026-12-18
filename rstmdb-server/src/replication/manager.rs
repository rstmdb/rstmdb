//! Primary-side replication manager.
//!
//! Manages connected replicas, WAL entry streaming, and sync barriers.
//! Uses a WAL-tailing approach: a background task continuously reads new
//! WAL entries and fans them out to all connected replicas.

use crate::auth::TokenValidator;
use crate::config::{ReplicationConfig, ReplicationMode};
use crate::metrics::Metrics;
use crate::replication::protocol::{
    ReplicationMessage, SYNC_CODE_CURSOR_AHEAD_OF_PRIMARY, SYNC_CODE_OFFSET_TOO_OLD,
};
use crate::stream::MaybeTlsStream;
use dashmap::DashMap;
use rstmdb_core::StateMachineEngine;
use rstmdb_protocol::{Decoder, Encoder};
use rstmdb_wal::{WalError, WalOffset};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{split, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Mutex};

/// Information about a connected replica.
struct ReplicaInfo {
    /// Channel to send entries to this replica's streaming task.
    entry_tx: mpsc::Sender<ReplicationMessage>,
    /// Fired by the tailer when it evicts this replica as slow, so the
    /// connection handler ends even if its writer is stuck mid-write.
    evict_tx: oneshot::Sender<()>,
    /// Last sequence ACKed by this replica. Kept for lag observability only.
    last_acked_sequence: Arc<AtomicU64>,
    /// Highest **primary WAL offset** ACKed by this replica. This — not the
    /// sequence — is what the sync barrier waits on: offsets are monotonic on
    /// disk and applied in order, so "acked offset >= X" durably covers every
    /// entry up to X. Sequences can't provide that guarantee under concurrent
    /// writes (sequence N+1 can land at a lower offset than N).
    last_acked_offset: Arc<AtomicU64>,
}

/// A replica's entry in the compaction-floor registry.
struct FloorEntry {
    /// Acked-offset watermark. Shared with the connection handler while it
    /// runs; frozen (a private copy) once the connection ends.
    acked_offset: Arc<AtomicU64>,
    /// `None` while connected. Once disconnected, the entry keeps holding the
    /// floor until this instant, then is pruned on the next floor read.
    expires_at: Option<std::time::Instant>,
}

/// Tracks the WAL position the tailer has streamed up to.
///
/// Filtering is **offset-based**, not sequence-based, because `wal.append()`
/// assigns sequences atomically via `fetch_add` BEFORE the actual disk write
/// completes. Under concurrent writes, sequence N+1 can be written to disk
/// before sequence N, so sequences are not monotonic in disk order. Offsets
/// within a segment, however, are always monotonic (each append appends to
/// the segment's tail).
struct TailPosition {
    /// Highest sequence we've observed. Kept for logging/metrics only.
    sequence: u64,
    /// Exclusive upper bound of tailed offsets: entries with `offset >= this`
    /// are new and should be fanned out; entries with `offset < this` have
    /// already been tailed. Starts at 0 so the very first WAL entry is always
    /// picked up (real entry offsets live in segment ≥1, always > 0).
    next_offset: u64,
}

/// Primary-side replication manager.
pub struct ReplicationManager {
    config: ReplicationConfig,
    engine: Arc<StateMachineEngine>,
    /// Connected replicas by ID.
    replicas: DashMap<String, ReplicaInfo>,
    /// Acked-offset watermark of every replica connection, from the moment
    /// its handshake is accepted until its connection handler returns — and,
    /// frozen, for `disconnect_retention_secs` after that. Wider than
    /// `replicas`: it includes replicas still in catch-up or gap-fill, ones
    /// the tailer evicted whose handler has not finished yet, and recently
    /// disconnected ones. This is what bounds compaction (see
    /// `compaction_floor`).
    replica_floors: DashMap<String, FloorEntry>,
    /// Next replica ID counter.
    next_replica_id: AtomicU64,
    /// WAL tailer position — protected by mutex since only the tailer task writes it.
    tail_position: Mutex<TailPosition>,
    /// Highest **offset** the tailer has streamed to replicas. The sync barrier
    /// targets this: once a write's entry has been streamed, this is >= that
    /// entry's offset, so waiting for replicas to ack up to it durably covers
    /// the write regardless of sequence/offset non-monotonicity.
    latest_streamed_offset: AtomicU64,
    /// Highest **sequence** the tailer has streamed. Used by the barrier to
    /// confirm a just-made write has actually been picked up by the tailer
    /// before it samples `latest_streamed_offset`.
    latest_streamed_sequence: AtomicU64,
    /// Woken whenever the streamed high-water advances (tailer/catch-up) or a
    /// replica acks a higher offset. `await_replication` waits on this instead
    /// of polling, so sync writes complete the instant durability is reached.
    barrier_notify: tokio::sync::Notify,
    /// Wall-clock timestamp (ms) of the most recently tailed WAL entry.
    /// Used by replicas to compute time-based lag.
    latest_write_ts_ms: AtomicU64,
    /// Token validator for replication auth (None = no auth required).
    token_validator: Option<TokenValidator>,
    /// Optional metrics for replication counters.
    metrics: Option<Arc<Metrics>>,
}

impl ReplicationManager {
    /// Creates a new replication manager and spawns the WAL tailer.
    /// The tailer stops when the shutdown signal is received.
    ///
    /// `fallback_validator` is the server's **client-auth** token validator (or
    /// `None` if the server requires no client auth). Replication auth resolves
    /// as: replication-specific tokens if configured, else the client-auth
    /// validator, else no auth. This ensures replication is never a side-door
    /// around client auth — if the operator requires client auth but forgets to
    /// set a replication token, replicas must still authenticate (with client
    /// credentials) rather than streaming the WAL to anyone.
    pub fn new(
        config: ReplicationConfig,
        engine: Arc<StateMachineEngine>,
        shutdown: tokio::sync::broadcast::Receiver<()>,
        metrics: Option<Arc<Metrics>>,
        fallback_validator: Option<TokenValidator>,
    ) -> Arc<Self> {
        let last_seq = engine.wal().next_sequence().saturating_sub(1);
        // Initialize to 0 so the very first WAL entry (at segment 1, offset 0
        // = packed 1099511627776) is tailed. Do NOT use `latest_offset()` —
        // that returns the next-write position (segment size), which equals
        // the first entry's offset on an empty WAL and would cause the
        // filter to skip it forever.
        let next_offset = 0u64;

        // Resolve the replication token validator. Replication-specific auth
        // (plaintext token hashed here too) wins; otherwise fall back to the
        // server's client-auth validator so replication can never be less
        // protected than the server's overall auth posture. `None` on both
        // means the server has no auth at all.
        let token_validator = if config.auth_required() {
            Some(TokenValidator::new(config.resolved_token_hashes()))
        } else {
            fallback_validator
        };

        let manager = Arc::new(Self {
            config,
            engine,
            replicas: DashMap::new(),
            replica_floors: DashMap::new(),
            next_replica_id: AtomicU64::new(1),
            tail_position: Mutex::new(TailPosition {
                sequence: last_seq,
                next_offset,
            }),
            latest_streamed_offset: AtomicU64::new(0),
            // Starts at 0 (not last_seq): the barrier only trusts offsets that
            // have actually been streamed, so the tailer/catch-up must advance
            // this before a write is considered replicated.
            latest_streamed_sequence: AtomicU64::new(0),
            barrier_notify: tokio::sync::Notify::new(),
            latest_write_ts_ms: AtomicU64::new(0),
            token_validator,
            metrics,
        });

        // Spawn the WAL tailer that watches for new entries and fans out
        let mgr = manager.clone();
        tokio::spawn(async move {
            mgr.wal_tailer_task(shutdown).await;
        });

        manager
    }

    /// Background task that polls the WAL for new entries and sends them to all replicas.
    async fn wal_tailer_task(&self, mut shutdown: tokio::sync::broadcast::Receiver<()>) {
        let mut interval = tokio::time::interval(self.config.poll_interval());
        // Each tick re-reads the whole current segment synchronously, which can
        // take longer than the poll interval once the segment grows. The default
        // `Burst` would then fire every missed tick back-to-back, monopolizing
        // the runtime thread in a self-reinforcing spiral (starving replica
        // writers/readers). `Delay` spaces ticks out from when we actually finish.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = shutdown.recv() => {
                    tracing::info!("WAL tailer shutting down");
                    return;
                }
            }

            let mut pos = self.tail_position.lock().await;

            // Read entries from the segment containing our next-to-tail offset.
            // The filter below skips any entries strictly below `next_offset`.
            let from_offset = WalOffset::from_u64(pos.next_offset);
            let entries = match self.engine.wal().read_from(from_offset, None) {
                Ok(e) => e,
                Err(e) => {
                    tracing::error!("WAL tailer read error: {}", e);
                    continue;
                }
            };

            // Fan out only when replicas are connected — but ALWAYS advance the
            // tail cursor below, even with no replicas. Otherwise the cursor
            // would freeze at its old position and a replica that joins later
            // (after catching up out-of-band) would trigger a full replay of all
            // history into its bounded channel and overflow it (the H4 hazard).
            let have_replicas = !self.replicas.is_empty();

            for (seq, offset, entry) in entries {
                // Offsets within a segment are monotonic on disk (each append
                // appends to the segment tail under segment-mutex). Sequences
                // are NOT monotonic in disk order under concurrent writes.
                if offset.as_u64() < pos.next_offset {
                    continue;
                }

                if have_replicas {
                    let now_ms = now_unix_ms();
                    self.latest_write_ts_ms.store(now_ms, Ordering::Release);

                    let msg = ReplicationMessage::ReplicateEntry {
                        sequence: seq,
                        offset: offset.as_u64(),
                        entry,
                        timestamp_ms: now_ms,
                    };

                    // Fan out to all connected replicas. If a replica's channel
                    // is full, it can't keep up with LIVE load — disconnect it so
                    // it reconnects and catches up from WAL. (Replicas still
                    // catching up are NOT in this map, so they can't be hit here.)
                    let replica_count = self.replicas.len();
                    let mut slow_replicas: Vec<String> = Vec::new();
                    for replica in self.replicas.iter() {
                        use tokio::sync::mpsc::error::TrySendError;
                        match replica.value().entry_tx.try_send(msg.clone()) {
                            Ok(()) => {}
                            Err(TrySendError::Full(_)) => {
                                slow_replicas.push(replica.key().clone());
                            }
                            Err(TrySendError::Closed(_)) => {
                                // Already torn down; reader/writer tasks clean up.
                            }
                        }
                    }

                    for replica_id in &slow_replicas {
                        tracing::warn!(
                            "Replica {} cannot keep up (send channel full at seq={}); \
                             disconnecting — will catch up from WAL on reconnect",
                            replica_id,
                            seq,
                        );
                        if let Some((_, info)) = self.replicas.remove(replica_id) {
                            let _ = info.evict_tx.send(());
                        }
                        if let Some(ref m) = self.metrics {
                            m.replication_slow_replica_disconnects_total.inc();
                        }
                    }

                    // Publish streamed high-water marks for the sync barrier.
                    self.latest_streamed_offset
                        .fetch_max(offset.as_u64(), Ordering::AcqRel);
                    self.latest_streamed_sequence
                        .fetch_max(seq, Ordering::AcqRel);
                    self.barrier_notify.notify_waiters();

                    if let Some(ref m) = self.metrics {
                        m.replication_entries_sent_total.inc();
                        m.replication_connected_replicas
                            .set(self.replicas.len() as f64);
                    }

                    tracing::trace!(
                        "Replicated WAL entry seq={} to {} replica(s) ({} dropped as slow)",
                        seq,
                        replica_count - slow_replicas.len(),
                        slow_replicas.len(),
                    );
                }

                // Always advance the tail cursor past this entry.
                if seq > pos.sequence {
                    pos.sequence = seq;
                }
                let next = offset.as_u64().saturating_add(1);
                if next > pos.next_offset {
                    pos.next_offset = next;
                }
            }
        }
    }

    /// Handles a new replication connection from a replica.
    /// Accepts `MaybeTlsStream` so replication works over both plain TCP and TLS.
    pub async fn handle_replica_connection(
        self: &Arc<Self>,
        mut stream: MaybeTlsStream,
        auth_msg: ReplicationMessage,
    ) {
        let (auth_token, last_sequence, last_primary_offset, persisted_offset) = match auth_msg {
            ReplicationMessage::ReplicateAuth {
                auth_token,
                last_sequence,
                last_primary_offset,
                persisted_offset,
            } => (
                auth_token,
                last_sequence,
                last_primary_offset,
                persisted_offset,
            ),
            _ => {
                tracing::warn!("Expected ReplicateAuth, got unexpected message");
                return;
            }
        };

        // Validate auth token against configured hashes (SHA-256).
        // If no validator is configured, replication auth is disabled.
        if let Some(ref validator) = self.token_validator {
            let presented = auth_token.as_deref().unwrap_or("");
            if !validator.validate(presented) {
                tracing::warn!("Replica authentication failed");
                let resp = ReplicationMessage::ReplicateSyncResponse {
                    ok: false,
                    primary_sequence: 0,
                    error: Some("authentication failed".to_string()),
                    code: None,
                };
                let _ = self.send_message_timed(&mut stream, &resp).await;
                return;
            }
        }

        let primary_sequence = self.engine.wal().next_sequence().saturating_sub(1);
        let replica_id = format!(
            "replica-{}",
            self.next_replica_id.fetch_add(1, Ordering::Relaxed)
        );

        // Refuse a resume offset past our WAL head. The replica's cursor was
        // recorded against a different primary (typically the old primary
        // before a failover); offsets are not comparable across primaries, and
        // streaming from it would make the replica drop our writes below that
        // offset as duplicates.
        let head = self
            .engine
            .wal()
            .latest_offset()
            .map(|o| o.as_u64())
            .unwrap_or(0);
        if last_primary_offset > 0 && last_primary_offset > head {
            tracing::warn!(
                "Rejecting replica {}: resume offset {} is past this primary's WAL head {} \
                 (cursor from a different primary?)",
                replica_id,
                last_primary_offset,
                head
            );
            let resp = ReplicationMessage::ReplicateSyncResponse {
                ok: false,
                primary_sequence,
                error: Some(format!(
                    "replica resume offset {} is past this primary's WAL head {}; \
                     the replica's cursor was recorded against a different primary",
                    last_primary_offset, head
                )),
                code: Some(SYNC_CODE_CURSOR_AHEAD_OF_PRIMARY.to_string()),
            };
            let _ = self.send_message_timed(&mut stream, &resp).await;
            return;
        }

        // A replica with no cursor (offset 0) filters on its own last sequence.
        // If that is ahead of ours (we lost our tail, or the replica belongs to
        // another history), it would silently drop our new writes as
        // duplicates.
        if last_primary_offset == 0 && last_sequence > primary_sequence {
            tracing::warn!(
                "Rejecting replica {}: its last sequence {} is ahead of this primary's {}",
                replica_id,
                last_sequence,
                primary_sequence
            );
            let resp = ReplicationMessage::ReplicateSyncResponse {
                ok: false,
                primary_sequence,
                error: Some(format!(
                    "replica last sequence {} is ahead of this primary's last sequence {}; \
                     the replica has data this primary does not (restore it from a primary backup)",
                    last_sequence, primary_sequence
                )),
                code: Some(SYNC_CODE_CURSOR_AHEAD_OF_PRIMARY.to_string()),
            };
            let _ = self.send_message_timed(&mut stream, &resp).await;
            return;
        }

        // Refuse a start position whose history compaction already deleted.
        // Streaming from the earliest remaining segment instead would leave the
        // replica silently missing data (#28).
        match self
            .engine
            .wal()
            .check_replication_start(last_primary_offset, last_sequence)
        {
            Ok(()) => {}
            Err(e @ (WalError::OffsetTooOld { .. } | WalError::SequenceTooOld { .. })) => {
                let (requested, earliest) = match &e {
                    WalError::OffsetTooOld {
                        requested,
                        earliest,
                    }
                    | WalError::SequenceTooOld {
                        requested,
                        earliest,
                    } => (*requested, *earliest),
                    _ => unreachable!(),
                };
                tracing::warn!(
                    "Rejecting replica {}: requested={}, earliest={} ({})",
                    replica_id,
                    requested,
                    earliest,
                    e
                );
                let resp = ReplicationMessage::ReplicateSyncResponse {
                    ok: false,
                    primary_sequence,
                    error: Some(e.to_string()),
                    code: Some(SYNC_CODE_OFFSET_TOO_OLD.to_string()),
                };
                let _ = self.send_message_timed(&mut stream, &resp).await;
                return;
            }
            Err(e) => {
                tracing::error!(
                    "Replica {} start-position check failed, closing connection: {}",
                    replica_id,
                    e
                );
                return;
            }
        }

        // Shared ACK watermarks, updated by the reader during BOTH catch-up and
        // live streaming. Created before catch-up (and before the replica joins
        // the fan-out map) so catch-up ACKs aren't lost — when the replica later
        // joins the map its offset watermark already reflects catch-up progress,
        // so a sync barrier can resolve even if no live writes follow.
        //
        // Seed them with the position the replica reported in its handshake: a
        // reconnecting replica that is already caught up sends no ACKs (there's
        // nothing to re-stream), so starting from 0 would leave it looking
        // permanently lagged (`lag = primary_seq - 0`) even though it holds all
        // the data. Seeding from the handshake reflects what the replica already
        // has; subsequent ACKs only advance it.
        let last_acked_sequence = Arc::new(AtomicU64::new(last_sequence));
        let last_acked_offset = Arc::new(AtomicU64::new(last_primary_offset));

        // The floor follows the replica's persisted cursor when it reports
        // one: after a crash it resumes from that cursor, which can be up to
        // its persist cadence behind what it ACKed, so pinning at the ACK
        // would let compaction delete the segment it resumes from. Replicas
        // that report nothing (older versions) keep the ACK-based floor.
        let floor_offset = Arc::new(AtomicU64::new(match persisted_offset {
            Some(persisted) => persisted.min(last_primary_offset),
            None => last_primary_offset,
        }));

        // Pin compaction below this replica from now until this handler
        // returns — through catch-up, gap-fill and live streaming, and
        // regardless of whether the tailer evicts it from the fan-out map.
        // After a disconnect the replica initiated, the floor stays for
        // `disconnect_retention_secs`; when this primary drops the peer
        // (eviction, write timeout) it is released at once (see
        // `FloorRegistration::release_now`). Only accepted handshakes get
        // here, so rejected replicas pin nothing.
        let floor = self.register_floor(&replica_id, floor_offset.clone());

        // Send sync response
        let resp = ReplicationMessage::ReplicateSyncResponse {
            ok: true,
            primary_sequence,
            error: None,
            code: None,
        };
        if let Err(e) = self.send_message_timed(&mut stream, &resp).await {
            self.log_write_failure(&replica_id, "sync response", &e);
            return;
        }

        tracing::info!(
            "Replica {} connected, last_sequence={}, primary_sequence={}",
            replica_id,
            last_sequence,
            primary_sequence
        );

        // Split the stream BEFORE catch-up. The replica ACKs every entry during
        // catch-up; if we don't drain those ACKs concurrently, the primary's TCP
        // recv buffer fills (~64KB, ~few thousand ACKs), TCP flow control kicks
        // in, and the whole catch-up stalls mid-way. Spawn the reader up front.
        let (mut read_half, mut write_half) = split(stream);

        // Reader task: updates the ACK watermarks and wakes any sync barrier.
        // It shares the watermark Arcs (not a map lookup) so ACKs are recorded
        // even while the replica has not yet joined the fan-out map.
        let mgr_reader = self.clone();
        let ack_seq = last_acked_sequence.clone();
        let ack_off = last_acked_offset.clone();
        let floor_off = floor_offset.clone();
        let reader_handle = tokio::spawn(async move {
            let mut decoder = Decoder::new();
            let mut buf = [0u8; super::REPLICATION_READ_BUF_SIZE];

            loop {
                match read_half.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        decoder.extend(&buf[..n]);
                        while let Ok(Some(payload)) = decoder.decode_raw() {
                            if let Ok(ReplicationMessage::ReplicateAck {
                                sequence,
                                applied_offset,
                                persisted_offset,
                            }) = ReplicationMessage::from_bytes(&payload)
                            {
                                ack_seq.fetch_max(sequence, Ordering::Release);
                                if applied_offset > 0 {
                                    let prev = ack_off.fetch_max(applied_offset, Ordering::Release);
                                    if applied_offset > prev {
                                        mgr_reader.barrier_notify.notify_waiters();
                                    }
                                }
                                advance_floor(&floor_off, applied_offset, persisted_offset);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        // Catch up to the live tail WITHOUT joining the fan-out map, so live
        // writes during a long catch-up can't overflow a bounded channel and
        // trigger a spurious slow-replica disconnect (the H4 livelock). Streams
        // straight from the WAL by offset cursor, looping until it converges.
        let cursor = match self
            .catch_up_until_converged(&mut write_half, last_sequence, last_primary_offset)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Replica {} catch-up failed: {}", replica_id, e);
                // Abort the reader rather than waiting for EOF: a peer that
                // stopped reading may never close its side, and this handler
                // (and its compaction-floor registration) must end now.
                let _ = tokio::time::timeout(self.write_timeout(), write_half.shutdown()).await;
                reader_handle.abort();
                let _ = reader_handle.await;
                if e.kind() == std::io::ErrorKind::TimedOut {
                    floor.release_now();
                }
                return;
            }
        };
        tracing::info!("Replica {} catch-up complete", replica_id);

        // Now caught up: join the fan-out. Live entries flow via the channel; if
        // this replica can't keep up with LIVE load, the tailer's bounded channel
        // fills and it's disconnected as genuinely slow (the intended behavior).
        let (entry_tx, mut entry_rx) =
            mpsc::channel::<ReplicationMessage>(super::REPLICA_CHANNEL_CAPACITY);
        let (evict_tx, mut evict_rx) = oneshot::channel::<()>();
        self.replicas.insert(
            replica_id.clone(),
            ReplicaInfo {
                entry_tx,
                evict_tx,
                last_acked_sequence: last_acked_sequence.clone(),
                last_acked_offset: last_acked_offset.clone(),
            },
        );

        // Gap-fill: entries written between convergence and joining the map are
        // not in the channel (the tailer fans out only from its current position
        // onward). Stream anything the WAL has past our cursor; the replica
        // dedups overlaps with the tailer's live sends by offset.
        //
        // Pass the ORIGINAL `last_sequence` (not 0): when the replica sent
        // `last_primary_offset == 0` (e.g. after a restart), the first pass
        // filtered by sequence and left `cursor == 0`, so the gap-fill would run
        // the sequence filter too. With `last_sequence == 0` it would match
        // `seq <= 0` (nothing), re-streaming the ENTIRE WAL every restart —
        // re-applying every entry and bloating the replica's WAL. Using the
        // replica's real `last_sequence` keeps the seq filter correct, and when
        // `cursor > 0` the offset filter is used and `last_sequence` is ignored.
        if let Err(e) = self
            .catch_up_until_converged(&mut write_half, last_sequence, cursor)
            .await
        {
            tracing::warn!("Replica {} gap-fill failed: {}", replica_id, e);
            self.replicas.remove(&replica_id);
            let _ = tokio::time::timeout(self.write_timeout(), write_half.shutdown()).await;
            reader_handle.abort();
            let _ = reader_handle.await;
            if e.kind() == std::io::ErrorKind::TimedOut {
                floor.release_now();
            }
            return;
        }

        // Live streaming loop
        let mgr = self.clone();
        let writer_replica_id = replica_id.clone();

        // Spawn writer task: sends entries from channel to replica. Every write
        // is bounded by `write_timeout`: a peer that keeps its TCP connection
        // open but stops reading would otherwise park this task forever.
        // Returns whether this primary dropped the peer (a timed-out write, or
        // the tailer closing the channel to evict it), as opposed to the
        // connection failing (a network blip).
        let mut writer_handle = tokio::spawn(async move {
            let timeout = mgr.write_timeout();
            // Heartbeat interval
            let mut heartbeat_interval = tokio::time::interval(mgr.config.heartbeat_interval());

            let dropped_by_primary = loop {
                tokio::select! {
                    maybe = entry_rx.recv() => match maybe {
                        Some(msg) => {
                            let bytes = match serde_json::to_vec(&msg) {
                                Ok(b) => b,
                                Err(_) => continue,
                            };
                            let frame = Encoder::encode_raw(&bytes);
                            if let Err(e) = write_timed(&mut write_half, &frame, timeout).await {
                                mgr.log_write_failure(&writer_replica_id, "live entry", &e);
                                break e.kind() == std::io::ErrorKind::TimedOut;
                            }
                        }
                        None => {
                            // Channel closed — primary dropped this replica
                            // (e.g. slow-replica disconnect). Exit so the TCP
                            // socket is shut down cleanly below and the replica
                            // can detect EOF and reconnect.
                            break true;
                        }
                    },
                    _ = heartbeat_interval.tick() => {
                        let primary_seq = mgr.engine.wal().next_sequence().saturating_sub(1);
                        let hb = ReplicationMessage::ReplicateHeartbeat {
                            primary_sequence: primary_seq,
                            timestamp_ms: now_unix_ms(),
                            primary_latest_write_ts_ms: mgr.latest_write_ts_ms.load(Ordering::Acquire),
                        };
                        let bytes = match serde_json::to_vec(&hb) {
                            Ok(b) => b,
                            Err(_) => continue,
                        };
                        let frame = Encoder::encode_raw(&bytes);
                        if let Err(e) = write_timed(&mut write_half, &frame, timeout).await {
                            mgr.log_write_failure(&writer_replica_id, "heartbeat", &e);
                            break e.kind() == std::io::ErrorKind::TimedOut;
                        }
                    }
                    else => break false,
                }
            };
            // Ensure the TCP stream is closed so the replica detects disconnect
            // and enters its reconnect loop instead of blocking on read().
            let _ = tokio::time::timeout(timeout, write_half.shutdown()).await;
            dropped_by_primary
        });

        // Wait for either task to finish, or for the tailer to evict this
        // replica. Eviction usually means the writer is parked inside a write
        // to a peer that stopped reading, so it would not notice the closed
        // channel; don't wait for it.
        let mut reader_handle = reader_handle;
        let dropped_by_primary = tokio::select! {
            res = &mut writer_handle => matches!(res, Ok(true)),
            _ = &mut reader_handle => false,
            _ = &mut evict_rx => {
                tracing::warn!("Replica {} evicted; closing its connection", replica_id);
                true
            },
        };
        // Whichever branch fired, the connection is over: stop both tasks so
        // nothing outlives this handler (and its compaction-floor guard).
        writer_handle.abort();
        reader_handle.abort();

        tracing::info!("Replica {} disconnected", replica_id);
        self.replicas.remove(&replica_id);
        // A peer this primary dropped for not reading gets no grace window: a
        // stuck replica that keeps reconnecting would otherwise chain retained
        // entries at its stale offset and stop compaction indefinitely. A
        // replica that disconnected on its own keeps its floor for
        // `disconnect_retention_secs` (dropping `floor` below).
        if dropped_by_primary {
            floor.release_now();
        }
    }

    /// Upper bound on any single write to a replica: `max(3 × heartbeat, 10 s)`.
    /// A write that takes longer means the peer stopped reading; the
    /// connection is dropped so it can't pin the compaction floor forever.
    fn write_timeout(&self) -> std::time::Duration {
        std::cmp::max(
            self.config.heartbeat_interval() * 3,
            std::time::Duration::from_secs(10),
        )
    }

    fn log_write_failure(&self, replica_id: &str, what: &str, e: &std::io::Error) {
        if e.kind() == std::io::ErrorKind::TimedOut {
            tracing::warn!(
                "Replica {} write timed out after {:?} ({}); closing connection",
                replica_id,
                self.write_timeout(),
                what
            );
        } else {
            tracing::debug!("Replica {} write failed ({}): {}", replica_id, what, e);
        }
    }

    /// Sends one RCPX-framed replication message, bounded by
    /// [`Self::write_timeout`].
    async fn send_message_timed<W>(
        &self,
        stream: &mut W,
        msg: &ReplicationMessage,
    ) -> Result<(), std::io::Error>
    where
        W: AsyncWrite + Unpin,
    {
        let bytes = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
        write_timed(stream, &Encoder::encode_raw(&bytes), self.write_timeout()).await
    }

    /// Streams catch-up entries to a replica, repeatedly, until it converges on
    /// the current WAL head — i.e. a pass sends nothing new. Returns the final
    /// offset cursor reached.
    ///
    /// This runs while the replica is NOT in the fan-out map, so live writes
    /// during a long catch-up cannot overflow a bounded channel and trigger a
    /// spurious slow-replica disconnect (the H4 livelock). Each pass reads the
    /// WAL directly, so it is naturally flow-controlled by TCP backpressure.
    async fn catch_up_until_converged<W>(
        &self,
        stream: &mut W,
        last_sequence: u64,
        from_offset: u64,
    ) -> Result<u64, std::io::Error>
    where
        W: AsyncWrite + Unpin,
    {
        let mut cursor = from_offset;
        loop {
            let new_cursor = self
                .send_catchup_pass(stream, last_sequence, cursor)
                .await?;
            // No offset advance ⇒ nothing new was sent ⇒ caught up.
            if new_cursor == cursor {
                break;
            }
            cursor = new_cursor;
        }
        Ok(cursor)
    }

    /// Sends one catch-up pass: every WAL entry after `from_offset` (or, when
    /// `from_offset == 0`, every entry after `last_sequence` — the legacy
    /// sequence filter). Returns the highest offset sent, or `from_offset` if
    /// nothing was sent.
    async fn send_catchup_pass<W>(
        &self,
        stream: &mut W,
        last_sequence: u64,
        from_offset: u64,
    ) -> Result<u64, std::io::Error>
    where
        W: AsyncWrite + Unpin,
    {
        let entries = self.read_catchup_entries(from_offset, last_sequence, || {})?;

        let mut max_offset = from_offset;
        let mut sent = 0;
        for (seq, offset, entry) in entries {
            let o = offset.as_u64();
            // Prefer offset filter (monotonic on disk) when we have a cursor.
            // Sequence filter is legacy-only (replica sent no offset) and
            // doesn't handle concurrent-write out-of-order sequences.
            if from_offset > 0 {
                if o <= from_offset {
                    continue;
                }
            } else if seq <= last_sequence {
                continue;
            }

            // Catch-up entries have no original write timestamp available, so
            // we mark them as "now" — the replica computes lag as ~0 once it
            // applies them. Fine, because catch-up is a burst, not ongoing lag.
            let msg = ReplicationMessage::ReplicateEntry {
                sequence: seq,
                offset: o,
                entry,
                timestamp_ms: now_unix_ms(),
            };
            self.send_message_timed(stream, &msg).await?;
            // Catch-up also advances the streamed high-water: a write can reach
            // replicas via catch-up rather than the live tailer, and the sync
            // barrier must account for it.
            self.latest_streamed_offset.fetch_max(o, Ordering::AcqRel);
            self.latest_streamed_sequence
                .fetch_max(seq, Ordering::AcqRel);
            self.barrier_notify.notify_waiters();
            if o > max_offset {
                max_offset = o;
            }
            sent += 1;
        }

        if sent > 0 {
            tokio::time::timeout(self.write_timeout(), stream.flush())
                .await
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
            tracing::info!("Sent {} catch-up entries to replica", sent);
        }

        Ok(max_offset)
    }

    /// Reads every WAL entry a catch-up pass may send, and proves the read did
    /// not start past history that compaction deleted.
    ///
    /// The start-position check runs AFTER the read, not before: a check that
    /// passes and then releases the segments lock leaves a window in which
    /// `compact_before` can delete `from_offset`'s segment, and the read would
    /// then silently begin at the next segment (a gap the offset filter cannot
    /// see). Segments are only ever removed from the front, and the earliest
    /// sequence only grows, so a check that passes after the read proves the
    /// required history still existed during the read. A compaction landing
    /// between the read and the check can only cause a spurious rejection (the
    /// replica reconnects and is judged afresh), never a gap.
    ///
    /// `between_read_and_check` is a no-op in production; tests use it to put
    /// a compaction into that window.
    fn read_catchup_entries(
        &self,
        from_offset: u64,
        last_sequence: u64,
        between_read_and_check: impl FnOnce(),
    ) -> Result<Vec<(u64, WalOffset, rstmdb_wal::WalEntry)>, std::io::Error> {
        let wal = self.engine.wal();
        let entries = wal
            .read_from(WalOffset::from_u64(from_offset), None)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        between_read_and_check();
        wal.check_replication_start(from_offset, last_sequence)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(entries)
    }

    /// Waits until the current WAL head is durable on enough replicas, or
    /// returns an error on timeout. Used by the server for sync replication.
    ///
    /// Durability is tracked by **offset**, not sequence. Sequences are assigned
    /// by `fetch_add` before the disk write, so under concurrent writes sequence
    /// N+1 can land at a lower offset than N. A replica acking a sequence at or
    /// above the head therefore does NOT imply it has applied every entry the
    /// primary has — a lower-sequence, higher-offset write can still be missing.
    /// Offsets are monotonic on disk and applied in order, so a replica acking
    /// an offset at or above the target durably covers everything up to it.
    ///
    /// Two phases: (1) wait for the tailer/catch-up to have streamed our write
    /// (by sequence), so the streamed-offset high-water includes it; then
    /// (2) wait for `sync_replicas` replicas to ack an offset at or above that
    /// high-water. Both phases wait on `barrier_notify` (woken by the tailer,
    /// catch-up, and acks) rather than polling.
    ///
    /// Note on compatibility: a legacy replica that acks with `applied_offset =
    /// 0` (pre-upgrade wire format) cannot advance the offset barrier and so
    /// cannot count toward a sync quorum — the write will time out. This is the
    /// safe outcome (we cannot prove durability by offset for such a replica),
    /// but it means sync mode requires offset-aware replicas; during a rolling
    /// upgrade, sync writes may time out until replicas are upgraded.
    pub async fn await_replication(&self) -> Result<(), String> {
        let head_sequence = self.engine.wal().next_sequence().saturating_sub(1);
        if head_sequence == 0 {
            return Ok(());
        }

        if self.replicas.is_empty() {
            return Err("no replicas connected for sync replication".to_string());
        }

        let required_acks = self.config.sync_replicas as usize;
        let timeout = self.config.sync_timeout();

        let waited = tokio::time::timeout(timeout, async {
            // Phase 1: ensure our write has actually been streamed, so the
            // offset high-water reflects it (regardless of seq/offset ordering).
            loop {
                // Register interest BEFORE checking, so a notify that fires
                // between the check and the await is not lost.
                let notified = self.barrier_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.latest_streamed_sequence.load(Ordering::Acquire) >= head_sequence {
                    break;
                }
                notified.await;
            }
            // Every entry up to our write now has offset <= this high-water.
            let target_offset = self.latest_streamed_offset.load(Ordering::Acquire);

            // Phase 2: wait for enough replicas to durably cover `target_offset`.
            loop {
                let notified = self.barrier_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let ack_count = self
                    .replicas
                    .iter()
                    .filter(|r| r.last_acked_offset.load(Ordering::Acquire) >= target_offset)
                    .count();
                if ack_count >= required_acks {
                    return target_offset;
                }
                notified.await;
            }
        })
        .await;

        match waited {
            Ok(_target) => Ok(()),
            Err(_) => {
                if let Some(ref m) = self.metrics {
                    m.replication_sync_timeouts_total.inc();
                }
                Err(format!(
                    "sync replication timeout after {}ms (head_sequence={}, need {} ACKs)",
                    self.config.sync_timeout_ms, head_sequence, self.config.sync_replicas
                ))
            }
        }
    }

    /// Lowest WAL offset any connected replica — or one disconnected less than
    /// `disconnect_retention_secs` ago — may still need, or `None` when there
    /// is none. Compaction must not delete history at or past this offset.
    /// `Some(0)` means a replica needs everything (fresh replica, or one that
    /// sent no cursor).
    ///
    /// Covers replicas still catching up, not just those in the fan-out map.
    /// A replica that registers after this was sampled can only have passed
    /// its handshake check against history that existed at the time; if
    /// compaction then deletes that history, the catch-up read's re-check
    /// (`read_catchup_entries`) refuses it rather than streaming a gap.
    pub fn compaction_floor(&self) -> Option<u64> {
        self.compaction_floor_holder().map(|(_, offset)| offset)
    }

    /// [`Self::compaction_floor`] together with the id of the replica holding
    /// it (the slowest one), for logging why compaction kept segments. A
    /// disconnected (retained) holder's id carries a
    /// ` (disconnected, expires in Ns)` suffix. Prunes expired entries.
    pub fn compaction_floor_holder(&self) -> Option<(String, u64)> {
        let now = std::time::Instant::now();
        self.replica_floors
            .retain(|_, e| e.expires_at.is_none_or(|at| at > now));
        self.replica_floors
            .iter()
            .map(|r| {
                let entry = r.value();
                let id = match entry.expires_at {
                    None => r.key().clone(),
                    Some(at) => format!(
                        "{} (disconnected, expires in {}s)",
                        r.key(),
                        at.saturating_duration_since(now).as_secs_f64().ceil() as u64
                    ),
                };
                (id, entry.acked_offset.load(Ordering::Acquire))
            })
            .min_by_key(|(_, offset)| *offset)
    }

    /// Floor source for compaction passes: each read also publishes the floor
    /// as `rstmdb_replication_compaction_floor_offset` (0 with no replica).
    pub fn compaction_floor_source(self: &Arc<Self>) -> crate::compaction::ReplicaFloorSource {
        let manager = self.clone();
        Arc::new(move || {
            let holder = manager.compaction_floor_holder();
            if let Some(ref m) = manager.metrics {
                m.replication_compaction_floor_offset
                    .set(holder.as_ref().map_or(0, |(_, offset)| *offset) as f64);
            }
            holder
        })
    }

    /// Registers a replica connection's acked-offset watermark in the floor
    /// registry. When the returned guard drops the entry is frozen and kept
    /// for `disconnect_retention_secs` (removed at once if that is 0).
    fn register_floor(
        self: &Arc<Self>,
        replica_id: &str,
        acked_offset: Arc<AtomicU64>,
    ) -> FloorRegistration {
        // Prune expired retained entries here too, not only when the floor is
        // read: with compaction disabled nothing else would, and every
        // reconnect leaves an entry under a new id.
        let now = std::time::Instant::now();
        self.replica_floors
            .retain(|_, e| e.expires_at.is_none_or(|at| at > now));
        self.replica_floors.insert(
            replica_id.to_string(),
            FloorEntry {
                acked_offset,
                expires_at: None,
            },
        );
        FloorRegistration {
            manager: self.clone(),
            replica_id: replica_id.to_string(),
            released: false,
        }
    }

    /// Returns the number of connected replicas.
    pub fn connected_replica_count(&self) -> usize {
        self.replicas.len()
    }

    /// Returns whether we're in sync replication mode.
    pub fn is_sync(&self) -> bool {
        self.config.mode == ReplicationMode::Sync
    }

    /// Returns the replication config.
    pub fn config(&self) -> &ReplicationConfig {
        &self.config
    }

    /// Highest WAL offset the tailer/catch-up has streamed to replicas. Exposed
    /// for observability and tests that need to know a specific write has been
    /// fanned out (its offset now contributes to the sync barrier target).
    pub fn latest_streamed_offset(&self) -> u64 {
        self.latest_streamed_offset.load(Ordering::Acquire)
    }

    /// Highest WAL sequence the tailer/catch-up has streamed to replicas.
    pub fn latest_streamed_sequence(&self) -> u64 {
        self.latest_streamed_sequence.load(Ordering::Acquire)
    }

    /// Returns per-replica stats: `(replica_id, last_acked_sequence, lag_entries)`.
    /// Lag is computed against the current WAL head sequence on the primary.
    pub fn replica_stats(&self) -> Vec<(String, u64, u64)> {
        let primary_seq = self.engine.wal().next_sequence().saturating_sub(1);
        self.replicas
            .iter()
            .map(|r| {
                let acked = r.value().last_acked_sequence.load(Ordering::Acquire);
                let lag = primary_seq.saturating_sub(acked);
                (r.key().clone(), acked, lag)
            })
            .collect()
    }

    /// Returns the timestamp (Unix ms) of the most recently tailed WAL entry.
    pub fn latest_write_ts_ms(&self) -> u64 {
        self.latest_write_ts_ms.load(Ordering::Acquire)
    }
}

/// Keeps a replica's position in the compaction-floor registry for as long as
/// its connection handler holds it. Dropping it (on any return path, or if the
/// handler task is aborted) marks the replica disconnected: its last acked
/// offset is frozen and keeps holding the floor for the configured retention
/// window, or is removed at once when that window is 0. A reconnect registers
/// a new entry under its new id; the retained one simply expires.
struct FloorRegistration {
    manager: Arc<ReplicationManager>,
    replica_id: String,
    /// Set by [`Self::release_now`]: the entry is already gone.
    released: bool,
}

impl FloorRegistration {
    /// Ends the registration without a retention window. For connections
    /// this primary dropped because the peer stopped reading (eviction, a
    /// timed-out write): such a peer is not expected to resume shortly, and
    /// retaining it would let a reconnect loop pin compaction forever.
    fn release_now(mut self) {
        self.manager.replica_floors.remove(&self.replica_id);
        self.released = true;
    }
}

impl Drop for FloorRegistration {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let retention = self.manager.config.disconnect_retention();
        // `validate` caps the retention; never panic here regardless: a panic
        // in Drop while unwinding would abort the whole primary.
        let expires_at = match std::time::Instant::now().checked_add(retention) {
            Some(at) if !retention.is_zero() => at,
            _ => {
                self.manager.replica_floors.remove(&self.replica_id);
                return;
            }
        };
        if let Some(mut entry) = self.manager.replica_floors.get_mut(&self.replica_id) {
            let last = entry.acked_offset.load(Ordering::Acquire);
            entry.acked_offset = Arc::new(AtomicU64::new(last));
            entry.expires_at = Some(expires_at);
        }
    }
}

/// Moves a connection's compaction floor forward on an ACK. A replica that
/// reports its persisted cursor offset is pinned there (it resumes from it
/// after a crash); one that reports nothing (an older version) is pinned at
/// the offset it ACKed, as before.
fn advance_floor(floor: &AtomicU64, applied_offset: u64, persisted_offset: Option<u64>) {
    match persisted_offset {
        Some(persisted) => {
            floor.fetch_max(persisted, Ordering::Release);
        }
        None if applied_offset > 0 => {
            floor.fetch_max(applied_offset, Ordering::Release);
        }
        None => {}
    }
}

/// Writes `frame` in full, failing with `ErrorKind::TimedOut` if that takes
/// longer than `timeout` (the peer stopped reading).
async fn write_timed<W>(
    stream: &mut W,
    frame: &[u8],
    timeout: std::time::Duration,
) -> Result<(), std::io::Error>
where
    W: AsyncWrite + Unpin,
{
    tokio::time::timeout(timeout, stream.write_all(frame))
        .await
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
}

/// Returns the current Unix timestamp in milliseconds (0 if clock is before epoch).
fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstmdb_wal::{FsyncPolicy, WalConfig};
    use serde_json::json;

    /// Builds an engine whose WAL spans several small segments. Returns the
    /// engine and the offset of the first instance write.
    fn multi_segment_engine(dir: &std::path::Path) -> (Arc<StateMachineEngine>, u64) {
        let wal_config = WalConfig::new(dir)
            .with_segment_size(4096)
            .with_fsync_policy(FsyncPolicy::Never);
        let engine = Arc::new(StateMachineEngine::new(wal_config).unwrap());
        engine
            .put_machine(
                "m",
                1,
                &json!({
                    "states": ["a", "b"],
                    "initial": "a",
                    "transitions": [{"from": "a", "event": "GO", "to": "b"}]
                }),
            )
            .unwrap();
        let mut first_seq = 0;
        for i in 0..300 {
            // `create_instance` returns the WAL sequence, not the offset.
            let (_, seq) = engine
                .create_instance(&format!("i-{i}"), "m", 1, json!({ "i": i }), None)
                .unwrap();
            if i == 0 {
                first_seq = seq;
            }
        }
        let first = engine
            .wal()
            .read_from(WalOffset::from_u64(0), None)
            .unwrap()
            .into_iter()
            .find(|(seq, _, _)| *seq == first_seq)
            .unwrap()
            .1
            .as_u64();
        (engine, first)
    }

    fn manager_for(engine: Arc<StateMachineEngine>) -> Arc<ReplicationManager> {
        let (_tx, rx) = tokio::sync::broadcast::channel(1);
        ReplicationManager::new(ReplicationConfig::default(), engine, rx, None, None)
    }

    /// A manager whose disconnected replicas keep their floor for `secs`.
    fn manager_with_retention(
        engine: Arc<StateMachineEngine>,
        secs: u64,
        metrics: Option<Arc<Metrics>>,
    ) -> Arc<ReplicationManager> {
        let (_tx, rx) = tokio::sync::broadcast::channel(1);
        let config = ReplicationConfig {
            disconnect_retention_secs: secs,
            ..Default::default()
        };
        ReplicationManager::new(config, engine, rx, metrics, None)
    }

    /// Compaction landing after the start position was validated but before
    /// the WAL read must not let the read silently begin at a later segment.
    #[tokio::test]
    async fn catchup_read_fails_when_compaction_races_offset_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let mgr = manager_for(engine.clone());
        let res = mgr.read_catchup_entries(first, 1, || {
            let wal = engine.wal();
            assert!(wal.compact_before(wal.latest_offset().unwrap()).unwrap() >= 1);
        });
        assert!(res.is_err(), "catch-up read skipped compacted history");
    }

    /// Same race on the no-cursor (sequence) path.
    #[tokio::test]
    async fn catchup_read_fails_when_compaction_races_sequence_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, _) = multi_segment_engine(dir.path());
        let mgr = manager_for(engine.clone());
        let res = mgr.read_catchup_entries(0, 0, || {
            let wal = engine.wal();
            assert!(wal.compact_before(wal.latest_offset().unwrap()).unwrap() >= 1);
        });
        assert!(res.is_err(), "catch-up read skipped compacted history");
    }

    /// Without compaction the helper returns everything after the cursor.
    #[tokio::test]
    async fn catchup_read_returns_entries_without_compaction() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let mgr = manager_for(engine.clone());
        let entries = mgr.read_catchup_entries(first, 1, || {}).unwrap();
        let all = engine
            .wal()
            .read_from(WalOffset::from_u64(first), None)
            .unwrap();
        assert_eq!(entries.first().unwrap().1.as_u64(), first);
        assert_eq!(entries.len(), all.len());
        assert!(entries.len() >= 300);
    }

    #[tokio::test]
    async fn compaction_floor_none_without_replicas() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, _) = multi_segment_engine(dir.path());
        let mgr = manager_for(engine);
        assert_eq!(mgr.compaction_floor(), None);
    }

    #[tokio::test]
    async fn compaction_floor_is_min_of_registered_offsets() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let mgr = manager_with_retention(engine, 0, None);
        let a = mgr.register_floor("replica-a", Arc::new(AtomicU64::new(first + 10)));
        let b_off = Arc::new(AtomicU64::new(first));
        let b = mgr.register_floor("replica-b", b_off.clone());
        assert_eq!(mgr.compaction_floor(), Some(first));
        // Acks move the floor through the shared atomic.
        b_off.store(first + 20, Ordering::Release);
        assert_eq!(mgr.compaction_floor(), Some(first + 10));
        drop(a);
        assert_eq!(mgr.compaction_floor(), Some(first + 20));
        drop(b);
        assert_eq!(mgr.compaction_floor(), None);
    }

    #[tokio::test]
    async fn compaction_floor_holder_names_slowest_replica() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let mgr = manager_for(engine);
        assert_eq!(mgr.compaction_floor_holder(), None);
        let _a = mgr.register_floor("replica-a", Arc::new(AtomicU64::new(first + 10)));
        let _b = mgr.register_floor("replica-b", Arc::new(AtomicU64::new(first)));
        assert_eq!(
            mgr.compaction_floor_holder(),
            Some(("replica-b".to_string(), first))
        );
    }

    #[tokio::test]
    async fn compaction_floor_source_publishes_gauge() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let metrics = Arc::new(Metrics::new().unwrap());
        let mgr = manager_with_retention(engine, 0, Some(metrics.clone()));
        let source = mgr.compaction_floor_source();
        let gauge = || metrics.replication_compaction_floor_offset.get() as u64;

        let reg = mgr.register_floor("replica-a", Arc::new(AtomicU64::new(first)));
        assert_eq!(source(), Some(("replica-a".to_string(), first)));
        assert_eq!(gauge(), first);

        drop(reg);
        assert_eq!(source(), None);
        assert_eq!(gauge(), 0, "no replica connected: gauge reads 0");
    }

    /// A replica that disconnects keeps holding the floor at its last acked
    /// offset for `disconnect_retention_secs`, then releases it.
    #[tokio::test]
    async fn disconnected_replica_floor_retained_within_window() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let metrics = Arc::new(Metrics::new().unwrap());
        let mgr = manager_with_retention(engine, 2, Some(metrics.clone()));
        let source = mgr.compaction_floor_source();

        let acked = Arc::new(AtomicU64::new(first));
        let reg = mgr.register_floor("replica-a", acked.clone());
        acked.store(first + 5, Ordering::Release);
        drop(reg);
        // A write to the old handle after disconnect must not move the floor.
        acked.store(first + 100, Ordering::Release);

        assert_eq!(mgr.compaction_floor(), Some(first + 5));
        let (holder, offset) = source().expect("retained floor");
        assert_eq!(offset, first + 5);
        assert!(
            holder.starts_with("replica-a (disconnected, expires in "),
            "holder {holder:?} should say it is a disconnected replica"
        );
        assert_eq!(
            metrics.replication_compaction_floor_offset.get() as u64,
            first + 5
        );

        // A connected replica ahead of it does not hide the retained floor.
        let _b = mgr.register_floor("replica-b", Arc::new(AtomicU64::new(first + 50)));
        assert_eq!(mgr.compaction_floor(), Some(first + 5));

        tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
        assert_eq!(mgr.compaction_floor(), Some(first + 50));
        drop(_b);
        tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
        assert_eq!(mgr.compaction_floor(), None);
        assert_eq!(source(), None);
        assert_eq!(metrics.replication_compaction_floor_offset.get() as u64, 0);
    }

    /// `disconnect_retention_secs: 0` releases the floor on disconnect.
    #[tokio::test]
    async fn zero_retention_releases_immediately() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let mgr = manager_with_retention(engine, 0, None);
        let reg = mgr.register_floor("replica-a", Arc::new(AtomicU64::new(first)));
        assert_eq!(mgr.compaction_floor(), Some(first));
        drop(reg);
        assert_eq!(mgr.compaction_floor(), None);
        assert_eq!(mgr.compaction_floor_holder(), None);
    }

    /// A peer this primary drops (eviction, timed-out write) is released at
    /// once, even with a retention window configured.
    #[tokio::test]
    async fn release_now_skips_the_retention_window() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let mgr = manager_with_retention(engine, 300, None);
        let reg = mgr.register_floor("replica-a", Arc::new(AtomicU64::new(first)));
        assert_eq!(mgr.compaction_floor(), Some(first));
        reg.release_now();
        assert_eq!(mgr.compaction_floor(), None);
    }

    /// An out-of-range retention (only reachable without `validate`) must
    /// never panic in Drop: during an unwind that would abort the primary.
    #[tokio::test]
    async fn retention_overflow_in_drop_releases_instead_of_panicking() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let mgr = manager_with_retention(engine, u64::MAX, None);
        let reg = mgr.register_floor("replica-a", Arc::new(AtomicU64::new(first)));
        drop(reg);
        assert_eq!(mgr.compaction_floor(), None);
    }

    /// Registering a connection prunes expired retained entries, so the
    /// registry stays bounded even when nothing reads the floor.
    #[tokio::test]
    async fn register_prunes_expired_retained_entries() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let mgr = manager_with_retention(engine, 1, None);
        for i in 0..5 {
            drop(mgr.register_floor(&format!("old-{i}"), Arc::new(AtomicU64::new(first))));
        }
        assert_eq!(mgr.replica_floors.len(), 5);
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let _live = mgr.register_floor("live", Arc::new(AtomicU64::new(first)));
        assert_eq!(mgr.replica_floors.len(), 1);
    }

    /// The floor follows the persisted cursor a replica reports, not its ACK:
    /// after a crash it resumes from the cursor. Replicas that report nothing
    /// keep the ACK-based floor.
    #[test]
    fn floor_follows_reported_persisted_offset() {
        let floor = AtomicU64::new(100);
        advance_floor(&floor, 900, Some(400));
        assert_eq!(
            floor.load(Ordering::Acquire),
            400,
            "pinned at the persisted cursor"
        );
        advance_floor(&floor, 950, Some(400));
        assert_eq!(
            floor.load(Ordering::Acquire),
            400,
            "ACKs alone do not move it"
        );
        advance_floor(&floor, 990, Some(300));
        assert_eq!(floor.load(Ordering::Acquire), 400, "never moves back");

        let legacy = AtomicU64::new(100);
        advance_floor(&legacy, 900, None);
        assert_eq!(
            legacy.load(Ordering::Acquire),
            900,
            "older replica: ACK-based"
        );
        advance_floor(&legacy, 0, None);
        assert_eq!(legacy.load(Ordering::Acquire), 900);
    }

    #[tokio::test]
    async fn catchup_read_rechecks_position() {
        let dir = tempfile::TempDir::new().unwrap();
        let (engine, first) = multi_segment_engine(dir.path());
        let wal = engine.wal();
        let deleted = wal.compact_before(wal.latest_offset().unwrap()).unwrap();
        assert!(deleted >= 1);

        let mgr = manager_for(engine.clone());
        let mut out: Vec<u8> = Vec::new();
        let res = mgr.send_catchup_pass(&mut out, 1, first).await;
        assert!(res.is_err());
        assert!(out.is_empty());
    }
}
