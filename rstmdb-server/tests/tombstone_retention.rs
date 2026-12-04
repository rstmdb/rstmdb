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
