//! The primary tracks every connected replica's acknowledged WAL position so
//! compaction can stop below the slowest one — including replicas still
//! catching up, before they join the live fan-out.

mod common;

use common::{
    order_machine_def, probe_replication_stream_from, Cluster, PrimaryNode, PrimaryOpts,
    ReplicaNode, ReplicaOpts,
};
use rstmdb_protocol::{Encoder, Operation, Request};
use rstmdb_server::config::AuthConfig;
use rstmdb_server::replication::{ReplicationCursor, ReplicationMessage};
use rstmdb_server::{CommandHandler, Session};
use rstmdb_wal::WalOffset;
use serde_json::json;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

async fn spawn_primary() -> PrimaryNode {
    spawn_primary_opts(PrimaryOpts::default()).await
}

async fn spawn_primary_opts(opts: PrimaryOpts) -> PrimaryNode {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    drop(listener);
    Cluster::spawn_primary_with(addr, opts).await
}

/// Primary options with no disconnect grace window: a replica's floor is
/// released the moment its connection ends.
fn no_retention() -> PrimaryOpts {
    PrimaryOpts {
        disconnect_retention_secs: 0,
        ..Default::default()
    }
}

/// Writes `n` instances whose context carries `pad` bytes of filler.
fn write_padded(primary: &PrimaryNode, prefix: &str, n: usize, pad: usize) {
    let filler = "x".repeat(pad);
    for i in 0..n {
        primary
            .engine
            .create_instance(
                &format!("{prefix}-{i}"),
                "order",
                1,
                json!({ "i": i, "pad": filler }),
                None,
            )
            .unwrap();
    }
}

/// Offsets of every entry in the primary's WAL, in disk order.
fn wal_offsets(primary: &PrimaryNode) -> Vec<u64> {
    primary
        .engine
        .wal()
        .read_from(WalOffset::from_u64(0), None)
        .unwrap()
        .into_iter()
        .map(|(_, o, _)| o.as_u64())
        .collect()
}

/// Polls `cond` every 10 ms until it holds or `timeout` elapses.
async fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if cond() {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Opens a raw replication connection from offset 0 that never reads and
/// never acks, so the primary's catch-up stalls on TCP backpressure.
async fn stalled_replica(addr: SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let auth = ReplicationMessage::ReplicateAuth {
        auth_token: None,
        last_sequence: 0,
        last_primary_offset: 0,
        persisted_offset: None,
    };
    stream
        .write_all(&Encoder::encode_raw(&auth.to_bytes().unwrap()))
        .await
        .unwrap();
    stream
}

/// Enough history (~24 MB) that catch-up cannot fit in loopback socket buffers.
fn write_large_history(primary: &PrimaryNode) {
    primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_padded(primary, "big", 3000, 8 * 1024);
}

#[tokio::test]
async fn compaction_floor_none_without_replicas() {
    let primary = spawn_primary().await;
    primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_padded(&primary, "a", 10, 0);
    assert_eq!(primary.manager.compaction_floor(), None);
}

/// A replica still in catch-up (not yet in the fan-out map) pins the floor at
/// its handshake position: 0 for a fresh replica, i.e. keep everything.
#[tokio::test]
async fn replica_registered_during_catchup_pins_floor() {
    let primary = spawn_primary().await;
    write_large_history(&primary);

    let _conn = stalled_replica(primary.addr).await;
    let mgr = primary.manager.clone();
    assert!(
        wait_for(Duration::from_secs(5), || mgr.compaction_floor() == Some(0)).await,
        "catching-up replica must pin the floor at 0, got {:?}",
        mgr.compaction_floor()
    );
    // Still catching up: not in the fan-out map.
    assert_eq!(mgr.connected_replica_count(), 0);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(mgr.compaction_floor(), Some(0));
    assert_eq!(mgr.connected_replica_count(), 0);
}

/// Once a real replica converges, the floor reaches its position: the
/// persisted cursor, which an idle replica reports to the primary within its
/// persist cadence (it trails the ACKs by at most that).
#[tokio::test]
async fn floor_follows_acks() {
    let cluster = Cluster::spawn(1).await;
    let primary = &cluster.primary;
    primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_padded(primary, "a", 50, 0);
    cluster.wait_converged(Duration::from_secs(5)).await;

    let offsets = wal_offsets(primary);
    let first = *offsets.first().unwrap();
    let last = *offsets.last().unwrap();
    let mgr = primary.manager.clone();
    assert!(
        wait_for(Duration::from_secs(5), || mgr.compaction_floor()
            == Some(last))
        .await,
        "floor {:?} should reach the last acked offset {}",
        mgr.compaction_floor(),
        last
    );
    assert!(mgr.compaction_floor().unwrap() >= first);

    // More writes move it forward.
    write_padded(primary, "b", 20, 0);
    let last = *wal_offsets(primary).last().unwrap();
    assert!(
        wait_for(Duration::from_secs(5), || mgr.compaction_floor()
            == Some(last))
        .await,
        "floor {:?} should follow acks to {}",
        mgr.compaction_floor(),
        last
    );
    cluster.shutdown();
}

#[tokio::test]
async fn floor_released_on_every_disconnect_path() {
    let mut cluster = Cluster::spawn_with(1, no_retention()).await;
    let mgr = cluster.primary.manager.clone();
    write_large_history(&cluster.primary);
    cluster.wait_converged(Duration::from_secs(10)).await;
    assert!(mgr.compaction_floor().is_some());

    // 1. Clean replica shutdown.
    cluster.replicas.pop().unwrap().stop().await;
    assert!(
        wait_for(Duration::from_secs(2), || mgr.compaction_floor().is_none()).await,
        "floor still {:?} after replica shutdown",
        mgr.compaction_floor()
    );

    // 2. Connection closed mid-catch-up.
    let conn = stalled_replica(cluster.primary.addr).await;
    assert!(
        wait_for(Duration::from_secs(5), || mgr.compaction_floor() == Some(0)).await,
        "stalled replica never registered"
    );
    assert_eq!(
        mgr.connected_replica_count(),
        0,
        "should still be catching up"
    );
    drop(conn);
    assert!(
        wait_for(Duration::from_secs(2), || mgr.compaction_floor().is_none()).await,
        "floor still {:?} after catch-up failure",
        mgr.compaction_floor()
    );

    // 3. Rejected handshakes never pin anything.
    let ahead = WalOffset::new(100_000, 0).as_u64();
    let probe = probe_replication_stream_from(
        cluster.primary.addr,
        None,
        1,
        ahead,
        Duration::from_millis(300),
    )
    .await;
    assert_eq!(probe.sync_code.as_deref(), Some("CURSOR_AHEAD_OF_PRIMARY"));
    assert_eq!(mgr.compaction_floor(), None);

    cluster.shutdown();
}

/// A replica that finished catch-up, joined the fan-out, then stopped reading:
/// its writer parks inside a socket write, the channel fills and the tailer
/// evicts it. The eviction itself must end the connection and release the
/// floor, well before the write timeout (10 s) would, and despite the default
/// disconnect retention: the primary dropped this peer, so it gets no grace
/// window (a stuck replica that keeps reconnecting would pin compaction).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evicted_stuck_replica_releases_floor() {
    let primary = spawn_primary().await;
    assert!(primary.manager.config().disconnect_retention_secs > 0);
    primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_padded(&primary, "a", 10, 0);

    // Small history: catch-up fits in socket buffers, so it completes and
    // the connection joins the fan-out without ever being read.
    let _conn = stalled_replica(primary.addr).await;
    let mgr = primary.manager.clone();
    assert!(
        wait_for(Duration::from_secs(5), || mgr.connected_replica_count()
            == 1)
        .await,
        "stalled replica never joined the fan-out"
    );
    assert!(mgr.compaction_floor().is_some());

    // ~40 MB of live writes: more than the socket buffers plus the
    // 4096-entry channel, so the tailer evicts it as slow.
    let writer = {
        let engine = primary.engine.clone();
        tokio::task::spawn_blocking(move || {
            let filler = "x".repeat(8 * 1024);
            for i in 0..5000 {
                engine
                    .create_instance(
                        &format!("live-{i}"),
                        "order",
                        1,
                        json!({ "i": i, "pad": filler }),
                        None,
                    )
                    .unwrap();
            }
        })
    };
    assert!(
        wait_for(Duration::from_secs(10), || mgr.connected_replica_count()
            == 0)
        .await,
        "stuck replica was never evicted"
    );
    let evicted_at = Instant::now();
    assert!(
        wait_for(Duration::from_secs(10), || mgr.compaction_floor().is_none()).await,
        "floor still {:?} after eviction",
        mgr.compaction_floor()
    );
    assert!(
        evicted_at.elapsed() < Duration::from_secs(5),
        "floor released only after {:?} — by the write timeout, not the eviction",
        evicted_at.elapsed()
    );
    writer.await.unwrap();
}

/// A connection that never reads during catch-up stalls the primary's
/// catch-up write; the write timeout (max(3 × heartbeat, 10 s) = 10 s here)
/// must end it and release the floor at once, despite the default disconnect
/// retention.
#[tokio::test]
async fn stalled_catchup_releases_floor() {
    let primary = spawn_primary().await;
    assert!(primary.manager.config().disconnect_retention_secs > 0);
    write_large_history(&primary);

    let _conn = stalled_replica(primary.addr).await;
    let mgr = primary.manager.clone();
    assert!(
        wait_for(Duration::from_secs(5), || mgr.compaction_floor() == Some(0)).await,
        "stalled replica never registered"
    );
    assert_eq!(
        mgr.connected_replica_count(),
        0,
        "should still be catching up"
    );
    // The connection stays open (we hold `_conn`) — only the timeout can end it.
    // The 10 s timer starts once the socket buffers fill, which takes longer
    // under a loaded test run, so allow well over the timeout itself.
    assert!(
        wait_for(Duration::from_secs(30), || mgr.compaction_floor().is_none()).await,
        "floor still {:?} for a connection stalled in catch-up",
        mgr.compaction_floor()
    );
}

// =========================================================================
// End to end: COMPACT on the primary keeps what connected replicas need.
// =========================================================================

/// TCP proxy between a replica and the primary. `pause` stops forwarding
/// primary → replica traffic (the replica stops receiving, so stops acking);
/// `sever` drops every proxied connection so the replica reconnects.
struct Proxy {
    addr: SocketAddr,
    paused: tokio::sync::watch::Sender<bool>,
    generation: tokio::sync::watch::Sender<u64>,
}

impl Proxy {
    async fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (paused, _) = tokio::sync::watch::channel(false);
        let (generation, _) = tokio::sync::watch::channel(0u64);
        let (paused_tx, generation_tx) = (paused.clone(), generation.clone());
        tokio::spawn(async move {
            while let Ok((inbound, _)) = listener.accept().await {
                let Ok(outbound) = TcpStream::connect(upstream).await else {
                    continue;
                };
                let paused = paused_tx.subscribe();
                let mut severed = generation_tx.subscribe();
                severed.mark_unchanged();
                tokio::spawn(async move {
                    let (in_r, in_w) = inbound.into_split();
                    let (out_r, out_w) = outbound.into_split();
                    tokio::select! {
                        _ = pump(in_r, out_w, None) => {}
                        _ = pump(out_r, in_w, Some(paused)) => {}
                        _ = severed.changed() => {}
                    }
                });
            }
        });
        Self {
            addr,
            paused,
            generation,
        }
    }

    fn pause(&self) {
        self.paused.send_replace(true);
    }

    fn resume(&self) {
        self.paused.send_replace(false);
    }

    fn sever(&self) {
        self.generation.send_modify(|g| *g += 1);
    }
}

/// Copies `from` → `to`; while `paused` is set, holds what it read.
async fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    mut paused: Option<tokio::sync::watch::Receiver<bool>>,
) {
    use tokio::io::AsyncReadExt;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if let Some(p) = paused.as_mut() {
            if p.wait_for(|paused| !*paused).await.is_err() {
                return;
            }
        }
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}

async fn spawn_primary_small_segments() -> PrimaryNode {
    spawn_primary_opts(PrimaryOpts {
        segment_size: 4096,
        ..Default::default()
    })
    .await
}

/// Runs COMPACT (force_snapshot) through a command handler wired to the
/// primary's replication manager, as the server does.
fn compact_via_handler(primary: &PrimaryNode, snapshot_dir: &std::path::Path) -> serde_json::Value {
    let store = std::sync::Arc::new(rstmdb_storage::SnapshotStore::open(snapshot_dir).unwrap());
    let handler = CommandHandler::with_snapshot_store_and_auth(
        primary.engine.clone(),
        store,
        &AuthConfig::default(),
    );
    handler.set_replication_manager(primary.manager.clone());
    let mut session = Session::new(([127, 0, 0, 1], 12345).into(), false);
    let resp = handler.handle(
        &mut session,
        &Request::new("compact", Operation::Compact).with_params(json!({ "force_snapshot": true })),
    );
    resp.result.expect("COMPACT must succeed")
}

fn last_seq(engine: &rstmdb_core::StateMachineEngine) -> u64 {
    engine.wal().next_sequence().saturating_sub(1)
}

fn segment_of(offset: u64) -> u64 {
    WalOffset::from_u64(offset).segment_id()
}

async fn spawn_replica_on(upstream: SocketAddr, dir: &std::path::Path) -> ReplicaNode {
    Cluster::spawn_replica_with(
        upstream,
        ReplicaOpts {
            wal_dir: Some(dir.to_path_buf()),
            ..Default::default()
        },
    )
    .await
}

/// A connected replica that stopped acking pins the segment holding its
/// position: COMPACT keeps it, so the replica can still resume from there
/// after a reconnect and converge.
#[tokio::test]
async fn lagging_connected_replica_keeps_its_segments() {
    let primary = spawn_primary_small_segments().await;
    primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_padded(&primary, "a", 20, 0);

    let proxy = Proxy::start(primary.addr).await;
    let replica_dir = TempDir::new().unwrap();
    let cluster = Cluster {
        primary,
        replicas: vec![spawn_replica_on(proxy.addr, replica_dir.path()).await],
    };
    cluster
        .wait_for_replica_count(1, Duration::from_secs(5))
        .await;
    cluster.wait_converged(Duration::from_secs(10)).await;
    // Its acks reached the primary: the floor is its position, not 0.
    let acked = *wal_offsets(&cluster.primary).last().unwrap();
    let mgr = cluster.primary.manager.clone();
    assert!(
        wait_for(Duration::from_secs(5), || mgr.compaction_floor()
            == Some(acked))
        .await,
        "floor {:?} never reached the replica's position {acked}",
        mgr.compaction_floor()
    );

    // The replica stops receiving; the primary keeps writing many segments.
    proxy.pause();
    write_padded(&cluster.primary, "b", 30, 1024);
    let head = *wal_offsets(&cluster.primary).last().unwrap();
    let applied = cluster.replicas[0].client.last_applied_primary_offset();
    assert!(
        segment_of(applied) + 2 <= segment_of(head),
        "replica must be segments behind: applied {applied}, head {head}"
    );
    assert_eq!(mgr.connected_replica_count(), 1);
    assert!(mgr.compaction_floor().is_some());

    let snapshots = TempDir::new().unwrap();
    compact_via_handler(&cluster.primary, snapshots.path());

    // Whatever the replica applied (and so may resume from) is still there.
    let wal = cluster.primary.engine.wal();
    let applied = cluster.replicas[0].client.last_applied_primary_offset();
    assert!(
        wal.check_replication_start(applied, 0).is_ok(),
        "compaction deleted history the connected replica needs: applied {applied}, \
         earliest {:?}",
        wal.earliest_offset()
    );
    // The pass published the floor it used: the replica's acked position.
    let floor = cluster
        .primary
        .metrics
        .replication_compaction_floor_offset
        .get() as u64;
    assert!(
        floor > 0 && floor <= applied,
        "floor gauge {floor}, applied {applied}"
    );
    assert!(wal.earliest_offset().unwrap().segment_id() <= WalOffset::from_u64(floor).segment_id());
    assert!(String::from_utf8(cluster.primary.metrics.encode())
        .unwrap()
        .contains("rstmdb_replication_compaction_floor_offset"));

    // Reconnect from its position (catch-up reads the kept segments).
    proxy.sever();
    proxy.resume();
    cluster.wait_converged(Duration::from_secs(10)).await;
    assert!(cluster.replicas[0].client.halted().is_none());
    assert_eq!(
        last_seq(&cluster.replicas[0].engine),
        last_seq(&cluster.primary.engine)
    );
    cluster.assert_parity();

    // And it keeps following new writes.
    write_padded(&cluster.primary, "c", 10, 0);
    cluster.wait_converged(Duration::from_secs(10)).await;
    cluster.assert_parity();
    cluster.shutdown();
}

/// A replica that shut down caught up, at the last record of its segment,
/// resumes after the primary rolled to a new segment and compaction removed
/// the old one (no replica connected, so no floor).
#[tokio::test]
async fn caught_up_replica_survives_roll_and_compaction_while_down() {
    // No grace window: compaction must be free to pass the stopped replica.
    let primary = spawn_primary_opts(PrimaryOpts {
        segment_size: 4096,
        ..no_retention()
    })
    .await;
    let addr = primary.addr;
    primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_padded(&primary, "a", 10, 512);

    let replica_dir = TempDir::new().unwrap();
    let mut cluster = Cluster {
        primary,
        replicas: vec![spawn_replica_on(addr, replica_dir.path()).await],
    };
    cluster
        .wait_for_replica_count(1, Duration::from_secs(5))
        .await;
    cluster.wait_converged(Duration::from_secs(10)).await;
    let caught_up = WalOffset::from_u64(*wal_offsets(&cluster.primary).last().unwrap());
    let mgr = cluster.primary.manager.clone();
    let floor_gauge = || {
        cluster
            .primary
            .metrics
            .replication_compaction_floor_offset
            .get() as u64
    };
    // While connected and caught up, the replica holds nothing back.
    assert!(
        wait_for(Duration::from_secs(5), || mgr.compaction_floor()
            == Some(caught_up.as_u64()))
        .await
    );
    let snapshots = TempDir::new().unwrap();
    compact_via_handler(&cluster.primary, snapshots.path());
    assert_eq!(floor_gauge(), caught_up.as_u64());

    cluster.replicas.pop().unwrap().stop().await;
    assert!(
        wait_for(Duration::from_secs(5), || mgr.compaction_floor().is_none()).await,
        "floor still {:?} after the replica stopped",
        mgr.compaction_floor()
    );

    // One record larger than a segment: the WAL rolls, leaving the
    // replica's position as the last record of the previous segment.
    write_padded(&cluster.primary, "big", 1, 8 * 1024);
    let head = WalOffset::from_u64(*wal_offsets(&cluster.primary).last().unwrap());
    assert_eq!(head.segment_id(), caught_up.segment_id() + 1);

    let result = compact_via_handler(&cluster.primary, snapshots.path());
    assert!(
        result["segments_deleted"].as_u64().unwrap() >= 1,
        "{result}"
    );
    assert_eq!(
        cluster
            .primary
            .engine
            .wal()
            .earliest_offset()
            .unwrap()
            .segment_id(),
        head.segment_id(),
        "the replica's segment must be gone for this test to mean anything"
    );
    assert_eq!(
        cluster.primary.engine.wal().compacted_through(),
        Some(caught_up.as_u64())
    );
    assert_eq!(floor_gauge(), 0, "no replica connected: floor gauge is 0");

    cluster
        .replicas
        .push(spawn_replica_on(addr, replica_dir.path()).await);
    cluster
        .wait_for_replica_count(1, Duration::from_secs(5))
        .await;
    cluster.wait_converged(Duration::from_secs(10)).await;
    assert!(cluster.replicas[0].client.halted().is_none());
    cluster.assert_parity_after_restart();
    cluster.shutdown();
}

/// A replica that was down while compaction passed its position is refused
/// with OFFSET_TOO_OLD and halts; it is not silently streamed a gap.
#[tokio::test]
async fn disconnected_replica_beyond_compaction_halts() {
    // No grace window: this models a replica down for longer than it.
    let primary = spawn_primary_opts(PrimaryOpts {
        segment_size: 4096,
        ..no_retention()
    })
    .await;
    let addr = primary.addr;
    primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_padded(&primary, "a", 10, 512);

    let replica_dir = TempDir::new().unwrap();
    let mut cluster = Cluster {
        primary,
        replicas: vec![spawn_replica_on(addr, replica_dir.path()).await],
    };
    cluster
        .wait_for_replica_count(1, Duration::from_secs(5))
        .await;
    cluster.wait_converged(Duration::from_secs(10)).await;
    let replica_seq = last_seq(&cluster.replicas[0].engine);
    let caught_up = WalOffset::from_u64(*wal_offsets(&cluster.primary).last().unwrap());
    cluster.replicas.pop().unwrap().stop().await;
    let mgr = cluster.primary.manager.clone();
    assert!(
        wait_for(Duration::from_secs(5), || mgr.compaction_floor().is_none()).await,
        "floor still {:?} after the replica stopped",
        mgr.compaction_floor()
    );

    write_padded(&cluster.primary, "b", 30, 1024);
    let snapshots = TempDir::new().unwrap();
    compact_via_handler(&cluster.primary, snapshots.path());
    let earliest = cluster.primary.engine.wal().earliest_offset().unwrap();
    assert!(
        earliest.segment_id() > caught_up.segment_id() + 1,
        "compaction must pass the replica's position: earliest {earliest:?}, replica {caught_up:?}"
    );

    let replica = spawn_replica_on(addr, replica_dir.path()).await;
    let start = Instant::now();
    let reason = loop {
        if let Some(reason) = replica.client.halted() {
            break reason;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "replica never halted"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(reason.contains("OFFSET_TOO_OLD"), "reason: {reason}");
    assert_eq!(mgr.connected_replica_count(), 0);
    assert_eq!(
        last_seq(&replica.engine),
        replica_seq,
        "nothing may be applied"
    );
    replica.stop().await;
    cluster.shutdown();
}

/// A replica that crashes resumes from its persisted cursor, which can be
/// behind what it ACKed (the cursor is persisted on a cadence). Within the
/// retention window, compaction must keep the segment that cursor points
/// into, so the restarted replica converges instead of halting on
/// `OFFSET_TOO_OLD`. One connection only: a second, cleanly stopped one would
/// keep its own retained floor and mask the bug.
#[tokio::test]
async fn crashed_replica_resumes_from_its_cursor_after_compaction() {
    let primary = spawn_primary_small_segments().await;
    assert!(primary.manager.config().disconnect_retention_secs > 0);
    let addr = primary.addr;
    let replica_dir = TempDir::new().unwrap();
    // The cursor is persisted every 30 consumed entries, never by time.
    let mut cluster = Cluster {
        primary,
        replicas: vec![
            Cluster::spawn_replica_with(
                addr,
                ReplicaOpts {
                    wal_dir: Some(replica_dir.path().to_path_buf()),
                    cursor_persist: Some((30, Duration::from_secs(3600))),
                    ..Default::default()
                },
            )
            .await,
        ],
    };
    cluster
        .wait_for_replica_count(1, Duration::from_secs(5))
        .await;

    // 30 entries (machine + 29 creates): the 30th persists the cursor.
    cluster
        .primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    write_padded(&cluster.primary, "a", 29, 512);
    cluster.wait_converged(Duration::from_secs(10)).await;
    let cursor = ReplicationCursor::load(replica_dir.path())
        .unwrap()
        .expect("the 30th entry must persist the cursor");
    assert_eq!(
        cursor.primary_offset,
        *wal_offsets(&cluster.primary).last().unwrap()
    );

    // 25 more entries: several segments, fewer than 30, so no new persist.
    write_padded(&cluster.primary, "b", 25, 512);
    cluster.wait_converged(Duration::from_secs(10)).await;
    let acked = cluster.replicas[0].client.last_applied_primary_offset();
    assert!(
        segment_of(acked) > segment_of(cursor.primary_offset) + 1,
        "the ACKed position must be segments past the persisted cursor"
    );
    assert_eq!(
        ReplicationCursor::load(replica_dir.path()).unwrap(),
        Some(cursor),
        "the cursor must not have been persisted meanwhile"
    );

    // Crash: the client is aborted, so no cursor is persisted on the way out.
    cluster.replicas.pop().unwrap().kill().await;
    let mgr = cluster.primary.manager.clone();
    assert!(
        wait_for(Duration::from_secs(5), || mgr.connected_replica_count()
            == 0)
        .await,
        "the primary never saw the replica go"
    );

    let snapshots = TempDir::new().unwrap();
    let result = compact_via_handler(&cluster.primary, snapshots.path());
    assert!(
        result["segments_deleted"].as_u64().unwrap() >= 1,
        "compaction must delete something for this test to mean anything: {result}"
    );
    let earliest = cluster.primary.engine.wal().earliest_offset().unwrap();
    assert!(
        earliest.segment_id() <= segment_of(cursor.primary_offset),
        "compaction deleted segment {} that the crashed replica resumes from (earliest now {})",
        segment_of(cursor.primary_offset),
        earliest.segment_id()
    );

    // The restarted replica resumes from its cursor and converges.
    cluster
        .replicas
        .push(spawn_replica_on(addr, replica_dir.path()).await);
    cluster
        .wait_for_replica_count(1, Duration::from_secs(5))
        .await;
    cluster.wait_converged(Duration::from_secs(10)).await;
    assert!(cluster.replicas[0].client.halted().is_none());
    cluster.shutdown();
}
