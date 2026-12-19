//! Tombstone retention (#32): replicas purge their own replicated tombstones,
//! and a purged id behaves as if it never existed at the command layer.

mod common;

use common::{order_machine_def, Cluster};
use rstmdb_core::StateMachineEngine;
use rstmdb_protocol::{Operation, Request, Response};
use rstmdb_server::{CommandHandler, Session, TombstoneSweeper};
use rstmdb_wal::{FsyncPolicy, WalConfig};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

#[tokio::test]
async fn replica_purges_replicated_tombstone() {
    let cluster = Cluster::spawn(1).await;
    let primary = &cluster.primary;
    primary
        .engine
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    primary
        .engine
        .create_instance("o1", "order", 1, json!({}), None)
        .unwrap();
    primary.engine.delete_instance("o1", None).unwrap();
    cluster.wait_converged(Duration::from_secs(10)).await;

    let replica = &cluster.replicas[0];
    assert!(
        replica.engine.contains_instance("o1"),
        "replica must hold the replicated tombstone"
    );

    let result =
        TombstoneSweeper::new(replica.engine.clone(), 1).sweep_once(rstmdb_core::now_ms() + 2000);
    assert_eq!(result.purged, 1);
    assert!(
        !replica.engine.contains_instance("o1"),
        "replica sweep must drop the expired tombstone"
    );

    cluster.shutdown();
}

fn deleted_at(engine: &StateMachineEngine, id: &str) -> Option<i64> {
    engine
        .instances_for_snapshot()
        .into_iter()
        .map(|(i, _)| i)
        .find(|i| i.id == id)
        .and_then(|i| i.deleted_at)
}

/// Ids purged on one side only, then re-created on the primary, converge:
/// `p` was purged on the primary while the replica still holds its
/// tombstone, `r` on the replica while the primary still holds it. Replicas
/// also take the primary's delete time.
#[tokio::test]
async fn recreate_after_purge_converges_on_replica() {
    let cluster = Cluster::spawn(1).await;
    let primary = &cluster.primary.engine;
    let replica = &cluster.replicas[0].engine;
    primary
        .put_machine("order", 1, &order_machine_def())
        .unwrap();
    for id in ["p", "r", "keep"] {
        primary
            .create_instance(id, "order", 1, json!({"gen": 1}), None)
            .unwrap();
    }
    primary.delete_instance("p", None).unwrap();
    primary.delete_instance("r", None).unwrap();
    cluster.wait_converged(Duration::from_secs(10)).await;
    for id in ["p", "r"] {
        assert_eq!(deleted_at(replica, id), deleted_at(primary, id));
    }

    // Purge `p` on the primary only and `r` on the replica only.
    assert_eq!(primary.purge_tombstone_ids(&["p".to_string()], i64::MAX), 1);
    assert_eq!(replica.purge_tombstone_ids(&["r".to_string()], i64::MAX), 1);

    for id in ["p", "r"] {
        primary
            .create_instance(id, "order", 1, json!({"gen": 2}), None)
            .unwrap();
        primary
            .apply_event(id, "PAY", json!({}), None, None, None, None)
            .unwrap();
    }
    cluster.wait_converged(Duration::from_secs(10)).await;
    cluster.assert_parity();
    for id in ["p", "r"] {
        let inst = replica.get_instance(id).unwrap();
        assert!(!inst.is_deleted(), "{id} still a tombstone on the replica");
        assert_eq!(inst.ctx["gen"], 2);
        assert_eq!(inst.state, "paid");
    }

    cluster.shutdown();
}

fn send(
    handler: &CommandHandler,
    session: &mut Session,
    op: Operation,
    params: serde_json::Value,
) -> Response {
    handler.handle(session, &Request::new("t", op).with_params(params))
}

fn error_code(resp: &Response) -> &'static str {
    resp.error
        .as_ref()
        .map(|e| e.code.as_str())
        .unwrap_or("<ok>")
}

#[test]
fn purged_id_handler_semantics() {
    let dir = TempDir::new().unwrap();
    let wal_config = WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::Never);
    let engine = Arc::new(
        StateMachineEngine::new(wal_config)
            .unwrap()
            .with_allow_instance_recreate(false),
    );
    let handler = CommandHandler::new(engine.clone());
    let mut session = Session::new(([127, 0, 0, 1], 12345).into(), false);

    let resp = send(
        &handler,
        &mut session,
        Operation::PutMachine,
        json!({ "machine": "order", "version": 1, "definition": order_machine_def() }),
    );
    assert!(resp.error.is_none(), "PUT_MACHINE failed: {:?}", resp.error);

    let create =
        json!({ "instance_id": "o1", "machine": "order", "version": 1, "initial_ctx": {} });
    let resp = send(
        &handler,
        &mut session,
        Operation::CreateInstance,
        create.clone(),
    );
    assert!(resp.error.is_none(), "CREATE failed: {:?}", resp.error);

    let resp = send(
        &handler,
        &mut session,
        Operation::DeleteInstance,
        json!({ "instance_id": "o1" }),
    );
    assert!(resp.error.is_none(), "DELETE failed: {:?}", resp.error);

    // Before the purge, the tombstone blocks re-creation.
    let resp = send(
        &handler,
        &mut session,
        Operation::CreateInstance,
        create.clone(),
    );
    assert_eq!(error_code(&resp), "INSTANCE_EXISTS");

    let result = TombstoneSweeper::new(engine.clone(), 1).sweep_once(rstmdb_core::now_ms() + 2000);
    assert_eq!(result.purged, 1);

    // After the purge, the id is unknown...
    let resp = send(
        &handler,
        &mut session,
        Operation::DeleteInstance,
        json!({ "instance_id": "o1" }),
    );
    assert_eq!(error_code(&resp), "INSTANCE_NOT_FOUND");

    // ...and free for a new instance, even with re-creation disabled.
    let resp = send(&handler, &mut session, Operation::CreateInstance, create);
    assert!(
        resp.error.is_none(),
        "CREATE after purge failed: {:?}",
        resp.error
    );
    assert!(engine.contains_instance("o1"));
}
