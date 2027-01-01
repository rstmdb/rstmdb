//! Recovery property (#31): any sequence of writes, with snapshot and
//! compaction passes at arbitrary points, leaves the same state after a
//! restart as before it.

use proptest::prelude::*;
use rstmdb_core::{RecoveryState, StateMachineEngine};
use rstmdb_server::compaction::{snapshot_and_compact, SnapshotMode};
use rstmdb_storage::SnapshotStore;
use rstmdb_wal::{FsyncPolicy, WalConfig};
use serde_json::{json, Value};
use std::path::Path;

const IDS: &[&str] = &["a", "b", "c"];
const KEYS: &[&str] = &["k1", "k2", "k3", "k4"];
/// Small, so idempotency caches evict during a run.
const MAX_KEYS: usize = 3;

#[derive(Debug, Clone)]
enum Op {
    Create {
        id: usize,
        ctx: Value,
        key: Option<usize>,
    },
    Apply {
        id: usize,
        event: &'static str,
        payload: Value,
        key: Option<usize>,
    },
    Delete {
        id: usize,
        key: Option<usize>,
    },
    Snapshot {
        changed: bool,
    },
}

fn small_json() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-5i64..5).prop_map(Value::from),
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(Value::from),
        "[a-z]{0,4}".prop_map(Value::String),
        prop::collection::vec(any::<i32>(), 0..3).prop_map(|v| json!(v)),
    ]
}

fn object() -> impl Strategy<Value = Value> {
    prop::collection::btree_map(
        prop_oneof![Just("n"), Just("x"), Just("y")],
        small_json(),
        0..3,
    )
    .prop_map(|m| json!(m))
}

fn op() -> impl Strategy<Value = Op> {
    let id = 0..IDS.len();
    let key = prop::option::of(0..KEYS.len());
    prop_oneof![
        3 => (id.clone(), object(), key.clone()).prop_map(|(id, ctx, key)| Op::Create { id, ctx, key }),
        6 => (
            id.clone(),
            prop_oneof![Just("GO"), Just("BACK"), Just("BUMP")],
            object(),
            key.clone()
        )
            .prop_map(|(id, event, payload, key)| Op::Apply { id, event, payload, key }),
        2 => (id, key).prop_map(|(id, key)| Op::Delete { id, key }),
        1 => any::<bool>().prop_map(|changed| Op::Snapshot { changed }),
    ]
}

/// `a` -GO-> `b` (only while `ctx.n` is below 3), `b` -BACK-> `a`, and
/// BUMP loops on either state.
fn machine() -> Value {
    json!({
        "states": ["a", "b"],
        "initial": "a",
        "transitions": [
            {"from": "a", "event": "GO", "to": "b", "guard": "ctx.n < 3"},
            {"from": "b", "event": "BACK", "to": "a"},
            {"from": "a", "event": "BUMP", "to": "a"},
            {"from": "b", "event": "BUMP", "to": "b"}
        ]
    })
}

fn open(dir: &Path, recovery: RecoveryState) -> StateMachineEngine {
    let config = WalConfig::new(dir.join("wal"))
        .with_segment_size(2048)
        .with_fsync_policy(FsyncPolicy::Never);
    StateMachineEngine::new_with_recovery(config, recovery)
        .unwrap()
        .with_max_idempotency_keys(MAX_KEYS)
}

/// Everything recovery must reproduce. `created_at`/`updated_at` are
/// excluded: they are the loading node's wall clock, not durable state.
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

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn restart_reproduces_state(ops in prop::collection::vec(op(), 1..60)) {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        let engine = open(tmp.path(), RecoveryState::default());
        engine.put_machine("m", 1, &machine()).unwrap();

        let key = |k: &Option<usize>| k.map(|i| KEYS[i]);
        for op in &ops {
            // Rejections (guard failed, unknown or deleted instance, reused
            // key) are part of the run; only the resulting state matters.
            match op {
                Op::Create { id, ctx, key: k } => {
                    let _ = engine.create_instance(IDS[*id], "m", 1, ctx.clone(), key(k));
                }
                Op::Apply { id, event, payload, key: k } => {
                    let _ = engine.apply_event(IDS[*id], event, payload.clone(), None, None, None, key(k));
                }
                Op::Delete { id, key: k } => {
                    let _ = engine.delete_instance(IDS[*id], key(k));
                }
                Op::Snapshot { changed } => {
                    let mode = if *changed { SnapshotMode::Changed } else { SnapshotMode::MissingOnly };
                    snapshot_and_compact(&engine, &store, mode, || None).unwrap();
                }
            }
        }
        let before = state(&engine);
        drop(engine);
        drop(store);

        let store = SnapshotStore::open(tmp.path().join("snapshots")).unwrap();
        let engine = open(tmp.path(), store.load_recovery_state().unwrap());
        prop_assert_eq!(state(&engine), before);
    }
}
