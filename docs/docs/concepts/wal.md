---
sidebar_position: 5
---

# Write-Ahead Log (WAL)

The Write-Ahead Log (WAL) is rstmdb's durability mechanism. All state changes are written to the WAL before being acknowledged, ensuring data survives crashes and restarts.

## How WAL Works

### Write Path

1. **Receive request** - Client sends a write operation (create instance, apply event, etc.)
2. **Write to WAL** - Operation is appended to the current WAL segment
3. **Fsync** - Depending on configuration, data is flushed to disk
4. **Update memory** - In-memory state is updated
5. **Acknowledge** - Response sent to client with WAL offset

```
Client Request
      │
      ▼
┌─────────────┐     ┌─────────────┐
│  Serialize  │────▶│  Append to  │
│   Entry     │     │  WAL File   │
└─────────────┘     └──────┬──────┘
                           │
                           ▼
                    ┌─────────────┐
                    │   fsync()   │
                    │ (if policy) │
                    └──────┬──────┘
                           │
                           ▼
                    ┌─────────────┐
                    │   Update    │
                    │   Memory    │
                    └──────┬──────┘
                           │
                           ▼
                    ┌─────────────┐
                    │  Respond    │
                    │  to Client  │
                    └─────────────┘
```

### Recovery Path

On startup:

1. **Find segments** - Scan WAL directory for segment files
2. **Load snapshot** - If available, load the latest snapshot
3. **Replay WAL** - Replay entries from the snapshot offset
4. **Validate checksums** - Verify CRC32C for each entry
5. **Ready** - Server is ready to accept connections

## Segment Format

### File Structure

WAL files are stored as numbered segments:

```
data/
└── wal/
    ├── 0000000000000001.wal   (64 MiB)
    ├── 0000000000000002.wal   (64 MiB)
    ├── 0000000000000003.wal   (in progress)
    └── ...
```

### Entry Format

Each WAL entry has a 24-byte header:

```
Offset  Size  Field       Description
──────────────────────────────────────────
0       4     magic       "WLOG" (0x574C4F47)
4       1     type        Entry type code
5       1     flags       Reserved flags
6       2     reserved    Must be 0
8       4     length      Payload length (big-endian)
12      4     crc32c      CRC32C checksum of payload
16      8     sequence    Monotonic sequence number
24+     var   payload     JSON-serialized entry data
```

### Entry Types

| Type | Code | Description |
|------|------|-------------|
| `PutMachine` | 1 | Machine definition registration |
| `CreateInstance` | 2 | Instance creation |
| `ApplyEvent` | 3 | Event application / state transition |
| `DeleteInstance` | 4 | Instance soft deletion |
| `Snapshot` | 5 | Snapshot reference marker |
| `Checkpoint` | 6 | Recovery checkpoint |

## Global Offset

Each WAL entry has a globally unique offset encoded as:

```
offset = (segment_id << 40) | offset_in_segment
```

This allows:
- Referencing any entry across segments
- Efficient seeking to a specific entry
- Tracking replication position

## Fsync Policies

The fsync policy controls durability vs. performance:

### `every_write`

```yaml
storage:
  fsync_policy: every_write
```

- **Durability**: Highest - no data loss on crash
- **Performance**: Slowest - every write waits for an fsync. Concurrent
  writes share one (group commit), so throughput grows with the number of
  connections writing at once; a single connection pays one fsync per write
- **Use case**: Financial data, critical state

### `every_n`

```yaml
storage:
  fsync_policy:
    every_n: 100
```

- **Durability**: Up to N writes at risk
- **Performance**: Balanced
- **Use case**: General workloads

### `every_ms`

```yaml
storage:
  fsync_policy:
    every_ms: 100
```

- **Durability**: Up to N ms of writes at risk
- **Performance**: Balanced
- **Use case**: High-throughput workloads

### `never`

```yaml
storage:
  fsync_policy: never
```

- **Durability**: All unsynced data at risk
- **Performance**: Fastest
- **Use case**: Testing, non-critical data

## Reading the WAL

### CLI Access

```bash
# Read last 100 entries
rstmdb-cli wal-read -l 100

# Read from specific offset
rstmdb-cli wal-read --from-offset 12345 -l 50

# Get WAL statistics
rstmdb-cli wal-stats
```

### WAL Statistics

```json
{
  "current_offset": 12345,
  "segment_count": 3,
  "total_size_bytes": 157286400,
  "oldest_segment": 1,
  "newest_segment": 3
}
```

## Compaction

Compaction removes old WAL segments that are no longer needed for recovery.

### How Compaction Works

1. **Persist state** - Write machine definitions and a snapshot of every instance whose state changed since its last snapshot (deleted instances are kept as tombstones)
2. **Compute the boundary** - Start from the WAL head and lower it to the oldest entry that recovery or a connected replica still needs (see below)
3. **Delete old segments** - Remove segments entirely before the boundary

The boundary is lowered to:

- the snapshot offset of any instance whose snapshot is older than its state (recovery replays its entries after the snapshot),
- the last `FLUSH_ALL` marker while snapshot files from before it still exist,
- on a primary, the position of the slowest **connected** replica, or of one disconnected less than `replication.disconnect_retention_secs` ago (see [Compaction and replicas](../operations/replication#compaction-and-replicas)).

An instance whose snapshot is current does not hold the boundary back, so idle instances and tombstones do not keep old segments on disk.

Compaction writes `wal/compaction_marker.json`, which records the last entry of the newest deleted segment. A replica whose position is exactly that entry needs nothing that was deleted, so the primary still accepts it. Leave the file in place, like `wal/replication_cursor.json` on replicas.

```
Before compaction:
  [Segment 1] [Segment 2] [Segment 3] [Segment 4]
                            ↑
                         snapshot
                         offset

After compaction:
                          [Segment 3] [Segment 4]
                            ↑
                         snapshot
                         offset
```

### Manual Compaction

```bash
rstmdb-cli compact
```

### Automatic Compaction

Configure thresholds in `config.yaml`:

```yaml
compaction:
  enabled: true
  events_threshold: 10000    # Compact after N events
  size_threshold_mb: 100     # Compact when WAL > N MB
  min_interval_secs: 60      # Minimum time between compactions
```

## Snapshots

Snapshots are point-in-time captures of instance state.

### Snapshot Structure

```
data/
└── snapshots/
    ├── index.json           # Snapshot metadata
    └── snap-1705312200.snap # Snapshot data (compressed)
```

### Snapshot Content

```json
{
  "timestamp": "2024-01-15T10:30:00Z",
  "wal_offset": 12345,
  "instance_count": 1000,
  "machines": ["order", "user", "document"]
}
```

### Creating Snapshots

```bash
# Snapshot specific instance
rstmdb-cli snapshot-instance order-001

# Trigger full snapshot (via compaction)
rstmdb-cli compact
```

## Data Integrity

### CRC32C Checksums

Every WAL entry includes a CRC32C checksum of its payload:

- Computed using the Castagnoli polynomial (hardware-accelerated on modern CPUs)
- Validated on every read, including recovery at startup

### Handling Corruption

Corruption is not skipped. If recovery finds an entry with a CRC mismatch or
an invalid header anywhere but in a [torn tail](#partial-writes), the server
refuses to start, with an error naming the segment and offset. Skipping the
entry would silently drop a state change that was acknowledged, and replay
every later one on top of the wrong state.

To recover, keep a copy of the WAL directory, then restore the data
directory from a [backup](../operations/backup-recovery) or rebuild it
from a replica.

### Partial Writes

A crash in the middle of an append can leave part of an entry at the end of
the newest segment. On startup the server cuts the segment back to the end of
its last complete entry (logging a warning with the old and new size) before
it writes again, so new entries never land behind a torn one. Older segments
were synced whole when they were sealed and are not truncated.

Only what an interrupted append leaves is cut: fewer bytes than an entry
header, a header whose entry runs past the end of the file, or zeroes up to
the end (the file grew but its data never reached the disk). If reading stops
at zeroes that have more data behind them, that is damage, not a torn
append: the server refuses to start instead of discarding the data, and
names the segment and offset.

`BACKUP_BEGIN` and `rstmdb backup` open the WAL read-only to read its head,
and never truncate it, since the server may be in the middle of an append.

The entry that was being written was never acknowledged, so no acknowledged
write is lost.

### Failed Writes and Fsyncs

If writing an entry fails, the server cuts off whatever part of it reached
the file and returns the error; the WAL stays writable. If that cleanup also
fails, or an **fsync** fails, the WAL fails closed like a
[detached segment](#detached-segment): the write and every later one are
refused with `WAL_IO_ERROR` (`retryable: false`) until the server is
restarted. After a failed fsync the kernel may already have dropped the
unwritten pages, so a later fsync that succeeds would not make them durable.

The write that failed has an unknown outcome, like a request that timed out:
it may or may not be present after the restart. Every write acknowledged
before it is durable.

### Detached Segment

The server keeps the current segment file open. If that file is deleted, or
a different file is put at its path (for example when the data directory is
removed or restored from a copy while the server runs), writes to the open
file would be acknowledged but lost on the next restart.

Before every append (and before compaction or snapshot creation) the server
checks, with one `stat` of the open segment path, that the path still refers to
the file it has open (same device and inode on Unix; on other platforms only
that the path still exists; any `stat` error other than `NotFound`, such as
`EACCES` or `EIO`, also latches fail-closed). On a mismatch it fails closed:

- the write (as well as `COMPACT`, background compaction, and
  `SNAPSHOT_INSTANCE`) is refused with `WAL_IO_ERROR` (`retryable: false`),
  and so is every later write, until the server is restarted, so restored
  WAL segments and snapshot files are never deleted or overwritten
- an error is logged once, naming the segment path and whether it was deleted
  or replaced
- `INFO` reports `"wal": {"writable": false, "error": "..."}`; `INFO` runs the
  same check, so the condition shows even before the next write
- `/health` and `/healthz` return `503 Service Unavailable`, and the
  `rstmdb_wal_writable` Prometheus gauge transitions from `1` to `0`

Reads keep working from memory. Writes acknowledged before the change are in
the file descriptor the server still has open:

- if the segment file was **deleted (unlinked)**, those acknowledged writes
  exist only in the open unlinked descriptor and are lost on restart unless
  copied out before stopping (on Linux, via `/proc/<pid>/fd/<n>`); restoring
  the WAL directory from an older backup cannot recover writes accepted after
  that backup
- if the directory was **replaced** from a copy, keeping or restoring the
  complete copy before restarting preserves all writes contained in it

Normal segment rotation and compaction never trigger this: rotation opens a new
file, and compaction deletes only segments older than the current one.

Cost: one `stat` per append, under the segment lock (about 1.6 µs measured
on Linux, next to about 1.5 ms for an `every_write` append with fsync).

### Fault-Injection and Crash Tests

The WAL and snapshot store are tested against failing I/O and crashes:

- **Fail points.** With the `failpoints` cargo feature, each file-system step
  (segment create, write, fsync, directory fsync, tail truncation, compaction
  unlink, marker rename, and the snapshot store's temp-file write, fsync and
  rename, and file removal) can be made to fail, write half its data, or
  abort the process. Without the feature they compile to nothing. The names
  are in `rstmdb_wal::failpoint` and `rstmdb_storage::failpoint`; a server
  built with the feature arms them from the `FAILPOINTS` environment
  variable, e.g.
  `FAILPOINTS='wal::segment::write=40*off->return(partial-abort)'`.
- **In-process sweeps** fail each step on its n-th use under a write and
  compaction load, then reopen and check that every acknowledged entry is
  there.
- **Crash tests** run the real server binary, kill it with SIGKILL at random
  moments or abort it at a chosen step (mid-write, mid-fsync,
  mid-compaction), restart it, and check through the client that every
  acknowledged write is present and nothing unacknowledged appeared.

Run them with:

```bash
cargo test --workspace --all-features
```

**Limitation:** a killed process loses nothing the kernel already accepted,
so these tests cover crashes of the server, not of the machine. Power loss
(unsynced page-cache contents vanishing, writes reordered by the disk) is not
simulated; the guarantees there rest on the fsync policy above and on the
storage honouring fsync.

## Best Practices

### Choose Appropriate Fsync Policy

| Workload | Recommended Policy |
|----------|-------------------|
| Financial/Critical | `every_write` |
| General | `every_ms: 100` |
| High throughput | `every_n: 1000` |
| Testing | `never` |

### Size WAL Segments Appropriately

```yaml
storage:
  wal_segment_size_mb: 64  # Default, good for most cases
```

- Smaller segments: Faster compaction, more files
- Larger segments: Fewer files, slower compaction

### Monitor WAL Size

Watch for unbounded WAL growth:

```bash
# Check WAL stats
rstmdb-cli wal-stats

# Or via metrics endpoint
curl http://localhost:9090/metrics | grep wal
```

### Enable Automatic Compaction

For long-running deployments:

```yaml
compaction:
  enabled: true
  events_threshold: 100000
  size_threshold_mb: 1000
```

## Limitations

- **Single writer**: Only one server can write to a WAL directory
- **Memory requirement**: All data must fit in memory; WAL is for durability only

For streaming a primary's WAL to read-only replicas, see [Replication](../operations/replication).
