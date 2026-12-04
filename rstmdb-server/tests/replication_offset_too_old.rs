//! A replica asking for WAL history that compaction already deleted must be
//! refused with `OFFSET_TOO_OLD` instead of silently receiving a gapped stream.

mod common;

use common::{order_machine_def, probe_replication_stream_from, Cluster, PrimaryNode, PrimaryOpts};
use rstmdb_wal::WalOffset;
use serde_json::json;
use std::net::SocketAddr;
use std::time::Duration;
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
