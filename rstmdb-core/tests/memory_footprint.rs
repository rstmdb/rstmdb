//! Memory each kind of state costs the engine (#34).
//!
//! A counting global allocator tracks live heap bytes; each measurement
//! creates many items on a warm engine and divides the growth by their
//! count, so hash-map growth is amortized the way it is in a real server.
//! The figures are heap bytes requested from the allocator: resident memory
//! is higher by allocator overhead and fragmentation.
//!
//! Prints a table (run with `--nocapture`) used for
//! docs/docs/operations/deployment.md, and fails if a figure grows well past
//! it, so an accidental per-instance cost increase shows up in CI.

use rstmdb_core::StateMachineEngine;
use rstmdb_wal::{FsyncPolicy, WalConfig};
use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);
/// Highest `LIVE` since it was last reset.
static PEAK: AtomicIsize = AtomicIsize::new(0);

fn grew(by: isize) {
    let now = LIVE.fetch_add(by, Ordering::Relaxed) + by;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            grew(layout.size() as isize);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            grew(new_size as isize - layout.size() as isize);
        }
        p
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn live() -> isize {
    LIVE.load(Ordering::Relaxed)
}

const N: usize = 20_000;

fn engine(dir: &std::path::Path) -> StateMachineEngine {
    let config = WalConfig::new(dir)
        .with_segment_size(64 * 1024 * 1024)
        .with_fsync_policy(FsyncPolicy::Never);
    StateMachineEngine::new(config).unwrap()
}

/// A typical definition: 5 states, 6 transitions, one guard.
fn definition() -> Value {
    json!({
        "states": ["created", "paid", "shipped", "delivered", "cancelled"],
        "initial": "created",
        "transitions": [
            {"from": "created", "event": "PAY", "to": "paid", "guard": "ctx.amount > 0"},
            {"from": "paid", "event": "SHIP", "to": "shipped"},
            {"from": "shipped", "event": "DELIVER", "to": "delivered"},
            {"from": ["created", "paid"], "event": "CANCEL", "to": "cancelled"},
            {"from": "delivered", "event": "REOPEN", "to": "created"},
            {"from": "cancelled", "event": "REOPEN", "to": "created"}
        ]
    })
}

/// `{}`, or a context object with `amount` and `fields` string fields,
/// each `value_len` long.
fn ctx(fields: usize, value_len: usize) -> Value {
    if fields == 0 {
        return json!({});
    }
    let mut map = serde_json::Map::new();
    map.insert("amount".into(), json!(100));
    for i in 0..fields {
        map.insert(format!("field_{i:02}"), json!("v".repeat(value_len)));
    }
    Value::Object(map)
}

fn shape(fields: usize) -> String {
    match fields {
        0 => "empty ctx".into(),
        n => format!("ctx of {} fields", n + 1),
    }
}

fn json_len(v: &Value) -> usize {
    serde_json::to_vec(v).unwrap().len()
}

/// Heap bytes that stay allocated per call of `op`, over `n` calls.
fn per_item(n: usize, mut op: impl FnMut(usize)) -> f64 {
    let before = live();
    for i in 0..n {
        op(i);
    }
    (live() - before) as f64 / n as f64
}

struct Row {
    what: String,
    bytes: f64,
    /// Fails the test above this.
    limit: f64,
}

/// Instances with a context of the given shape.
fn instance_cost(fields: usize, value_len: usize) -> (usize, f64) {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = engine(dir.path());
    engine.put_machine("order", 1, &definition()).unwrap();
    let c = ctx(fields, value_len);
    let len = json_len(&c);
    // Warm up: the first instances pay for one-time structures.
    for i in 0..1000 {
        engine
            .create_instance(&format!("warm-{i}"), "order", 1, c.clone(), None)
            .unwrap();
    }
    let bytes = per_item(N, |i| {
        engine
            .create_instance(&format!("order-{i:08}"), "order", 1, c.clone(), None)
            .unwrap();
    });
    (len, bytes)
}

/// Events with an idempotency key on instances whose ctx has `fields`
/// fields. Each key is kept (up to the per-instance limit, 1000 by
/// default) with the response it replays, which includes the whole ctx.
fn idempotency_cost(fields: usize) -> (usize, f64) {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = engine(dir.path());
    engine.put_machine("order", 1, &definition()).unwrap();
    let instances = 1000;
    let c = ctx(fields, 16);
    for i in 0..instances {
        engine
            .create_instance(&format!("o-{i}"), "order", 1, c.clone(), None)
            .unwrap();
    }
    let mut cancelled = vec![false; instances];
    let mut step = |i: usize, key: Option<&str>| {
        let slot = i % instances;
        let event = if cancelled[slot] { "REOPEN" } else { "CANCEL" };
        cancelled[slot] = !cancelled[slot];
        engine
            .apply_event(
                &format!("o-{slot}"),
                event,
                json!({}),
                None,
                None,
                None,
                key,
            )
            .unwrap();
    };
    // Warm up: one keyed event per instance creates its key map.
    for i in 0..instances {
        step(i, Some(&format!("warm-{i:08}-a1b2c3d4e5f6a7b8c9")));
    }
    let bytes = per_item(N, |i| {
        step(i, Some(&format!("key-{i:08}-a1b2c3d4e5f6a7b8c9")))
    });
    (json_len(&c), bytes)
}

#[test]
fn memory_footprint() {
    let mut rows = Vec::new();

    for (fields, value_len, limit) in [(0, 0, 600.0), (10, 16, 1_700.0), (20, 40, 5_200.0)] {
        let (len, bytes) = instance_cost(fields, value_len);
        rows.push(Row {
            what: format!("instance, {} ({len} B as JSON)", shape(fields)),
            bytes,
            limit,
        });
    }
    {
        let (len, bytes) = instance_cost(1, 4096);
        rows.push(Row {
            what: format!("instance, ctx with one 4 KB string ({len} B as JSON)"),
            bytes,
            limit: 6_700.0,
        });
    }

    for (fields, limit) in [(0, 550.0), (10, 1_650.0)] {
        let (len, bytes) = idempotency_cost(fields);
        rows.push(Row {
            what: format!("idempotency record, {} ({len} B as JSON)", shape(fields)),
            bytes,
            limit,
        });
    }

    let dir = tempfile::TempDir::new().unwrap();
    let engine = engine(dir.path());
    engine.put_machine("order", 1, &definition()).unwrap();
    let instances = 1000;
    for i in 0..instances {
        engine
            .create_instance(&format!("o-{i}"), "order", 1, ctx(10, 16), None)
            .unwrap();
    }
    let cancel_or_reopen = |i: usize| {
        let id = format!("o-{}", i % instances);
        let event = if (i / instances) % 2 == 0 {
            "CANCEL"
        } else {
            "REOPEN"
        };
        engine
            .apply_event(&id, event, json!({"note": "x"}), None, None, None, None)
            .unwrap();
    };
    // The first events on an instance add the payload's fields to its ctx.
    for i in 0..2 * instances {
        cancel_or_reopen(i);
    }
    // After that, events without an idempotency key update in place: the
    // event count does not grow memory (history lives in the WAL on disk).
    let bytes = per_item(N, |i| cancel_or_reopen(i));
    rows.push(Row {
        what: "event applied, no idempotency key".into(),
        bytes,
        limit: 16.0,
    });

    // A deleted instance is kept whole, as a tombstone, until the retention
    // sweep purges it: deleting frees nothing, purging frees it all.
    let ids: Vec<String> = (0..instances).map(|i| format!("o-{i}")).collect();
    let before = live();
    for id in &ids {
        engine.delete_instance(id, None).unwrap();
    }
    let deleted = live();
    assert_eq!(engine.purge_tombstone_ids(&ids, i64::MAX), instances);
    let purged = live();
    rows.push(Row {
        what: "memory freed by deleting an instance (tombstone kept)".into(),
        bytes: (before - deleted) as f64 / instances as f64,
        limit: 64.0,
    });
    rows.push(Row {
        what: "memory freed by purging that tombstone".into(),
        bytes: (deleted - purged) as f64 / instances as f64,
        limit: f64::INFINITY,
    });
    assert!(
        (deleted - purged) as f64 / instances as f64 > 1000.0,
        "purging a tombstone should free the instance"
    );

    // Machine definitions.
    let bytes = per_item(2_000, |i| {
        engine
            .put_machine(&format!("machine-{i:05}"), 1, &definition())
            .unwrap();
    });
    rows.push(Row {
        what: "machine definition (5 states, 6 transitions)".into(),
        bytes,
        limit: 4_000.0,
    });

    // Recovery streams the WAL: its peak above the recovered state stays
    // near one segment, not a multiple of the whole log. A replica never
    // compacts its WAL, so this is what lets it restart.
    let (wal_bytes, peak_above_state) = recovery_peak();
    rows.push(Row {
        what: format!(
            "peak heap during recovery above the recovered state, {:.0} MB WAL of 1 MB segments",
            wal_bytes as f64 / 1e6
        ),
        bytes: peak_above_state as f64,
        limit: 8e6,
    });

    eprintln!("\n| Item | Heap bytes each |\n|---|---:|");
    for r in &rows {
        eprintln!("| {} | {:.0} |", r.what, r.bytes);
    }
    for r in &rows {
        assert!(
            r.bytes <= r.limit,
            "{}: {:.0} bytes, over the {:.0} limit; update the figures in \
             docs/docs/operations/deployment.md if this is intended",
            r.what,
            r.bytes,
            r.limit
        );
    }
}

/// Writes a WAL much larger than the state it describes (many events on few
/// instances), then reopens it. Returns the WAL size and how far the heap
/// rose during recovery above what the recovered engine keeps.
fn recovery_peak() -> (u64, isize) {
    let dir = tempfile::TempDir::new().unwrap();
    let config = || {
        WalConfig::new(dir.path())
            .with_segment_size(1024 * 1024)
            .with_fsync_policy(FsyncPolicy::Never)
    };
    {
        let engine = StateMachineEngine::new(config()).unwrap();
        engine.put_machine("order", 1, &definition()).unwrap();
        for i in 0..200 {
            engine
                .create_instance(&format!("i-{i}"), "order", 1, ctx(10, 16), None)
                .unwrap();
        }
        for n in 0..60_000 {
            let id = format!("i-{}", n % 200);
            let event = if n / 200 % 2 == 0 { "CANCEL" } else { "REOPEN" };
            engine
                .apply_event(&id, event, json!({ "n": n }), None, None, None, None)
                .unwrap();
        }
    }
    let wal_bytes: u64 = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum();

    let before = live();
    PEAK.store(before, Ordering::Relaxed);
    let engine = StateMachineEngine::new(config()).unwrap();
    let peak = PEAK.load(Ordering::Relaxed);
    let after = live();
    assert_eq!(engine.instance_count(), 200);
    drop(engine);
    (wal_bytes, peak - after)
}
