//! Arbitrary requests through the real command handler.
//!
//! The input is a request as JSON. One engine (WAL in a temp dir, no fsync)
//! is shared by every run, so earlier inputs leave machines and instances
//! that later inputs can hit. Invariant: the handler never panics; every
//! request gets a response.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rstmdb_core::StateMachineEngine;
use rstmdb_protocol::Request;
use rstmdb_server::{CommandHandler, Session};
use rstmdb_wal::{FsyncPolicy, WalConfig};
use std::sync::{Arc, Mutex, OnceLock};

struct Target {
    handler: CommandHandler,
    session: Mutex<Session>,
    _dir: tempfile::TempDir,
}

fn target() -> &'static Target {
    static TARGET: OnceLock<Target> = OnceLock::new();
    TARGET.get_or_init(|| {
        let dir = tempfile::TempDir::new().unwrap();
        let config = WalConfig::new(dir.path().join("wal")).with_fsync_policy(FsyncPolicy::Never);
        let engine = Arc::new(StateMachineEngine::new(config).unwrap());
        Target {
            handler: CommandHandler::new(engine),
            session: Mutex::new(Session::new(([127, 0, 0, 1], 1).into(), false)),
            _dir: dir,
        }
    })
}

fuzz_target!(|data: &[u8]| {
    let Ok(request) = serde_json::from_slice::<Request>(data) else {
        return;
    };
    let t = target();
    let mut session = t.session.lock().unwrap();
    let _ = t.handler.handle(&mut session, &request);
});
