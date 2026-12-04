//! The primary tracks every connected replica's acknowledged WAL position so
//! compaction can stop below the slowest one — including replicas still
//! catching up, before they join the live fan-out.

mod common;

use common::{order_machine_def, probe_replication_stream_from, Cluster, PrimaryNode, PrimaryOpts};
use rstmdb_protocol::Encoder;
use rstmdb_server::replication::ReplicationMessage;
use rstmdb_wal::WalOffset;
use serde_json::json;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

async fn spawn_primary() -> PrimaryNode {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    drop(listener);
    Cluster::spawn_primary_with(addr, PrimaryOpts::default()).await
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

/// Once a real replica converges, the floor is its acknowledged offset.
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
    let mut cluster = Cluster::spawn(1).await;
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
/// floor — well before the write timeout (10 s) would.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evicted_stuck_replica_releases_floor() {
    let primary = spawn_primary().await;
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
/// must end it and release the floor.
#[tokio::test]
async fn stalled_catchup_releases_floor() {
    let primary = spawn_primary().await;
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
    assert!(
        wait_for(Duration::from_secs(15), || mgr.compaction_floor().is_none()).await,
        "floor still {:?} for a connection stalled in catch-up",
        mgr.compaction_floor()
    );
}
