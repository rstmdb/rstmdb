---
sidebar_position: 7
---

# Performance and Soak Testing

rstmdb ships two load tools in `rstmdb-bench`: `baseline` measures write
throughput and latency for each `fsync_policy`, and `soak` runs a primary and
a replica under mixed load for as long as you like, with compaction and
restarts, and checks that nothing grows without bound and no acknowledged
write is lost. Both run the real server. For memory per instance, see
[Memory Sizing](./deployment.md#memory-sizing).

## Baseline

```bash
cargo build --release -p rstmdb-bench --bin baseline
target/release/baseline --duration-secs 20 --json baseline.json \
  --label "c6i.2xlarge, gp3 3000 IOPS" --data-dir /mnt/data/bench
```

For every fsync policy and connection count (`--policies`, `--connections`)
it starts a server on a fresh data directory, creates instances, and has each
connection apply events back to back. Latency is what the client sees: a
loopback round trip, the WAL append, the fsync the policy asks for, and the
state update. `--data-dir` puts the runs on the disk you want to measure,
since for `every_write` the disk's fsync latency is most of the result.

Reference numbers, 10 s per run (Docker Desktop Linux VM, arm64, 8 vCPU, on
an Apple M-series host; a virtual disk, so treat `every_write` as indicative
only):

| fsync_policy | connections | ops/s | p50 ms | p99 ms | p99.9 ms |
|---|---:|---:|---:|---:|---:|
| every_write | 1 | 1,433 | 0.63 | 1.61 | 4.84 |
| every_write | 8 | 3,366 | 2.02 | 7.62 | — |
| every_write | 32 | 3,178 | 8.92 | 39.51 | — |
| every_n:100 | 1 | 17,876 | 0.01 | 1.50 | 5.34 |
| every_n:100 | 32 | 22,010 | 0.46 | 6.27 | 27.16 |
| every_ms:10 | 1 | 75,301 | 0.01 | 0.03 | 0.07 |
| every_ms:10 | 32 | 98,412 | 0.29 | 0.83 | 1.33 |
| never | 1 | 76,795 | 0.01 | 0.03 | 0.07 |
| never | 32 | 93,897 | 0.30 | 0.88 | 1.49 |

The `every_write` rows with 8 and 32 connections are medians of three runs;
the virtual disk's fsync time varies a lot between runs.

Under `every_write`, writes from different connections share fsyncs
(group commit): a write waits for the first fsync that starts after its
record is written, and one fsync covers every record written by then. One
connection still pays a full fsync per write, but concurrent writers add
throughput instead of queueing. On macOS, where an fsync is a full flush
of the drive cache (about 5 ms on an internal SSD), the same tool gives
215, 785 and 1,814 writes/s at 1, 8 and 32 connections. `every_ms` bounds
the loss window to a few milliseconds at close to `never`'s throughput
(see [Fsync Policies](../concepts/wal.md#fsync-policies)).

The `Performance` workflow runs the baseline on every release tag and by
hand (`workflow_dispatch`), on GitHub's `ubuntu-latest` runners; results are
in the run summary and the `baseline-<tag>` artifact. Compare releases with
each other there, not with numbers from other machines.

## Soak

```bash
cargo build --release -p rstmdb --bin rstmdb -p rstmdb-bench --bin soak
target/release/soak --duration-mins 240 --csv soak.csv --data-dir /mnt/data/soak
```

It starts the `rstmdb` binary twice, a primary and a replica, on fresh data
directories. Workers create, update (30% of events with an idempotency key)
and delete instances at `--rate` writes per second (default 2000); automatic
compaction runs, plus a `COMPACT` every 30 s. Every `--restart-every-secs`
(default 120) it restarts a server, in turn: the primary with SIGKILL, the
primary with SIGTERM, the replica with SIGKILL. Every `--sample-secs` it
records resident memory of both processes, data directory sizes,
throughput, latency percentiles, failed requests and replication lag, to
stderr and `--csv`.

At the end it exits non-zero, and keeps the data and server logs, if:

- an instance on the primary differs from what its acknowledged writes
  produced (a write that failed during a restart may or may not have
  landed; either is accepted);
- the replica does not catch up, or holds different instances;
- primary or replica memory, or the primary's disk usage, is still growing:
  the high-water mark of the last third of the run is more than
  `--max-growth-pct` (default 25%) above the middle third's.

The `Performance` workflow runs a 15-minute soak every week and by hand.
Longer runs (hours to days) are for a machine of your own.

### Reference run

10 minutes, 2000 writes/s, 9 restarts (same VM as above):

- 1,200,219 acknowledged writes, 45 requests failed during restarts, no
  acknowledged write lost, replica identical to the primary;
- primary RSS 155 → 166 MB, replica 76 → 67 MB, primary disk 77 → 78 MB
  (high-water, middle third → last third);
- replica disk 290 → 437 MB.

### Known limits it shows

- **Replicas do not compact their WAL.** The replica's disk grows with
  everything the primary writes, and a replica restart replays all of it.
  Recovery streams the WAL, so memory stays flat, but time does not.
  Rebuild a replica from a recent primary backup to reclaim its disk (see
  [Replication](./replication.md#compaction-and-replicas)).
- **A compaction pass costs one fsync per changed instance.** The first
  pass after many instances changed takes longest: about 1.7 s for 4,000
  and 6.3 s for 16,000 instances on the VM above. Passes run off the
  request path and do not stall other requests, but `COMPACT`
  answers only when its pass ends, so a client may time out on a very
  large one; the pass still completes.
