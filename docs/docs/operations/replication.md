---
sidebar_position: 6
---

# Replication

rstmdb supports **primary → replica WAL streaming replication**: the primary streams every write-ahead log entry to one or more read-only replicas over TCP (plain or TLS), so replicas converge on the same state as the primary.

Replication is:

- **Asynchronous by default** — writes on the primary return as soon as the WAL is durable, and replicas apply in the background.
- **Synchronous on demand** — opt in with `mode: sync` to have writes wait for N replica ACKs before returning.
- **Self-healing** — replicas reconnect with exponential backoff and resume from their last applied offset.
- **Observable** — per-replica lag, connected count, throughput, and slow-replica events are exposed as Prometheus metrics.

## Topology

```
                    writes
          ┌──────────────────────┐
          │                      │
    ┌─────▼──────┐        ┌──────┴──────┐
    │  Clients   │        │   Primary   │
    └─────┬──────┘        │  (:7401)    │
          │ reads         └──────┬──────┘
          │                      │  WAL stream
          │                      │  (TCP / TLS)
          ▼                      ├────────────┐
    ┌─────────────┐        ┌─────▼────┐  ┌────▼─────┐
    │  Replica 1  │◀───────│ Replica 1│  │Replica 2 │
    │   (:7402)   │ reads  │ (:7402)  │  │ (:7403)  │
    └─────────────┘        └──────────┘  └──────────┘
```

- Exactly one **primary** accepts writes.
- Any number of **replicas** connect to the primary, catch up from their last known WAL offset, then live-stream new entries.
- Clients can connect to replicas for reads — write commands return `READ_ONLY_MODE`.

## How It Works

1. **WAL tailing** — the primary runs a background task that polls its WAL for new entries and fans them out to every connected replica over a per-replica bounded channel.
2. **Catch-up on connect** — when a replica connects, it sends its last applied primary WAL offset in the handshake. The primary replays any entries the replica doesn't yet have, then hands off to the live stream.
3. **ACK flow** — the replica applies each entry to its own WAL and state store, then sends an ACK back. The primary tracks per-replica last-acked sequence for sync mode and lag metrics.
4. **Backpressure** — if a replica can't keep up and its bounded channel fills, the primary disconnects it and closes the TCP socket. The replica detects the EOF, reconnects, and catches up from its last ACKed offset. No entries are silently dropped.
5. **Heartbeats** — the primary sends periodic heartbeats so replicas can detect stalls and compute time-based lag even when no writes are happening.

Replication is offset-based, not sequence-based: WAL offsets are strictly monotonic on disk while sequences are not (concurrent writes race for sequence numbers before hitting disk). Catch-up and live streaming both filter by offset so no entries are skipped under concurrent load.

## Read-Only Replicas

A server with `role: replica` rejects all write commands with `READ_ONLY_MODE`:

| Read-allowed commands                   | Write-rejected commands                                                 |
| --------------------------------------- | ----------------------------------------------------------------------- |
| `GetMachine`, `ListMachines`            | `PutMachine`                                                            |
| `GetInstance`, `ListInstances`          | `CreateInstance`, `ApplyEvent`, `DeleteInstance`                        |
| `Subscribe`, `WatchInstance`            | `Batch` (if it contains any write)                                      |
| `Hello`, `Auth`, `Ping`, `Bye`          | `FlushAll`, `Compact`                                                   |

Subscriptions work on replicas: they observe events as they are applied from the primary's WAL stream.

## Configuration

Replication is configured under a top-level `replication:` block in the server's YAML config. All fields can also be overridden via `RSTMDB_REPL_*` environment variables.

### Primary

```yaml
# config.primary.yaml
network:
  bind_addr: "0.0.0.0:7401"

storage:
  data_dir: "./data/primary"

replication:
  role: primary
  mode: async                # async (default) or sync

  # Preferred: hashed tokens. Replicas authenticate with the plaintext token;
  # the primary compares sha256(token) against this list.
  # Generate with: rstmdb-cli hash-token <token>
  auth_token_hashes:
    - "ec46c1b607eb52e1db74a115a1ec14a872b19f47909a5ce1d57a651d7d7b116c"

  # How often the WAL tailer polls for new entries.
  poll_interval_ms: 10
  heartbeat_interval_secs: 5
  lag_check_interval_secs: 10

  # Sync-mode knobs (only used when mode: sync).
  sync_replicas: 1
  sync_timeout_ms: 5000
```

### Replica

```yaml
# config.replica1.yaml
network:
  bind_addr: "0.0.0.0:7402"

storage:
  data_dir: "./data/replica1"

replication:
  role: replica
  upstream: "primary.internal:7401"

  # Replicas send this plaintext token; the primary hashes and compares.
  auth_token: "repl-dev-token"

  # Exponential-backoff reconnect window (jittered).
  reconnect_delay_secs: 1
  reconnect_max_delay_secs: 60

  # Lag thresholds for alerting.
  max_lag_entries: 10000
  max_lag_seconds: 30
  lag_check_interval_secs: 10
```

### Full Reference

| Field                        | Applies to | Default    | Description                                                          |
| ---------------------------- | ---------- | ---------- | -------------------------------------------------------------------- |
| `role`                       | both       | standalone | `standalone`, `primary`, or `replica`                                |
| `mode`                       | primary    | async      | `async` or `sync`                                                    |
| `upstream`                   | replica    | —          | `host:port` of the primary                                           |
| `sync_replicas`              | primary    | 1          | Min ACKs before a sync write returns                                 |
| `sync_timeout_ms`            | primary    | 5000       | Sync ACK wait timeout                                                |
| `max_lag_entries`            | both       | 10000      | Alerting threshold (entries behind)                                  |
| `max_lag_seconds`            | both       | 30         | Alerting threshold (seconds behind)                                  |
| `auth_token`                 | replica    | —          | Plaintext token the replica presents                                 |
| `auth_token_hashes`          | primary    | `[]`       | SHA-256 hex hashes of accepted tokens (rotation-friendly)            |
| `auth_secrets_file`          | primary    | —          | Path to a file of token hashes (one per line, `#` comments)          |
| `poll_interval_ms`           | primary    | 10         | WAL tailer poll interval                                             |
| `heartbeat_interval_secs`    | primary    | 5          | How often heartbeats are sent to replicas                            |
| `reconnect_delay_secs`       | replica    | 1          | Base delay for exponential-backoff reconnect                         |
| `reconnect_max_delay_secs`   | replica    | 60         | Cap for reconnect backoff                                            |
| `lag_check_interval_secs`    | both       | 10         | How often lag is measured and logged                                 |
| `tls_enabled`                | replica    | false      | Connect to primary over TLS                                          |
| `tls_ca_path`                | replica    | —          | Custom CA for verifying the primary's cert                           |
| `tls_insecure`               | replica    | false      | Skip TLS verification (development only)                             |
| `disconnect_retention_secs`  | primary    | 300        | How long a disconnected replica's position still holds back compaction (0 = release at once, at most 604800 = 7 days) |

### Environment Variables

| Variable                              | Config path                             |
| ------------------------------------- | --------------------------------------- |
| `RSTMDB_REPL_ROLE`                    | `replication.role`                      |
| `RSTMDB_REPL_MODE`                    | `replication.mode`                      |
| `RSTMDB_REPL_UPSTREAM`                | `replication.upstream`                  |
| `RSTMDB_REPL_SYNC_REPLICAS`           | `replication.sync_replicas`             |
| `RSTMDB_REPL_SYNC_TIMEOUT_MS`         | `replication.sync_timeout_ms`           |
| `RSTMDB_REPL_AUTH_TOKEN`              | `replication.auth_token`                |
| `RSTMDB_REPL_AUTH_TOKEN_HASH`         | appends to `replication.auth_token_hashes` |
| `RSTMDB_REPL_AUTH_SECRETS_FILE`       | `replication.auth_secrets_file`         |
| `RSTMDB_REPL_POLL_INTERVAL_MS`        | `replication.poll_interval_ms`          |
| `RSTMDB_REPL_HEARTBEAT_INTERVAL_SECS` | `replication.heartbeat_interval_secs`   |
| `RSTMDB_REPL_RECONNECT_DELAY_SECS`    | `replication.reconnect_delay_secs`      |
| `RSTMDB_REPL_RECONNECT_MAX_DELAY_SECS`| `replication.reconnect_max_delay_secs`  |
| `RSTMDB_REPL_LAG_CHECK_INTERVAL_SECS` | `replication.lag_check_interval_secs`   |
| `RSTMDB_REPL_TLS_ENABLED`             | `replication.tls_enabled`               |
| `RSTMDB_REPL_TLS_CA`                  | `replication.tls_ca_path`               |
| `RSTMDB_REPL_TLS_INSECURE`            | `replication.tls_insecure`              |
| `RSTMDB_REPL_DISCONNECT_RETENTION_SECS` | `replication.disconnect_retention_secs` |

## Async vs Sync Mode

### Async (default)

Primary writes return as soon as the entry is durable in the local WAL. Replicas apply in the background. This is the cheap path — latency is unaffected by replica health.

Use async when you want horizontal read scale-out and eventual-consistency reads are acceptable.

### Sync

Writes block until at least `sync_replicas` replicas have ACKed the new entry. If the timeout elapses first, the write fails with a `SYNC_TIMEOUT` error.

```yaml
replication:
  role: primary
  mode: sync
  sync_replicas: 1
  sync_timeout_ms: 5000
```

Use sync when you need stronger durability than single-node WAL fsync (e.g. losing the primary's disk still lets you recover from a replica) and you can tolerate the added write latency.

## Authentication

Prefer **hashed tokens** on the primary:

```bash
rstmdb-cli hash-token my-replica-token
# ec46c1b607eb52e1db74a115a1ec14a872b19f47909a5ce1d57a651d7d7b116c
```

Primary:

```yaml
replication:
  role: primary
  auth_token_hashes:
    - "ec46c1b607eb52e1db74a115a1ec14a872b19f47909a5ce1d57a651d7d7b116c"
    # additional hashes allowed — good for rotation
```

Replica:

```yaml
replication:
  role: replica
  auth_token: "my-replica-token"
```

For rotation without restarts, maintain a secrets file:

```yaml
replication:
  role: primary
  auth_secrets_file: "/etc/rstmdb/replication-tokens"
```

One hash per line, `#` for comments.

:::warning
`replication.auth_token` on the primary is accepted for backwards compatibility: it is hashed at load time and appended to `auth_token_hashes`. Prefer the hashes form so plaintext secrets never live in config files.
:::

## TLS

To encrypt the primary ↔ replica connection, enable TLS on the primary (same `tls:` block used for client connections) and tell each replica to use TLS when dialing:

```yaml
# replica
replication:
  role: replica
  upstream: "primary.internal:7401"
  tls_enabled: true
  tls_ca_path: "/etc/rstmdb/ca.pem"   # optional — defaults to system roots
  # tls_insecure: true                 # dev only; skips verification
```

The primary uses the same certificate for replication as it does for client connections.

## Backpressure & Slow Replicas

Every replica has a bounded in-memory fan-out channel on the primary side (4096 entries). If the channel ever fills — meaning the replica can't drain fast enough — the primary:

1. Drops the replica from the live-stream fan-out.
2. Increments `rstmdb_replication_slow_replica_disconnects_total`.
3. Cleanly shuts down its end of the TCP socket.

The replica observes EOF on its read, enters its reconnect loop with exponential backoff, and catches up from its last-acked offset.

This design trades live-stream continuity for correctness: a slow replica never causes the primary to stall or silently skip entries. If you see frequent slow-replica disconnects, investigate:

- Replica hardware (disk IOPS, CPU)
- `storage.fsync_policy` on the replica — `every_write` is slowest
- Network bandwidth between nodes

## Catch-up

When a replica connects (fresh or after disconnect) it sends the highest primary WAL offset it has already applied. The primary:

- Reads the WAL from that offset forward.
- Streams each missing entry over the same connection used for live fan-out.
- Hands off to the live tailer once catch-up completes.

The replica deduplicates using `last_applied_primary_offset` so overlap between catch-up and live streaming is safe: duplicate entries are ACKed but skipped.

:::note
Catching up a replica from an empty WAL involves sending the entire primary WAL over the network. For large WALs, consider seeding the replica's `storage.data_dir` from a recent primary snapshot + WAL copy, then starting replication. Once connected, only the delta streams.

Once the primary has compacted its WAL, seeding from a backup is the only way to add a replica: a replica with an empty data directory asks for the start of the log, which no longer exists, and is refused with `OFFSET_TOO_OLD`.
:::

## Compaction and replicas

The primary tracks, for each connected replica, the position its cursor last reached on disk (reported with its ACKs), including replicas still catching up. That is where the replica resumes after a crash, so it can trail the entries the replica has acknowledged by up to 1000 entries or 1 second. Replicas from older versions do not report it; for them the primary uses the last acknowledged position. Compaction (automatic or `COMPACT`) never deletes a segment the slowest connected replica still has to read, so a replica that is connected but lagging keeps its place.

A replica that connects without a cursor (offset 0) and has not persisted a cursor yet holds the floor at 0: nothing is compacted while it stays connected. The floor moves once the replica persists its cursor.

When a replica disconnects, the primary keeps that position for `disconnect_retention_secs` (default 300, that is 5 minutes), so a network blip or a restart does not cost it its segments. While that window runs, the compaction warning names the replica with a `(disconnected, expires in Ns)` suffix. A reconnecting replica is tracked as a new connection; the old position simply expires. After the window, the primary no longer holds segments for the replica until it reconnects. If a compaction pass runs then and deletes the replica's position, the primary refuses it with `OFFSET_TOO_OLD` and the replica halts (see the next section), and must be restored from a backup. Set `disconnect_retention_secs: 0` to release a replica's position as soon as its connection ends. One exception: a replica that was fully caught up, whose position is exactly the last entry compaction deleted, is still accepted, because `wal/compaction_marker.json` on the primary records that entry.

Replica connections do not survive a primary restart, so the primary also stores these positions in `wal/replica_floor.json` (on every compaction pass and every replica handshake). After a restart, each replica that was connected is treated as disconnected at the moment of the restart and keeps its position for `disconnect_retention_secs`; one that was already disconnected keeps the deadline it had, so frequent restarts do not hold its segments forever. A replica that reconnects in time resumes where it stopped. While such a position holds segments back, the compaction warning names it with a `(before the restart)` suffix. With `disconnect_retention_secs: 0` nothing is held.

Replicas compact their own WAL with the same automatic passes and `compaction` settings as a primary: snapshots go to the replica's own snapshot store and record offsets in its own WAL (its instances report the primary's offsets to clients), so a replica's restart, and its promotion to primary, recover from them. A replica's pass never deletes the segment holding the local record its stored replication cursor (`wal/replication_cursor.json`) points to, or anything after it: a restart resumes from that record. If the cursor file cannot be read, the pass deletes nothing. `COMPACT` and `SNAPSHOT_INSTANCE` stay refused on a replica, which is read-only to clients.

Because a lagging replica holds segments on the primary's disk, a replica that stays connected but falls far behind makes the primary's WAL grow. Watch `rstmdb_replication_compaction_floor_offset`, the position the last compaction pass had to keep, and the per-replica lag gauges. When a replica holds segments back, the primary logs a warning naming that replica. A replica that stops reading entirely is disconnected (see [Backpressure & Slow Replicas](#backpressure--slow-replicas)) and stops holding segments at once: the `disconnect_retention_secs` window covers connections that end on their own, not a replica the primary drops as slow or because a write to it timed out. Otherwise a stuck replica that keeps reconnecting would hold segments forever.

## Replica fell behind compacted history

The primary compacts its WAL, so a replica that was disconnected for long enough may ask for history that no longer exists. The primary then refuses the connection with the code `OFFSET_TOO_OLD`. This only happens to a replica that was disconnected while the primary compacted, or to a brand-new replica that connects after compaction has removed the start of the log.

A replica that has a cursor (see below) is checked exactly. A replica without one (for example the first start after upgrading from a version that did not write a cursor) is checked by sequence number, and that check is approximate under concurrent writes on the primary.

The replica does not retry in a loop. It logs an error, stops replicating, and reports itself unhealthy until it is rebuilt:

- `/health` and `/healthz` return `503` with the body `replication halted: <reason>`. If the WAL check also fails, the WAL error is reported first.
- The `rstmdb_replication_halted` gauge is `1` (it is `0` while replication runs).
- `REPLICATION_STATUS` returns the reason in its `halted` field, and its lag fields count against the primary's position from the refused handshake, so a halted replica does not look caught up.

Because `/healthz` also returns `503` while halted, use `/health` as the readiness probe. If `/healthz` is your liveness probe, expect the orchestrator to restart a halted replica repeatedly; each restart halts again until the replica is rebuilt.

The same halt applies if the replica detects that its local WAL has diverged from the primary's. Any other handshake failure, such as a bad auth token, still retries with backoff.

To recover:

1. Stop the replica.
2. Empty the replica's `storage.data_dir`, then restore a recent primary backup (snapshots + WAL) into it. The replica loads the snapshots, replays the WAL tail, and then catches up from the primary. Emptying the directory without restoring does not work: an empty replica asks for the start of the log, which the primary has compacted away, and is refused again.
3. Start the replica.

Replicas keep a cursor in `wal/replication_cursor.json` so they can resume from the right primary offset after a restart. A replica that shut down fully caught up can resume even after the primary compacted away the segment holding its last entry; `wal/compaction_marker.json` on the primary records that entry. The cursor is specific to one replica's WAL and to one primary. Do not copy it, or a data directory that contains it, from one replica to another.

If the cursor file exists but is corrupt, or names a record that the replica's local WAL does not hold, the replica halts at startup the same way instead of falling back to the approximate sequence check, which could skip entries. Rebuild it as described above.

If a replica's cursor points at or past the primary's WAL head, the primary refuses it with the code `CURSOR_AHEAD_OF_PRIMARY` and the replica halts the same way. This means the cursor was recorded against a different primary, usually the old primary before a failover. Check that the replica's `replication.upstream` names the right primary, then stop the replica, delete `wal/replication_cursor.json` from its data directory, and start it again.

The primary applies the same check to a replica with no cursor file: if the replica's last sequence is greater than the primary's last sequence, the primary refuses it with `CURSOR_AHEAD_OF_PRIMARY`, because streaming only entries newer than the replica's sequence would silently drop the primary's new writes. If the primary lost data (for example a crash that lost an unsynced WAL tail), restore the replica from a primary backup rather than deleting anything. Deleting the cursor file is only for a deliberate failover to a different primary.

When upgrading, upgrade the primary before the replicas. An older primary does not send these codes, so an upgraded replica cannot halt on them.

## Observability

### Metrics

| Metric                                                             | Type     | Emitted by |
| ------------------------------------------------------------------ | -------- | ---------- |
| `rstmdb_replication_connected_replicas`                            | Gauge    | primary    |
| `rstmdb_replication_entries_sent_total`                            | Counter  | primary    |
| `rstmdb_replication_slow_replica_disconnects_total`                | Counter  | primary    |
| `rstmdb_replication_sync_timeouts_total`                           | Counter  | primary    |
| `rstmdb_replication_replica_lag_entries{replica_id}`               | GaugeVec | primary    |
| `rstmdb_replication_replica_last_acked_sequence{replica_id}`       | GaugeVec | primary    |
| `rstmdb_replication_compaction_floor_offset`                       | Gauge    | primary    |
| `rstmdb_replication_lag_entries`                                   | Gauge    | replica    |
| `rstmdb_replication_lag_seconds`                                   | Gauge    | replica    |
| `rstmdb_replication_halted`                                        | Gauge    | replica    |

Useful alerts:

```promql
# Any replica more than 30s behind
rstmdb_replication_lag_seconds > 30

# Primary lost all replicas
rstmdb_replication_connected_replicas == 0

# Replica halted and needs a rebuild
rstmdb_replication_halted == 1

# Slow-replica thrash — disconnects per minute
rate(rstmdb_replication_slow_replica_disconnects_total[1m]) > 0
```

### REPLICATION_STATUS

On a replica, `REPLICATION_STATUS` returns `role`, `upstream`, `last_applied_sequence`, `primary_sequence`, `lag_entries`, `lag_seconds` and `halted`. `halted` is `null` while replication runs, and the reason string once the replica has stopped for good (see [Replica fell behind compacted history](#replica-fell-behind-compacted-history)).

### Logs

The primary logs each replica connection, catch-up completion, slow-replica disconnect, and periodic lag summary. The replica logs every reconnect and the catch-up range on each connection.

Pair this with the bundled Grafana dashboard (`grafana/dashboards/rstmdb.json`) for per-role views.

## Operational Checklist

- Use **async mode** for read scale-out; reach for **sync** only when you need cross-node durability for each write.
- Run **at least two replicas** in production so losing one doesn't leave you unreplicated.
- Put replicas on **separate failure domains** (AZ / rack / host) from the primary.
- Use **hashed tokens** (`auth_token_hashes`) and rotate through `auth_secrets_file` without restarts.
- Enable **TLS** for cross-network replication. The same cert you use for client traffic works.
- **Alert on lag** (`rstmdb_replication_lag_seconds`, `rstmdb_replication_replica_lag_entries`) and on slow-replica disconnects.
- Give replicas the **same or better I/O** than the primary. A replica slower than the primary will always lag.
- Replica `data_dir` should never be shared with the primary — each node needs its own WAL.

## FLUSH_ALL and replication

`FLUSH_ALL` clears all instances and machine definitions and records the flush in the WAL, but it is **not supported in a replicated cluster**:

- On a **primary**, replica recovery and snapshot cleanup do not account for the flush, so the cluster can diverge.
- On a **replica**, it is a local-only mutation that breaks WAL parity with the primary.

Because of this, the server **refuses to start** when `storage.allow_flush_all: true` is combined with any replication role (`primary` or `replica`) — even if you set the flag explicitly:

```text
Configuration error: storage.allow_flush_all=true is not permitted when replication
is enabled (replication.role=Primary). FLUSH_ALL does not replicate and would diverge
the cluster; set storage.allow_flush_all=false, or run replication.role=standalone.
```

To resolve:

- Keep `storage.allow_flush_all: false` on every primary and replica (this is the default), **or**
- Run the node as `replication.role: standalone` if you genuinely need `FLUSH_ALL` (e.g. a local dev instance).

To reset a replicated cluster, stop all nodes, delete each node's `data_dir`, and restart — do not rely on `FLUSH_ALL`.

## Limitations

- **Single primary** — no automatic failover or leader election. This is deferred to Phase 3 (Raft consensus) because safe promotion without a consensus layer requires external fencing to avoid split-brain.
- **No in-band promotion** — a running replica cannot be promoted to primary at runtime. To change roles today, operators must **(a)** fence the old primary (stop it / drop its network / revoke its writes), **(b)** stop the chosen replica, **(c)** restart it with `replication.role: primary` in its config, and **(d)** update every other replica's `replication.upstream` to point at the new primary, delete `wal/replication_cursor.json` on each re-pointed replica and on the promoted node, and restart them. The cursor holds offsets on the old primary's WAL, which mean nothing on the new one. There is no built-in orchestration for this — use your own runbook or scheduler (Kubernetes StatefulSet, systemd, etc.).
- **Split-brain risk during partition** — if the old primary is alive but unreachable from the replicas, promoting a replica without fencing the old primary produces two writers. Both accept writes and diverge. Always fence first.
- **No partial replication** — every replica mirrors the entire dataset; no per-machine sharding.
- **`FLUSH_ALL` is not available with replication** — the operation is not replicated, so it would clear the primary while leaving replicas holding the old data (silent divergence). The server therefore **refuses to start** if `storage.allow_flush_all: true` is combined with any replication role. See [`FLUSH_ALL` and replication](#flush_all-and-replication) below.
- **Tombstone retention on replicas** — each replica runs its own [tombstone retention](../concepts/instances#tombstone-retention) sweep, on memory and its own snapshot files, as a primary does. A delete in the WAL carries the primary's delete time, so a replica's tombstones expire when the primary's do, also after the replica restarts and replays them from its WAL (deletes written by earlier versions carry no time and get the replay time).
- **Tombstone settings must match** — use the same `storage.allow_instance_recreate` and `storage.tombstone_retention_secs` on every node. Retention is derived from each node's own settings: a replica left at defaults while the primary sets `allow_instance_recreate: false` purges tombstones after 24 hours, so once it is promoted, deleted IDs can be reused.

See the [roadmap](../roadmap) for the planned failover work (Phase 2 hooks, Phase 3 Raft).

## See Also

- [Configuration](../configuration) — full configuration reference
- [Monitoring](./monitoring) — Prometheus metrics, Grafana dashboards
- [Security](./security) — authentication and TLS setup
- [Backup & Recovery](./backup-recovery) — snapshot-based seeding for new replicas
