//! A replica asking for WAL history that compaction already deleted must be
//! refused with `OFFSET_TOO_OLD` instead of silently receiving a gapped stream.

mod common;

use common::{
    order_machine_def, probe_replication_stream_from, Cluster, PrimaryNode, PrimaryOpts,
    ReplicaNode, ReplicaOpts,
};
use rstmdb_protocol::{Operation, Request};
use rstmdb_server::replication::ReplicationCursor;
use rstmdb_server::{CommandHandler, Session};
use rstmdb_wal::WalOffset;
use serde_json::json;
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::net::TcpListener;

async fn spawn_primary(segment_size: u64) -> PrimaryNode {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    drop(listener);
    let opts = PrimaryOpts {
        segment_size,
        ..Default::default()
    };
    Cluster::spawn_primary_with(addr, opts).await
}

/// Writes ~300 entries; returns the offset of the first create.
fn write_entries(primary: &PrimaryNode) -> u64 {
    primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    let mut first = 0;
    for i in 0..300 {
        let (_, off) = primary
            .engine
            .create_instance(&format!("c-{i}"), "order", 1, json!({ "i": i }), None)
            .unwrap();
        if i == 0 {
            first = off;
        }
    }
    first
}

fn compact(primary: &PrimaryNode) {
    let wal = primary.engine.wal();
    let deleted = wal.compact_before(wal.latest_offset().unwrap()).unwrap();
    assert!(deleted >= 1, "expected compaction to delete a segment");
}

#[tokio::test]
async fn fresh_replica_rejected_after_compaction() {
    let primary = spawn_primary(4096).await;
    write_entries(&primary);
    compact(&primary);

    let probe =
        probe_replication_stream_from(primary.addr, None, 0, 0, Duration::from_millis(500)).await;
    assert_eq!(probe.sync_ok, Some(false));
    assert_eq!(probe.sync_code.as_deref(), Some("OFFSET_TOO_OLD"));
    assert!(probe.entries.is_empty());
}

#[tokio::test]
async fn stale_offset_rejected_after_compaction() {
    let primary = spawn_primary(4096).await;
    let first = write_entries(&primary);
    compact(&primary);

    let probe =
        probe_replication_stream_from(primary.addr, None, 1, first, Duration::from_millis(500))
            .await;
    assert_eq!(probe.sync_ok, Some(false));
    assert_eq!(probe.sync_code.as_deref(), Some("OFFSET_TOO_OLD"));
    assert!(probe.entries.is_empty());
}

#[tokio::test]
async fn current_offset_accepted_after_compaction() {
    let primary = spawn_primary(4096).await;
    write_entries(&primary);
    compact(&primary);

    let earliest: WalOffset = primary.engine.wal().earliest_offset().unwrap();
    let probe = probe_replication_stream_from(
        primary.addr,
        None,
        0,
        earliest.as_u64(),
        Duration::from_millis(500),
    )
    .await;
    assert_eq!(probe.sync_ok, Some(true));
    assert_eq!(probe.sync_code, None);
}

#[tokio::test]
async fn no_compaction_fresh_replica_still_accepted() {
    let primary = spawn_primary(4096).await;
    write_entries(&primary);

    let probe =
        probe_replication_stream_from(primary.addr, None, 0, 0, Duration::from_millis(500)).await;
    assert_eq!(probe.sync_ok, Some(true));
    assert!(!probe.entries.is_empty());
}

// =========================================================================
// Replica cursor: a restarted replica resumes from its persisted position.
// =========================================================================

/// Creates `n` more instances on the primary, ids `<prefix>-<i>`.
fn write_more(primary: &PrimaryNode, prefix: &str, n: usize) {
    for i in 0..n {
        primary
            .engine
            .create_instance(
                &format!("{prefix}-{i}"),
                "order",
                1,
                json!({ "i": i }),
                None,
            )
            .unwrap();
    }
}

fn last_seq(engine: &rstmdb_core::StateMachineEngine) -> u64 {
    engine.wal().next_sequence().saturating_sub(1)
}

async fn spawn_replica_on(
    addr: SocketAddr,
    dir: &Path,
    cursor_persist: Option<(u64, Duration)>,
) -> ReplicaNode {
    Cluster::spawn_replica_with(
        addr,
        ReplicaOpts {
            wal_dir: Some(dir.to_path_buf()),
            cursor_persist,
            ..Default::default()
        },
    )
    .await
}

/// Waits for the replica to connect and converge, then checks it holds
/// exactly the primary's entries (no duplicates) and mirrors its state.
async fn converge_exactly(cluster: &Cluster) {
    cluster
        .wait_for_replica_count(1, Duration::from_secs(5))
        .await;
    cluster.wait_converged(Duration::from_secs(10)).await;
    // Give an over-applying replica time to overshoot before re-checking.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        last_seq(&cluster.replicas[0].engine),
        last_seq(&cluster.primary.engine),
        "replica WAL must hold exactly the primary's entries"
    );
    // Restarted replicas replay their WAL with local offsets; compare state.
    cluster.assert_parity_after_restart();
}

async fn stop_replica(cluster: &mut Cluster) {
    let r = cluster.replicas.pop().unwrap();
    r.stop().await;
    cluster
        .wait_for_replica_count(0, Duration::from_secs(5))
        .await;
}

#[tokio::test]
async fn restart_after_compaction_resumes_from_cursor() {
    let mut cluster = Cluster {
        primary: spawn_primary(4096).await,
        replicas: Vec::new(),
    };
    let addr = cluster.primary.addr;
    write_entries(&cluster.primary);

    let dir = TempDir::new().unwrap();
    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    stop_replica(&mut cluster).await;

    let c = ReplicationCursor::load(dir.path())
        .unwrap()
        .expect("clean shutdown must persist the replica cursor");
    assert_eq!(c.local_sequence, 301);
    assert!(c.primary_offset > 0);

    write_more(&cluster.primary, "d", 300);
    let deleted = cluster
        .primary
        .engine
        .wal()
        .compact_before(WalOffset::from_u64(c.primary_offset))
        .unwrap();
    assert!(deleted >= 1, "expected compaction to delete a segment");

    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    assert_eq!(last_seq(&cluster.replicas[0].engine), 601);

    cluster.shutdown();
}

#[tokio::test]
async fn lagging_cursor_after_crash_no_duplicates() {
    let mut cluster = Cluster::spawn(0).await;
    let addr = cluster.primary.addr;
    cluster
        .primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_more(&cluster.primary, "a", 19);

    let dir = TempDir::new().unwrap();
    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    stop_replica(&mut cluster).await;
    let c = ReplicationCursor::load(dir.path())
        .unwrap()
        .expect("cursor");
    assert_eq!(c.local_sequence, 20);

    // Restart with a cadence that never persists while streaming.
    cluster.replicas.push(
        spawn_replica_on(
            addr,
            dir.path(),
            Some((u64::MAX, Duration::from_secs(3600))),
        )
        .await,
    );
    cluster
        .wait_for_replica_count(1, Duration::from_secs(5))
        .await;
    write_more(&cluster.primary, "b", 50);
    cluster.wait_converged(Duration::from_secs(10)).await;
    assert_eq!(last_seq(&cluster.replicas[0].engine), 70);

    // Crash: no shutdown-time persist.
    let r = cluster.replicas.pop().unwrap();
    r.kill().await;
    cluster
        .wait_for_replica_count(0, Duration::from_secs(5))
        .await;
    let c = ReplicationCursor::load(dir.path())
        .unwrap()
        .expect("cursor");
    assert_eq!(
        c.local_sequence, 20,
        "cursor must lag the WAL after a crash"
    );

    // More writes while down, then restart with the default policy.
    write_more(&cluster.primary, "c", 10);
    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    assert_eq!(last_seq(&cluster.replicas[0].engine), 80);

    cluster.shutdown();
}

#[tokio::test]
async fn no_cursor_replica_catches_up_by_sequence() {
    let mut cluster = Cluster::spawn(0).await;
    let addr = cluster.primary.addr;
    cluster
        .primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_more(&cluster.primary, "a", 20);

    let dir = TempDir::new().unwrap();
    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    stop_replica(&mut cluster).await;
    std::fs::remove_file(ReplicationCursor::path(dir.path())).unwrap();

    write_more(&cluster.primary, "b", 20);
    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    assert_eq!(last_seq(&cluster.replicas[0].engine), 41);

    cluster.shutdown();
}

#[tokio::test]
async fn no_cursor_replica_rejected_when_history_compacted() {
    let mut cluster = Cluster {
        primary: spawn_primary(4096).await,
        replicas: Vec::new(),
    };
    let addr = cluster.primary.addr;
    write_entries(&cluster.primary);

    let dir = TempDir::new().unwrap();
    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    stop_replica(&mut cluster).await;
    std::fs::remove_file(ReplicationCursor::path(dir.path())).unwrap();

    write_more(&cluster.primary, "d", 300);
    compact(&cluster.primary);
    let earliest = cluster
        .primary
        .engine
        .wal()
        .earliest_sequence()
        .unwrap()
        .unwrap();
    assert!(
        earliest > 302,
        "compaction must pass the replica's next sequence"
    );

    let replica = spawn_replica_on(addr, dir.path(), None).await;
    let start = Instant::now();
    while replica.client.halted().is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "replica never halted"
        );
        assert_eq!(
            cluster.primary.manager.connected_replica_count(),
            0,
            "a replica whose history was compacted must be rejected"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(cluster.primary.manager.connected_replica_count(), 0);
    assert_eq!(last_seq(&replica.engine), 301, "nothing may be applied");
    replica.stop().await;

    cluster.shutdown();
}

#[tokio::test]
async fn replica_halts_on_offset_too_old() {
    let mut cluster = Cluster {
        primary: spawn_primary(4096).await,
        replicas: Vec::new(),
    };
    let addr = cluster.primary.addr;
    write_entries(&cluster.primary);

    let dir = TempDir::new().unwrap();
    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    stop_replica(&mut cluster).await;
    std::fs::remove_file(ReplicationCursor::path(dir.path())).unwrap();

    write_more(&cluster.primary, "d", 300);
    compact(&cluster.primary);

    let replica = spawn_replica_on(addr, dir.path(), None).await;
    let start = Instant::now();
    while replica.client.halted().is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "replica never halted"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let reason = replica.client.halted().unwrap();
    assert!(reason.contains("OFFSET_TOO_OLD"), "reason: {reason}");
    let err = replica.metrics.check_health().unwrap_err();
    assert!(err.contains("OFFSET_TOO_OLD"), "health: {err}");
    assert!(String::from_utf8(replica.metrics.encode())
        .unwrap()
        .contains("rstmdb_replication_halted 1"));

    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(cluster.primary.manager.connected_replica_count(), 0);
    assert!(replica.client.halted().is_some());
    replica.stop().await;

    cluster.shutdown();
}

/// A replica with a persisted cursor whose history was compacted halts on
/// the exact offset check, not the sequence fallback.
#[tokio::test]
async fn replica_with_cursor_halts_on_offset_too_old() {
    let mut cluster = Cluster {
        primary: spawn_primary(4096).await,
        replicas: Vec::new(),
    };
    let addr = cluster.primary.addr;
    write_entries(&cluster.primary);

    let dir = TempDir::new().unwrap();
    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    stop_replica(&mut cluster).await;
    let cursor = ReplicationCursor::load(dir.path())
        .unwrap()
        .expect("clean shutdown must persist the replica cursor");

    write_more(&cluster.primary, "d", 300);
    compact(&cluster.primary);
    let earliest = cluster
        .primary
        .engine
        .wal()
        .segment_ids()
        .first()
        .copied()
        .unwrap();
    assert!(WalOffset::from_u64(cursor.primary_offset).segment_id() < earliest);

    let replica = spawn_replica_on(addr, dir.path(), None).await;
    let reason = wait_halted(&replica).await;
    assert!(reason.contains("OFFSET_TOO_OLD"), "reason: {reason}");
    assert!(
        reason.contains(&format!("WAL offset {}", cursor.primary_offset)),
        "must be refused by the offset check: {reason}"
    );
    assert_eq!(last_seq(&replica.engine), 301, "nothing may be applied");
    assert_eq!(cluster.primary.manager.connected_replica_count(), 0);
    replica.stop().await;

    cluster.shutdown();
}

/// Waits up to 5 s for the replica client to halt and returns the reason.
async fn wait_halted(replica: &ReplicaNode) -> String {
    let start = Instant::now();
    loop {
        if let Some(reason) = replica.client.halted() {
            return reason;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "replica never halted"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A halted replica must not look caught up: REPLICATION_STATUS carries the
/// halt reason and the lag against the primary that rejected it.
#[tokio::test]
async fn halted_replica_status_reports_halt_and_lag() {
    let mut cluster = Cluster {
        primary: spawn_primary(4096).await,
        replicas: Vec::new(),
    };
    let addr = cluster.primary.addr;
    write_entries(&cluster.primary);

    let dir = TempDir::new().unwrap();
    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    stop_replica(&mut cluster).await;
    std::fs::remove_file(ReplicationCursor::path(dir.path())).unwrap();

    write_more(&cluster.primary, "d", 300);
    compact(&cluster.primary);

    let replica = spawn_replica_on(addr, dir.path(), None).await;
    wait_halted(&replica).await;

    let primary_seq = last_seq(&cluster.primary.engine);
    assert_eq!(replica.client.primary_sequence(), primary_seq);
    assert!(replica.client.lag_entries() > 0);

    let handler = CommandHandler::new(replica.engine.clone());
    handler.set_replica_client(replica.client.clone());
    let mut session = Session::new(([127, 0, 0, 1], 12345).into(), false);
    let resp = handler.handle(
        &mut session,
        &Request::new("1", Operation::ReplicationStatus),
    );
    let status = resp.result.expect("status result");
    assert_eq!(status["role"], "replica");
    let halted = status["halted"].as_str().expect("halted must be a string");
    assert!(halted.contains("OFFSET_TOO_OLD"), "halted: {halted}");
    assert_eq!(status["primary_sequence"], primary_seq);
    assert!(status["lag_entries"].as_u64().unwrap() > 0, "{status}");

    replica.stop().await;
    cluster.shutdown();
}

/// The primary refuses a resume offset past its own WAL head: the cursor was
/// recorded against a different primary (e.g. before a failover).
#[tokio::test]
async fn primary_rejects_cursor_ahead_of_head() {
    let primary = spawn_primary(4096).await;
    write_entries(&primary);

    let ahead = WalOffset::new(1000, 0).as_u64();
    let probe =
        probe_replication_stream_from(primary.addr, None, 1, ahead, Duration::from_millis(500))
            .await;
    assert_eq!(probe.sync_ok, Some(false));
    assert_eq!(probe.sync_code.as_deref(), Some("CURSOR_AHEAD_OF_PRIMARY"));
    assert!(probe.sync_error.is_some());
    assert!(probe.entries.is_empty());
}

/// A no-cursor replica whose sequence is ahead of the primary's head (the
/// primary lost its tail, or the replica has another history) is refused.
#[tokio::test]
async fn primary_rejects_sequence_ahead_of_head() {
    let primary = spawn_primary(4096).await;
    write_entries(&primary);
    let primary_last = last_seq(&primary.engine);

    let probe = probe_replication_stream_from(
        primary.addr,
        None,
        primary_last + 10,
        0,
        Duration::from_millis(500),
    )
    .await;
    assert_eq!(probe.sync_ok, Some(false));
    assert_eq!(probe.sync_code.as_deref(), Some("CURSOR_AHEAD_OF_PRIMARY"));
    assert!(probe.sync_error.is_some());
    assert!(probe.entries.is_empty());
}

#[tokio::test]
async fn sequence_equal_to_head_is_accepted() {
    let primary = spawn_primary(4096).await;
    write_entries(&primary);
    let primary_last = last_seq(&primary.engine);

    let probe = probe_replication_stream_from(
        primary.addr,
        None,
        primary_last,
        0,
        Duration::from_millis(500),
    )
    .await;
    assert_eq!(probe.sync_ok, Some(true));
    assert_eq!(probe.sync_code, None);
}

/// `latest_offset()` is where the next record will be written, so no record
/// exists there yet: a resume offset equal to it is as foreign as one past
/// it. Accepting it would make the replica drop the next write as a
/// duplicate.
#[tokio::test]
async fn primary_rejects_cursor_equal_to_head() {
    let primary = spawn_primary(4 * 1024 * 1024).await;
    write_entries(&primary);
    let wal = primary.engine.wal();
    let head = wal.latest_offset().unwrap().as_u64();
    assert!(wal
        .read_from(WalOffset::from_u64(head), None)
        .unwrap()
        .is_empty());

    let probe = probe_replication_stream_from(
        primary.addr,
        None,
        last_seq(&primary.engine),
        head,
        Duration::from_millis(500),
    )
    .await;

    write_more(&primary, "next", 1);
    let next = wal.read_from(WalOffset::from_u64(head), None).unwrap();
    assert_eq!(
        next.first().unwrap().1.as_u64(),
        head,
        "next write lands at head"
    );

    assert_eq!(probe.sync_ok, Some(false));
    assert_eq!(probe.sync_code.as_deref(), Some("CURSOR_AHEAD_OF_PRIMARY"));
}

/// A replica re-pointed at a new primary with a cursor from the old one,
/// beyond the new primary's head, halts instead of dropping the new
/// primary's writes as duplicates.
#[tokio::test]
async fn replica_halts_when_cursor_ahead_of_primary() {
    let mut cluster = Cluster {
        primary: spawn_primary(4 * 1024 * 1024).await,
        replicas: Vec::new(),
    };
    let addr = cluster.primary.addr;
    write_entries(&cluster.primary);

    let dir = TempDir::new().unwrap();
    cluster
        .replicas
        .push(spawn_replica_on(addr, dir.path(), None).await);
    converge_exactly(&cluster).await;
    stop_replica(&mut cluster).await;
    let c = ReplicationCursor::load(dir.path())
        .unwrap()
        .expect("cursor");

    // A different primary with a much shorter WAL.
    let other = spawn_primary(4 * 1024 * 1024).await;
    other
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_more(&other, "n", 3);
    assert!(other.engine.wal().latest_offset().unwrap().as_u64() < c.primary_offset);

    let replica = spawn_replica_on(other.addr, dir.path(), None).await;
    let reason = wait_halted(&replica).await;
    assert!(
        reason.contains("CURSOR_AHEAD_OF_PRIMARY"),
        "reason: {reason}"
    );
    assert!(
        reason.contains("replication_cursor.json"),
        "reason: {reason}"
    );
    assert_eq!(other.manager.connected_replica_count(), 0);
    assert_eq!(last_seq(&replica.engine), 301, "nothing may be applied");
    replica.stop().await;

    let _ = other.shutdown_tx.send(());
    cluster.shutdown();
}

/// Copies the regular files of `src` into `dst` (a backup restore stand-in).
fn copy_dir_files(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            std::fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
        }
    }
}

/// The documented recovery for `OFFSET_TOO_OLD`: restore a primary backup
/// (snapshots + compacted WAL) into the replica's data dir. The replica must
/// recover the snapshotted state, not just the WAL tail, and then catch up.
#[tokio::test]
async fn replica_seeded_from_primary_backup_recovers_snapshots() {
    let mut cluster = Cluster {
        primary: spawn_primary(4096).await,
        replicas: Vec::new(),
    };
    let addr = cluster.primary.addr;
    write_entries(&cluster.primary);
    // Move every instance past its create so compaction can drop the creates.
    for i in 0..300 {
        cluster
            .primary
            .engine
            .apply_event(&format!("c-{i}"), "PAY", json!({}), None, None, None, None)
            .unwrap();
    }

    // Primary backup: snapshot everything, compact, copy snapshots + WAL.
    let primary_snaps = TempDir::new().unwrap();
    let store = rstmdb_storage::SnapshotStore::open(primary_snaps.path()).unwrap();
    let pass = rstmdb_server::compaction::snapshot_and_compact(
        &cluster.primary.engine,
        &store,
        rstmdb_server::compaction::SnapshotMode::Changed,
        || None,
    )
    .unwrap();
    assert!(pass.segments_deleted >= 1, "compaction must delete history");

    let data = TempDir::new().unwrap();
    let wal_dir = data.path().join("wal");
    let snap_dir = data.path().join("snapshots");
    copy_dir_files(cluster.primary._wal_dir.path(), &wal_dir);
    copy_dir_files(primary_snaps.path(), &snap_dir);

    write_more(&cluster.primary, "after", 20);

    cluster.replicas.push(
        Cluster::spawn_replica_with(
            addr,
            ReplicaOpts {
                wal_dir: Some(wal_dir.clone()),
                snapshots_dir: Some(snap_dir.clone()),
                ..Default::default()
            },
        )
        .await,
    );
    converge_exactly(&cluster).await;
    assert!(cluster.replicas[0].client.halted().is_none());
    assert_eq!(cluster.replicas[0].engine.instance_count(), 320);

    // Restart on the same data dir: snapshots + local WAL still recover.
    stop_replica(&mut cluster).await;
    write_more(&cluster.primary, "later", 5);
    cluster.replicas.push(
        Cluster::spawn_replica_with(
            addr,
            ReplicaOpts {
                wal_dir: Some(wal_dir),
                snapshots_dir: Some(snap_dir),
                ..Default::default()
            },
        )
        .await,
    );
    converge_exactly(&cluster).await;
    assert_eq!(cluster.replicas[0].engine.instance_count(), 325);

    cluster.shutdown();
}
