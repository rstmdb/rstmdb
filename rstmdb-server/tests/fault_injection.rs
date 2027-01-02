//! Fault injection in the snapshot store during compaction (#30). Run with
//! `--features failpoints`.
//!
//! Every snapshot-store fail point, failing on its n-th use while writes and
//! snapshot/compaction passes interleave: after a restart the state is
//! exactly what the engine held in memory. The WAL itself never fails here,
//! so every write's outcome is known; WAL faults are covered in rstmdb-wal.
#![cfg(feature = "failpoints")]

use fail::FailScenario;
use rstmdb_core::{RecoveryState, StateMachineEngine};
use rstmdb_server::compaction::{snapshot_and_compact, SnapshotMode};
use rstmdb_server::tombstones::TombstoneSweeper;
use rstmdb_storage::{failpoint, SnapshotStore};
use rstmdb_wal::{FsyncPolicy, WalConfig};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

fn open(dir: &Path, recovery: RecoveryState) -> Arc<StateMachineEngine> {
    // No power loss is simulated, so fsyncs only cost time.
    open_with(dir, recovery, FsyncPolicy::Never)
}

fn open_with(dir: &Path, recovery: RecoveryState, fsync: FsyncPolicy) -> Arc<StateMachineEngine> {
    let config = WalConfig::new(dir.join("wal"))
        .with_segment_size(2048)
        .with_fsync_policy(fsync);
    Arc::new(StateMachineEngine::new_with_recovery(config, recovery).unwrap())
}

fn reopen(dir: &Path) -> Arc<StateMachineEngine> {
    let store = SnapshotStore::open(dir.join("snapshots")).unwrap();
    open(dir, store.load_recovery_state().unwrap())
}

/// Instances, their idempotency records and machines; not the wall-clock
/// `created_at`/`updated_at`.
fn state(engine: &StateMachineEngine) -> Value {
    let mut instances: Vec<Value> = engine
        .instances_for_snapshot()
        .into_iter()
        .map(|(instance, keys)| {
            let mut v = serde_json::to_value(&instance).unwrap();
            let obj = v.as_object_mut().unwrap();
            obj.remove("created_at");
            obj.remove("updated_at");
            json!({ "instance": v, "idempotency": keys })
        })
        .collect();
    instances.sort_by(|a, b| {
        a["instance"]["id"]
            .as_str()
            .cmp(&b["instance"]["id"].as_str())
    });
    let mut machines: Vec<_> = engine.list_machines().into_iter().collect();
    machines.sort();
    json!({ "machines": machines, "instances": instances })
}

fn machine() -> Value {
    json!({
        "states": ["a", "b"],
        "initial": "a",
        "transitions": [
            {"from": "a", "event": "GO", "to": "b"},
            {"from": "b", "event": "BACK", "to": "a"}
        ]
    })
}

/// Writes, deletes and re-creates, with a snapshot/compaction pass and a
/// tombstone sweep (which deletes snapshot files) every few steps. Returns
/// how many passes failed.
fn workload(engine: &Arc<StateMachineEngine>, store: &Arc<SnapshotStore>) -> usize {
    let sweeper = TombstoneSweeper::new(engine.clone(), 1)
        .with_snapshot_store(store.clone(), Arc::new(parking_lot::Mutex::new(())));
    let mut failed_passes = 0;
    for step in 0..40 {
        let id = format!("i{}", step % 7);
        let _ = engine.create_instance(&id, "m", 1, json!({"step": step}), None);
        let event = if step % 2 == 0 { "GO" } else { "BACK" };
        let _ = engine.apply_event(
            &id,
            event,
            json!({"n": step}),
            None,
            None,
            None,
            Some(&format!("k{step}")),
        );
        if step % 11 == 10 {
            let _ = engine.delete_instance(&id, None);
        }
        if step % 5 == 4 {
            let mode = if step % 3 == 0 {
                SnapshotMode::MissingOnly
            } else {
                SnapshotMode::Changed
            };
            if snapshot_and_compact(engine, store, mode, || None).is_err() {
                failed_passes += 1;
            }
            // Every tombstone is past a 1 s retention at this clock.
            sweeper.sweep_once(i64::MAX / 2);
        }
    }
    failed_passes
}

#[test]
fn restart_after_snapshot_store_fault_matches_memory() {
    let scenario = FailScenario::setup();
    for &point in failpoint::ALL {
        for nth in 0..8 {
            for action in ["return", "return(partial)"] {
                if action == "return(partial)" && point != failpoint::ATOMIC_WRITE {
                    continue;
                }
                let label = format!("{point} ({nth}*off->{action})");
                let tmp = tempfile::TempDir::new().unwrap();
                let store = Arc::new(SnapshotStore::open(tmp.path().join("snapshots")).unwrap());
                let engine = open(tmp.path(), RecoveryState::default());
                engine.put_machine("m", 1, &machine()).unwrap();

                fail::cfg(point, &format!("{nth}*off->1*{action}")).unwrap();
                let failed = workload(&engine, &store);
                fail::remove(point);

                // Restart straight after the fault: a later clean pass would
                // rewrite the index and hide a store left inconsistent.
                let before = state(&engine);
                drop(engine);
                drop(store);
                let engine = reopen(tmp.path());
                assert_eq!(state(&engine), before, "{label}: {failed} failed passes");

                // With the fault gone, passes succeed again.
                let store = Arc::new(SnapshotStore::open(tmp.path().join("snapshots")).unwrap());
                snapshot_and_compact(&engine, &store, SnapshotMode::Changed, || None)
                    .unwrap_or_else(|e| panic!("{label}: pass after the fault: {e}"));
            }
        }
    }
    for &point in failpoint::ALL {
        assert!(
            rstmdb_wal::failpoint::fired(point) > 0,
            "{point} never fired"
        );
    }
    scenario.teardown();
}

/// A failed WAL fsync reaches clients as a non-retryable `WAL_IO_ERROR`, and
/// the server refuses every later write (and reports it in INFO) instead of
/// acknowledging on top of pages the kernel may have dropped.
#[tokio::test]
async fn failed_fsync_is_reported_and_refuses_later_writes() {
    use rstmdb_client::{Client, ClientError, ConnectionConfig};
    use rstmdb_protocol::ErrorCode;
    use rstmdb_server::{Server, ServerConfig};

    let scenario = FailScenario::setup();
    let tmp = tempfile::TempDir::new().unwrap();
    let engine = open_with(
        tmp.path(),
        RecoveryState::default(),
        FsyncPolicy::EveryWrite,
    );
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let server = Arc::new(
        Server::with_snapshots(
            ServerConfig::new(addr),
            engine.clone(),
            tmp.path().join("snapshots"),
        )
        .unwrap(),
    );
    let run = {
        let server = server.clone();
        tokio::spawn(async move {
            let _ = server.run().await;
        })
    };
    while tokio::net::TcpStream::connect(addr).await.is_err() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let client = Client::new(ConnectionConfig::new(addr));
    client.connect().await.unwrap();
    let conn = client.connection();
    tokio::spawn(async move {
        let _ = conn.read_loop().await;
    });

    client.put_machine("m", 1, machine()).await.unwrap();
    fail::cfg(rstmdb_wal::failpoint::SEGMENT_SYNC, "1*return").unwrap();
    for attempt in ["the failed fsync", "a later write"] {
        match client
            .create_instance("m", 1, Some("i"), None, None)
            .await
            .expect_err(attempt)
        {
            ClientError::ServerError {
                code, retryable, ..
            } => {
                assert_eq!(code, ErrorCode::WalIoError, "{attempt}");
                assert!(!retryable, "{attempt}: retrying cannot succeed");
            }
            other => panic!("{attempt}: {other:?}"),
        }
    }
    fail::remove(rstmdb_wal::failpoint::SEGMENT_SYNC);
    let info = client.info().await.unwrap();
    assert_eq!(info["wal"]["writable"], json!(false), "{info}");

    server.shutdown();
    let _ = run.await;
    scenario.teardown();
}

/// Under `every_write` a write waits for an fsync. Writers waiting on one
/// must not hold the runtime's workers (#59): with every worker in such a
/// write, the server stopped answering anything until the fsync ended, and
/// no more writers could join the group fsync.
#[test]
fn writes_waiting_for_fsync_do_not_starve_the_runtime() {
    use rstmdb_protocol::message::{Operation, Request};
    use rstmdb_server::handler::CommandHandler;
    use rstmdb_server::session::Session;

    let scenario = FailScenario::setup();
    let tmp = tempfile::TempDir::new().unwrap();
    let engine = open_with(
        tmp.path(),
        RecoveryState::default(),
        FsyncPolicy::EveryWrite,
    );
    engine.put_machine("m", 1, &machine()).unwrap();
    let handler = Arc::new(CommandHandler::new(engine));
    let session = || Session::new("127.0.0.1:1".parse().unwrap(), false);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    fail::cfg(rstmdb_wal::failpoint::SEGMENT_SYNC, "pause").unwrap();
    for i in 0..4 {
        let h = handler.clone();
        rt.spawn(async move {
            h.handle(
                &mut session(),
                &Request::new(i.to_string(), Operation::CreateInstance).with_params(json!({
                    "machine": "m",
                    "version": 1,
                    "instance_id": format!("i-{i}"),
                })),
            );
        });
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    let (tx, rx) = std::sync::mpsc::channel();
    let h = handler.clone();
    rt.spawn(async move {
        let _ = tx.send(
            h.handle(&mut session(), &Request::new("p", Operation::Ping))
                .is_ok(),
        );
    });
    let pinged = rx.recv_timeout(std::time::Duration::from_secs(2));
    fail::remove(rstmdb_wal::failpoint::SEGMENT_SYNC);
    rt.shutdown_timeout(std::time::Duration::from_secs(10));
    assert_eq!(
        pinged,
        Ok(true),
        "PING got no answer while writes waited for an fsync"
    );
    scenario.teardown();
}
