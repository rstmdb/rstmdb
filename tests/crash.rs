//! Crash tests against the real server binary (#30).
//!
//! A client drives writes (and COMPACT) and records every acknowledged one.
//! The server process is then killed: with SIGKILL at a random moment, or,
//! in a `--features failpoints` build, by aborting at a chosen I/O step
//! (`FAILPOINTS=<point>=<n>*off->return(abort)`). After a restart every
//! acknowledged write must be there, and nothing else: the one write in
//! flight when the process died may or may not be.
//!
//! A killed process loses no data the kernel already accepted, so these
//! tests do not simulate power loss (unsynced page-cache contents vanishing,
//! reordered writes); see the WAL docs for what fsync policies guarantee.

use rstmdb_client::{Client, ConnectionConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const INSTANCES: usize = 6;
/// Makes records big enough that 1 MB segments rotate (and compaction can
/// delete whole segments) within a few hundred writes.
const PAD: usize = 4096;

struct Server {
    child: Arc<Mutex<Child>>,
    addr: SocketAddr,
    data: PathBuf,
}

impl Server {
    /// Starts the server on `data`, with `failpoints` armed if given, on a
    /// port the OS picks (read back from its log, so tests running in
    /// parallel never race for one), and waits until it accepts connections.
    async fn start(data: &Path, failpoints: Option<&str>) -> Server {
        let log_start = std::fs::metadata(log_path(data)).map_or(0, |m| m.len()) as usize;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path(data))
            .unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstmdb"));
        cmd.env_remove("RSTMDB_CONFIG")
            .env("RSTMDB_BIND", "127.0.0.1:0")
            .env("RSTMDB_DATA", data)
            .env("RSTMDB_WAL_SEGMENT_SIZE_MB", "1")
            .env("RSTMDB_FSYNC_POLICY", "every_write")
            .env("RSTMDB_COMPACT_ENABLED", "false")
            .env("RSTMDB_METRICS_ENABLED", "false")
            .env("RSTMDB_AUTH_REQUIRED", "false")
            .env("RUST_LOG", "warn,rstmdb_server::server=info")
            // tracing writes to stdout, fail-point aborts to stderr.
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        match failpoints {
            Some(f) => cmd.env("FAILPOINTS", f),
            None => cmd.env_remove("FAILPOINTS"),
        };
        let mut child = cmd.spawn().unwrap();
        let data = data.to_path_buf();

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!(
                    "server exited during startup ({status}); log:\n{}",
                    log_tail(&data)
                );
            }
            if let Some(addr) = listening_on(&data, log_start) {
                if tokio::net::TcpStream::connect(addr).await.is_ok() {
                    let child = Arc::new(Mutex::new(child));
                    return Server { child, addr, data };
                }
            }
            assert!(
                Instant::now() < deadline,
                "server did not start; log:\n{}",
                log_tail(&data)
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn client(&self) -> Client {
        let client = Client::new(ConnectionConfig::new(self.addr));
        client.connect().await.unwrap();
        let conn = client.connection();
        tokio::spawn(async move {
            let _ = conn.read_loop().await;
        });
        client
    }

    /// Runs `request` unless the process dies first (`Err(None)`): the
    /// client does not fail a request in flight when the connection drops,
    /// it waits for its timeout.
    async fn guard<T, E>(
        &self,
        request: impl std::future::Future<Output = Result<T, E>>,
    ) -> Result<T, Option<E>> {
        let died = async {
            while self.child.lock().unwrap().try_wait().unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            r = request => r.map_err(Some),
            _ = died => Err(None),
        }
    }

    /// SIGKILL (TerminateProcess on Windows) after `delay`, from another
    /// thread, while the caller keeps writing.
    fn kill_after(&self, delay: Duration) -> std::thread::JoinHandle<()> {
        let child = self.child.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            let _ = child.lock().unwrap().kill();
        })
    }

    /// Waits for the process to exit (it was killed or aborted).
    fn wait_exit(self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.lock().unwrap().try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "server still running; log:\n{}",
                log_tail(&self.data)
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn log_path(data: &Path) -> PathBuf {
    data.with_extension("log")
}

/// The address in the server's "Server listening on <addr>" line, written
/// after byte `from` of its log.
fn listening_on(data: &Path, from: usize) -> Option<SocketAddr> {
    let log = std::fs::read(log_path(data)).ok()?;
    let log = String::from_utf8_lossy(log.get(from..)?);
    let rest = log.split("Server listening on ").nth(1)?;
    rest.split_whitespace().next()?.parse().ok()
}

fn log_tail(data: &Path) -> String {
    let log = std::fs::read_to_string(log_path(data)).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(30)..].join("\n")
}

/// What an instance looks like: its state and the `n` of the last event.
type Seen = (String, i64);

/// Acknowledged state, plus the one write whose outcome is unknown.
#[derive(Default, Debug)]
struct Model {
    acked: BTreeMap<String, Seen>,
    /// (instance, what it would be if the write was applied).
    in_flight: Option<(String, Seen)>,
    /// A request failed (the server died, in a write or in a COMPACT).
    failed: bool,
    step: i64,
}

impl Model {
    fn id(i: usize) -> String {
        format!("i{i}")
    }

    /// Runs writes until one fails (the server died) or `max` succeed,
    /// with a COMPACT every `compact_every` writes.
    async fn run(&mut self, server: &Server, client: &Client, max: usize, compact_every: usize) {
        assert!(self.in_flight.is_none());
        self.failed = false;
        for done in 0..max {
            self.step += 1;
            let n = self.step;
            let id = Self::id(n as usize % INSTANCES);
            let pad = "x".repeat(PAD);
            let (result, next) = match self.acked.get(&id) {
                None => {
                    let next = ("a".to_string(), n);
                    let r = server
                        .guard(client.create_instance(
                            "m",
                            1,
                            Some(&id),
                            Some(json!({"n": n, "pad": pad})),
                            None,
                        ))
                        .await
                        .map(|_| ());
                    (r, next)
                }
                Some((state, _)) => {
                    let (event, to) = if state == "a" {
                        ("GO", "b")
                    } else {
                        ("BACK", "a")
                    };
                    let r = server
                        .guard(client.apply_event(
                            &id,
                            event,
                            Some(json!({"n": n, "pad": pad})),
                            None,
                            None,
                        ))
                        .await
                        .map(|_| ());
                    (r, (to.to_string(), n))
                }
            };
            if result.is_err() {
                self.in_flight = Some((id, next));
                self.failed = true;
                return;
            }
            self.acked.insert(id, next);
            let compact_now = compact_every > 0 && done % compact_every == compact_every - 1;
            if compact_now && server.guard(client.compact(true)).await.is_err() {
                self.failed = true;
                return;
            }
        }
    }

    /// Checks the restarted server against the model and folds in the
    /// outcome of the in-flight write.
    async fn verify(&mut self, client: &Client, context: &str) {
        let in_flight = self.in_flight.take();
        for i in 0..INSTANCES {
            let id = Self::id(i);
            let actual: Option<Seen> = match client.get_instance(&id).await {
                Ok(r) => Some((r.state, r.ctx["n"].as_i64().unwrap())),
                Err(e) if e.to_string().contains("INSTANCE_NOT_FOUND") => None,
                Err(e) => panic!("{context}: GET_INSTANCE {id}: {e}"),
            };
            let acked = self.acked.get(&id).cloned();
            let maybe = in_flight
                .as_ref()
                .filter(|(f, _)| *f == id)
                .map(|(_, seen)| seen.clone());
            assert!(
                actual == acked || (maybe.is_some() && actual == maybe),
                "{context}: instance {id} is {actual:?}; acknowledged {acked:?}, \
                 in flight {maybe:?}"
            );
            match actual {
                Some(seen) => self.acked.insert(id, seen),
                None => self.acked.remove(&id),
            };
        }
    }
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

/// A small xorshift, seeded from the clock and printed, so a failing run
/// can be replayed with `CRASH_SEED`.
fn rng() -> impl FnMut() -> u64 {
    let mut x: u64 = std::env::var("CRASH_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64
                | 1
        });
    eprintln!("CRASH_SEED={x}");
    move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    }
}

/// Kills the server at random moments under a write and compaction load,
/// restarting on the same data directory each time.
#[tokio::test(flavor = "multi_thread")]
async fn acknowledged_writes_survive_random_kills() {
    let tmp = tempfile::TempDir::new().unwrap();
    let data = tmp.path().join("data");
    let mut next = rng();
    let mut model = Model::default();

    let mut server = Server::start(&data, None).await;
    server
        .client()
        .await
        .put_machine("m", 1, machine())
        .await
        .unwrap();

    for round in 0..8 {
        let client = server.client().await;
        // Some writes first, so every round has history to lose whatever
        // the disk speed, then the kill lands at a random moment.
        let warmup = 10 + (next() % 30) as usize;
        model.run(&server, &client, warmup, 20).await;
        assert!(
            !model.failed,
            "round {round}: a request failed before the kill"
        );
        let delay = Duration::from_millis(next() % 300);
        let killer = server.kill_after(delay);
        // Runs until the kill makes a request fail.
        model.run(&server, &client, usize::MAX, 20).await;
        killer.join().unwrap();
        drop(client);
        server.wait_exit();

        server = Server::start(&data, None).await;
        let client = server.client().await;
        model
            .verify(&client, &format!("round {round}, killed after {delay:?}"))
            .await;
    }
}

/// Aborts the server at fail point `failpoints` (FAILPOINTS syntax), then
/// checks the restart twice: right after the crash, and after more writes
/// on the recovered WAL (a torn record left in place would hide those).
#[cfg(feature = "failpoints")]
async fn crash_at(failpoints: &str) {
    let tmp = tempfile::TempDir::new().unwrap();
    let data = tmp.path().join("data");
    let mut model = Model::default();
    {
        let server = Server::start(&data, None).await;
        server
            .client()
            .await
            .put_machine("m", 1, machine())
            .await
            .unwrap();
    }

    let server = Server::start(&data, Some(failpoints)).await;
    let client = server.client().await;
    model.run(&server, &client, 1000, 20).await;
    assert!(
        model.failed,
        "{failpoints}: 1000 writes (and COMPACTs) without reaching the fail point"
    );
    drop(client);
    let status = server.wait_exit();
    assert!(!status.success(), "{failpoints}: exited with {status}");
    assert!(
        log_tail(&data).contains("aborting the process"),
        "{failpoints}: died without aborting at the fail point ({status}); log:\n{}",
        log_tail(&data)
    );

    for pass in ["after the crash", "after more writes"] {
        let server = Server::start(&data, None).await;
        let client = server.client().await;
        model
            .verify(&client, &format!("{failpoints}, {pass}"))
            .await;
        model.run(&server, &client, 60, 20).await;
        assert!(!model.failed, "{failpoints}: a request failed {pass}");
    }
}

#[cfg(feature = "failpoints")]
mod abort_at {
    use super::crash_at;

    macro_rules! crash_tests {
        ($($name:ident: $failpoints:expr,)*) => {$(
            #[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                crash_at($failpoints).await;
            }
        )*};
    }

    crash_tests! {
        torn_wal_write: "wal::segment::write=40*off->return(partial-abort)",
        wal_fsync: "wal::segment::sync=40*off->return(abort)",
        // Rotation (the WAL already exists, so the first create is one).
        segment_create: "wal::segment::create=return(abort)",
        segment_dir_sync: "wal::segment::dir_sync=return(abort)",
        // Mid-compaction: snapshot files and index, marker, segment unlink.
        torn_snapshot_write: "storage::atomic_write::write=5*off->return(partial-abort)",
        snapshot_fsync: "storage::atomic_write::sync=5*off->return(abort)",
        snapshot_rename: "storage::atomic_write::rename=5*off->return(abort)",
        compaction_marker: "wal::marker::rename=return(abort)",
        compaction_unlink: "wal::compact::unlink=return(abort)",
    }
}
