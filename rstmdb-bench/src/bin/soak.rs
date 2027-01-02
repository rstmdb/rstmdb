//! Soak test: a primary and a replica under sustained mixed load, with
//! compaction and restarts, for minutes to days.
//!
//! Runs the real `rstmdb` binary twice (primary and replica) on fresh data
//! directories. Workers create, update and delete instances (some events with
//! idempotency keys); compaction runs automatically and on COMPACT; the
//! primary is periodically killed (SIGKILL) or stopped (SIGTERM) and
//! restarted, and so is the replica. Every `--sample-secs` it records, to CSV
//! and stderr: resident memory of both processes, data directory sizes,
//! request latency percentiles, throughput, errors and replication lag.
//!
//! At the end it checks, and exits non-zero if any check fails:
//! - every instance on the primary matches what its acknowledged writes
//!   produced (a write in flight during a restart may or may not be there);
//! - the replica caught up and holds exactly the primary's instances;
//! - memory and the primary's disk usage level off: the high-water mark of
//!   the last third of the run is within `--max-growth-pct` of the middle
//!   third's.
//!
//!   cargo build --release --bin rstmdb -p rstmdb-bench --bin soak
//!   target/release/soak --duration-mins 60 --csv soak.csv

use clap::Parser;
use rstmdb_client::{Client, ClientError, ConnectionConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Parser, Debug, Clone)]
#[command(
    name = "soak",
    about = "Long-running mixed load with restarts and a replica"
)]
struct Args {
    /// How long to run the load.
    #[arg(long, default_value_t = 10.0)]
    duration_mins: f64,

    /// Concurrent client connections.
    #[arg(long, default_value_t = 8)]
    workers: usize,

    /// Target writes per second across all workers (0 = as fast as the
    /// server goes). A soak is about running long, not peak load: at full
    /// speed the WAL size mostly follows how far behind the replica is.
    #[arg(long, default_value_t = 2000)]
    rate: u64,

    /// Instance ids in play (created, updated, deleted and re-created).
    #[arg(long, default_value_t = 2000)]
    instances: usize,

    /// Seconds between samples.
    #[arg(long, default_value_t = 10)]
    sample_secs: u64,

    /// Seconds between restarts (0 = never restart).
    #[arg(long, default_value_t = 120)]
    restart_every_secs: u64,

    /// Fail if memory or disk high-water grows more than this from the
    /// middle third of the run to the last third.
    #[arg(long, default_value_t = 25.0)]
    max_growth_pct: f64,

    /// The rstmdb server binary (default: `rstmdb` next to this program).
    #[arg(long)]
    server_bin: Option<PathBuf>,

    /// Directory for the data and logs (default: a temp dir, removed on success).
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Write the samples here as CSV.
    #[arg(long)]
    csv: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// Server processes

struct Node {
    name: &'static str,
    bin: PathBuf,
    data: PathBuf,
    env: Vec<(String, String)>,
    /// Fixed after the first start, so the replica's upstream stays valid.
    addr: Option<SocketAddr>,
    child: Option<Child>,
}

impl Node {
    fn log(&self) -> PathBuf {
        self.data.with_extension("log")
    }

    fn start(&mut self) {
        let bind = self
            .addr
            .map_or("127.0.0.1:0".to_string(), |a| a.to_string());
        let log_start = std::fs::metadata(self.log()).map_or(0, |m| m.len()) as usize;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log())
            .unwrap();
        let mut cmd = Command::new(&self.bin);
        cmd.env_remove("RSTMDB_CONFIG")
            .env("RSTMDB_BIND", &bind)
            .env("RSTMDB_DATA", &self.data)
            .env("RUST_LOG", "warn,rstmdb_server::server=info")
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("start the rstmdb server binary");
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!(
                    "{} exited during startup ({status}); see {}",
                    self.name,
                    self.log().display()
                );
            }
            let log = std::fs::read(self.log()).unwrap_or_default();
            let text = String::from_utf8_lossy(log.get(log_start..).unwrap_or_default());
            if let Some(addr) = text
                .split("Server listening on ")
                .nth(1)
                .and_then(|r| r.split_whitespace().next())
                .and_then(|a| a.parse().ok())
            {
                self.addr = Some(addr);
                break;
            }
            assert!(Instant::now() < deadline, "{} did not start", self.name);
            std::thread::sleep(Duration::from_millis(50));
        }
        self.child = Some(child);
    }

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// SIGKILL, or SIGTERM with `graceful` (Unix), then wait for the exit.
    fn stop(&mut self, graceful: bool) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if graceful && cfg!(unix) {
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(30);
            while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.stop(false);
    }
}

/// Resident memory of `pid` in bytes (Unix `ps`; None elsewhere).
fn rss(pid: Option<u32>) -> Option<u64> {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid?.to_string()])
        .output()
        .ok()?;
    let kb: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    Some(kb * 1024)
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

async fn connect(addr: SocketAddr) -> Result<Client, ClientError> {
    let client = Client::new(
        ConnectionConfig::new(addr)
            .with_connect_timeout(Duration::from_secs(2))
            .with_request_timeout(Duration::from_secs(30)),
    );
    client.connect().await?;
    let conn = client.connection();
    tokio::spawn(async move {
        let _ = conn.read_loop().await;
    });
    Ok(client)
}

// ---------------------------------------------------------------------------
// Load and the model of acknowledged writes

/// What an instance looks like: its state and the `n` of the last write.
type Seen = Option<(String, i64)>;

#[derive(Default)]
struct Slot {
    acked: Seen,
    /// The write whose outcome is unknown: what it would have produced, and
    /// when it failed.
    in_flight: Option<(Seen, Instant)>,
}

/// How long an instance with an unknown write is left alone before it is
/// checked: a request that timed out may still be executing on the server,
/// and a read right away could see the state before it lands.
const SETTLE: Duration = Duration::from_secs(30);

/// Seconds between manual COMPACT requests.
const COMPACT_EVERY_SECS: u64 = 30;

#[derive(Default)]
struct Stats {
    latencies_us: Mutex<Vec<u32>>,
    ops: AtomicU64,
    errors: AtomicU64,
    violations: Mutex<Vec<String>>,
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

fn seen_of(r: &rstmdb_protocol::message::GetInstanceResult) -> Seen {
    Some((r.state.clone(), r.ctx["n"].as_i64().unwrap_or(-1)))
}

async fn read(client: &Client, id: &str) -> Result<Seen, ClientError> {
    match client.get_instance(id).await {
        Ok(r) => Ok(seen_of(&r)),
        Err(ClientError::ServerError {
            code: rstmdb_protocol::ErrorCode::InstanceNotFound,
            ..
        }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Checks an instance with an unknown write against the server and adopts
/// what the server has.
async fn resolve(
    client: &Client,
    id: &str,
    slot: &mut Slot,
    stats: &Stats,
) -> Result<(), ClientError> {
    let Some((maybe, _)) = slot.in_flight.clone() else {
        return Ok(());
    };
    let actual = read(client, id).await?;
    if actual != slot.acked && actual != maybe {
        stats.violations.lock().unwrap().push(format!(
            "{id}: server has {actual:?}; acknowledged {:?}, in flight {maybe:?}",
            slot.acked
        ));
    }
    slot.acked = actual;
    slot.in_flight = None;
    Ok(())
}

struct Shared {
    primary: Mutex<SocketAddr>,
    stop: AtomicBool,
    stats: Stats,
}

async fn worker(w: usize, args: Args, shared: Arc<Shared>) -> BTreeMap<String, Slot> {
    let ids: Vec<String> = (0..args.instances)
        .filter(|i| i % args.workers == w)
        .map(|i| format!("inst-{i:06}"))
        .collect();
    let mut slots: BTreeMap<String, Slot> =
        ids.iter().map(|id| (id.clone(), Slot::default())).collect();
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15 ^ (w as u64 + 1);
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let pad = "p".repeat(200);
    let mut client: Option<Client> = None;
    let mut n: i64 = (w as i64) << 40;
    // Each worker's share of --rate, paced from a fixed start so a slow
    // request is made up for (up to a second behind), not lost.
    let period =
        (args.rate > 0).then(|| Duration::from_secs_f64(args.workers as f64 / args.rate as f64));
    let mut next_at = tokio::time::Instant::now();

    while !shared.stop.load(Ordering::Relaxed) {
        let c = match &client {
            Some(c) if c.is_connected() => c,
            _ => {
                let addr = *shared.primary.lock().unwrap();
                match connect(addr).await {
                    Ok(c) => client.insert(c),
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                }
            }
        };
        let id = &ids[(next() as usize) % ids.len()];
        let slot = slots.get_mut(id).unwrap();
        if let Some((_, failed_at)) = slot.in_flight {
            if failed_at.elapsed() >= SETTLE {
                let failed = resolve(c, id, slot, &shared.stats).await.is_err();
                if failed {
                    client = None;
                }
            }
            continue;
        }
        if let Some(period) = period {
            // After an outage, resume the pace instead of bursting to
            // make up for everything missed.
            next_at = (next_at + period).max(tokio::time::Instant::now() - Duration::from_secs(1));
            tokio::time::sleep_until(next_at).await;
        }
        n += 1;
        let roll = next() % 100;
        let started = Instant::now();
        let mut drop_connection = false;
        let (result, would_be): (Result<(), ClientError>, Seen) = match &slot.acked {
            None => (
                c.create_instance("m", 1, Some(id), Some(json!({"n": n, "pad": pad})), None)
                    .await
                    .map(|_| ()),
                Some(("a".into(), n)),
            ),
            Some(_) if roll < 3 => (c.delete_instance(id, None).await.map(|_| ()), None),
            Some((state, _)) => {
                let (event, to) = if state == "a" {
                    ("GO", "b")
                } else {
                    ("BACK", "a")
                };
                let key = (roll < 30).then(|| format!("k-{n}"));
                (
                    c.apply_event(id, event, Some(json!({"n": n})), None, key.as_deref())
                        .await
                        .map(|_| ()),
                    Some((to.into(), n)),
                )
            }
        };
        match result {
            Ok(()) => {
                let us = started.elapsed().as_micros().min(u32::MAX as u128) as u32;
                shared.stats.latencies_us.lock().unwrap().push(us);
                shared.stats.ops.fetch_add(1, Ordering::Relaxed);
                slot.acked = would_be;
            }
            Err(e) => {
                // Outcome unknown (the server died, or refused while going
                // down, or did not answer in time): checked against the
                // server later, before the next write to this instance.
                shared.stats.errors.fetch_add(1, Ordering::Relaxed);
                slot.in_flight = Some((would_be, Instant::now()));
                // A request that timed out may still be queued behind it on
                // this connection: start over on a new one.
                drop_connection = matches!(e, ClientError::Timeout);
            }
        }
        if drop_connection || !c.is_connected() {
            client = None;
        }
    }

    // Settle every unknown write before handing the model back.
    loop {
        let pending: Vec<String> = slots
            .iter()
            .filter(|(_, s)| s.in_flight.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        if pending.is_empty() {
            break;
        }
        let addr = *shared.primary.lock().unwrap();
        let Ok(c) = connect(addr).await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        for id in pending {
            let slot = slots.get_mut(&id).unwrap();
            if resolve(&c, &id, slot, &shared.stats).await.is_err() {
                break;
            }
        }
    }
    slots
}

// ---------------------------------------------------------------------------
// Sampling

#[derive(Debug, Clone)]
struct Sample {
    t: f64,
    ops_per_sec: f64,
    errors: u64,
    p50: f64,
    p99: f64,
    p999: f64,
    primary_rss: Option<u64>,
    replica_rss: Option<u64>,
    primary_disk: u64,
    replica_disk: u64,
    replica_lag: Option<i64>,
}

fn pct(sorted: &[u32], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let i = ((sorted.len() as f64 * q).ceil() as usize).clamp(1, sorted.len());
    sorted[i - 1] as f64 / 1000.0
}

const CSV_HEADER: &str = "seconds,ops_per_sec,errors,p50_ms,p99_ms,p999_ms,primary_rss_mb,replica_rss_mb,primary_disk_mb,replica_disk_mb,replica_lag_entries";

fn mb(b: u64) -> f64 {
    b as f64 / (1024.0 * 1024.0)
}

impl Sample {
    fn csv(&self) -> String {
        let opt = |v: Option<u64>| v.map_or(String::new(), |b| format!("{:.1}", mb(b)));
        format!(
            "{:.0},{:.0},{},{:.2},{:.2},{:.2},{},{},{:.1},{:.1},{}",
            self.t,
            self.ops_per_sec,
            self.errors,
            self.p50,
            self.p99,
            self.p999,
            opt(self.primary_rss),
            opt(self.replica_rss),
            mb(self.primary_disk),
            mb(self.replica_disk),
            self.replica_lag.map_or(String::new(), |l| l.to_string())
        )
    }
}

/// High-water of `f` in the middle and last thirds of `samples`.
fn thirds(samples: &[Sample], f: impl Fn(&Sample) -> Option<u64>) -> Option<(u64, u64)> {
    let n = samples.len();
    if n < 6 {
        return None;
    }
    let hw = |s: &[Sample]| s.iter().filter_map(&f).max();
    Some((hw(&samples[n / 3..2 * n / 3])?, hw(&samples[2 * n / 3..])?))
}

async fn replica_lag(replica: SocketAddr, primary: SocketAddr) -> Option<i64> {
    let r = connect(replica)
        .await
        .ok()?
        .replication_status()
        .await
        .ok()?;
    let p = connect(primary)
        .await
        .ok()?
        .replication_status()
        .await
        .ok()?;
    let applied = r["last_applied_sequence"].as_i64()?;
    let head = p["primary_sequence"].as_i64()?;
    Some(head - applied)
}

// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let bin = args.server_bin.clone().unwrap_or_else(|| {
        let exe = std::env::current_exe().unwrap();
        exe.with_file_name(format!("rstmdb{}", std::env::consts::EXE_SUFFIX))
    });
    assert!(
        bin.exists(),
        "server binary {} not found: build it or pass --server-bin",
        bin.display()
    );
    let tmp = tempfile::TempDir::new().unwrap();
    let root = args
        .data_dir
        .clone()
        .unwrap_or_else(|| tmp.path().to_path_buf());
    std::fs::create_dir_all(&root).unwrap();

    let common = |role: &str| -> Vec<(String, String)> {
        [
            ("RSTMDB_REPL_ROLE", role),
            ("RSTMDB_FSYNC_POLICY", "every_ms:10"),
            ("RSTMDB_WAL_SEGMENT_SIZE_MB", "1"),
            ("RSTMDB_COMPACT_EVENTS", "5000"),
            ("RSTMDB_COMPACT_INTERVAL", "10"),
            ("RSTMDB_MAX_IDEMPOTENCY_KEYS_PER_INSTANCE", "20"),
            ("RSTMDB_TOMBSTONE_RETENTION_SECS", "30"),
            ("RSTMDB_METRICS_ENABLED", "false"),
            ("RSTMDB_REPL_RECONNECT_DELAY_SECS", "1"),
            // A replica reconnects under a new id, so the position of its
            // previous connection holds WAL for this long after a restart;
            // shorter than the default so the WAL settles within a short run.
            ("RSTMDB_REPL_DISCONNECT_RETENTION_SECS", "60"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    };
    let mut primary = Node {
        name: "primary",
        bin: bin.clone(),
        data: root.join("primary"),
        env: common("primary"),
        addr: None,
        child: None,
    };
    primary.start();
    let primary_addr = primary.addr.unwrap();
    let mut replica_env = common("replica");
    replica_env.push(("RSTMDB_REPL_UPSTREAM".into(), primary_addr.to_string()));
    let mut replica = Node {
        name: "replica",
        bin,
        data: root.join("replica"),
        env: replica_env,
        addr: None,
        child: None,
    };
    replica.start();
    let replica_addr = replica.addr.unwrap();
    connect(primary_addr)
        .await
        .unwrap()
        .put_machine("m", 1, machine())
        .await
        .unwrap();

    eprintln!(
        "soak: {} min, {} workers at {} writes/s, {} instances, restart every {}s; primary {primary_addr}, replica {replica_addr}; data {}",
        args.duration_mins,
        args.workers,
        args.rate,
        args.instances,
        args.restart_every_secs,
        root.display()
    );

    let shared = Arc::new(Shared {
        primary: Mutex::new(primary_addr),
        stop: AtomicBool::new(false),
        stats: Stats::default(),
    });
    let workers: Vec<_> = (0..args.workers)
        .map(|w| tokio::spawn(worker(w, args.clone(), shared.clone())))
        .collect();

    let mut csv = args.csv.as_ref().map(|p| {
        let mut f = std::fs::File::create(p).unwrap();
        std::io::Write::write_all(&mut f, format!("{CSV_HEADER}\n").as_bytes()).unwrap();
        f
    });
    eprintln!("{CSV_HEADER}");

    let start = Instant::now();
    let end = start + Duration::from_secs_f64(args.duration_mins * 60.0);
    let mut last_sample = Instant::now();
    let mut last_restart = Instant::now();
    let mut last_compact = Instant::now();
    let mut restarts = 0u64;
    let mut samples: Vec<Sample> = Vec::new();
    let mut errors_before = 0;

    while Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(200)).await;

        if args.restart_every_secs > 0
            && last_restart.elapsed() >= Duration::from_secs(args.restart_every_secs)
        {
            restarts += 1;
            let (node, graceful) = match restarts % 3 {
                1 => (&mut primary, false),
                2 => (&mut primary, true),
                _ => (&mut replica, false),
            };
            eprintln!(
                "# restart {restarts}: {} ({})",
                node.name,
                if graceful { "SIGTERM" } else { "SIGKILL" }
            );
            tokio::task::block_in_place(|| {
                node.stop(graceful);
                node.start();
            });
            last_restart = Instant::now();
        }

        // A manual COMPACT now and then, next to the automatic passes; not
        // awaited, so a long pass does not delay restarts or samples.
        if last_compact.elapsed() >= Duration::from_secs(COMPACT_EVERY_SECS) {
            last_compact = Instant::now();
            let addr = *shared.primary.lock().unwrap();
            tokio::spawn(async move {
                if let Ok(c) = connect(addr).await {
                    let _ = c.compact(true).await;
                }
            });
        }

        if last_sample.elapsed() >= Duration::from_secs(args.sample_secs) {
            let secs = last_sample.elapsed().as_secs_f64();
            last_sample = Instant::now();
            let mut lat = std::mem::take(&mut *shared.stats.latencies_us.lock().unwrap());
            lat.sort_unstable();
            let errors = shared.stats.errors.load(Ordering::Relaxed);
            let s = Sample {
                t: start.elapsed().as_secs_f64(),
                ops_per_sec: lat.len() as f64 / secs,
                errors: errors - errors_before,
                p50: pct(&lat, 0.5),
                p99: pct(&lat, 0.99),
                p999: pct(&lat, 0.999),
                primary_rss: rss(primary.pid()),
                replica_rss: rss(replica.pid()),
                primary_disk: dir_size(&primary.data),
                replica_disk: dir_size(&replica.data),
                replica_lag: replica_lag(replica_addr, primary_addr).await,
            };
            errors_before = errors;
            eprintln!("{}", s.csv());
            if let Some(f) = csv.as_mut() {
                std::io::Write::write_all(f, format!("{}\n", s.csv()).as_bytes()).unwrap();
            }
            samples.push(s);
        }
    }

    // Stop the load and collect the models.
    shared.stop.store(true, Ordering::Relaxed);
    let mut model: BTreeMap<String, Slot> = BTreeMap::new();
    for w in workers {
        model.extend(w.await.unwrap());
    }
    let mut failures: Vec<String> = shared.stats.violations.lock().unwrap().clone();

    // The primary against the model.
    let pc = connect(primary_addr).await.unwrap();
    for (id, slot) in &model {
        let actual = read(&pc, id).await.unwrap();
        if actual != slot.acked {
            failures.push(format!(
                "primary {id}: {actual:?}, acknowledged {:?}",
                slot.acked
            ));
        }
    }

    // The replica catches up, then matches the primary.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match replica_lag(replica_addr, primary_addr).await {
            Some(0) => break,
            lag if Instant::now() > deadline => {
                failures.push(format!("replica did not catch up (lag {lag:?})"));
                break;
            }
            _ => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
    let rc = connect(replica_addr).await.unwrap();
    let mut mismatched = 0;
    for id in model.keys() {
        let (p, r) = (read(&pc, id).await.unwrap(), read(&rc, id).await.unwrap());
        if p != r {
            mismatched += 1;
            if mismatched <= 10 {
                failures.push(format!("replica {id}: {r:?}, primary {p:?}"));
            }
        }
    }
    if mismatched > 10 {
        failures.push(format!(
            "... {mismatched} instances differ on the replica in all"
        ));
    }

    // Growth checks.
    type Metric = fn(&Sample) -> Option<u64>;
    let growth: [(&str, Metric); 3] = [
        ("primary RSS", |s| s.primary_rss),
        ("replica RSS", |s| s.replica_rss),
        ("primary disk", |s| Some(s.primary_disk)),
    ];
    let mut report = Vec::new();
    for (what, f) in growth {
        if let Some((mid, last)) = thirds(&samples, f) {
            let pct = (last as f64 / mid.max(1) as f64 - 1.0) * 100.0;
            report.push(format!(
                "{what}: {:.1} MB -> {:.1} MB ({pct:+.1}%)",
                mb(mid),
                mb(last)
            ));
            if pct > args.max_growth_pct {
                failures.push(format!(
                    "{what} kept growing: high-water {:.1} MB in the middle third, {:.1} MB in the last ({pct:+.1}%)",
                    mb(mid),
                    mb(last)
                ));
            }
        }
    }
    let replica_disk = thirds(&samples, |s| Some(s.replica_disk));

    let total_ops = shared.stats.ops.load(Ordering::Relaxed);
    let live = model.values().filter(|s| s.acked.is_some()).count();
    eprintln!();
    println!("## Soak summary");
    println!();
    println!(
        "- duration: {:.1} min, {} restarts",
        start.elapsed().as_secs_f64() / 60.0,
        restarts
    );
    println!(
        "- acknowledged writes: {total_ops}, failed requests: {}",
        shared.stats.errors.load(Ordering::Relaxed)
    );
    println!("- instances at the end: {live} live of {} ids", model.len());
    for r in &report {
        println!("- {r} (high-water, middle third -> last third)");
    }
    if let Some((mid, last)) = replica_disk {
        println!(
            "- replica disk: {:.1} MB -> {:.1} MB (replicas do not compact their WAL)",
            mb(mid),
            mb(last)
        );
    }
    if failures.is_empty() {
        println!("- result: PASS");
    } else {
        println!("- result: FAIL");
        for f in &failures {
            println!("  - {f}");
        }
        drop(primary);
        drop(replica);
        // Keep the data for inspection.
        if args.data_dir.is_none() {
            let _ = tmp.keep();
        }
        eprintln!("data and server logs kept in {}", root.display());
        std::process::exit(1);
    }
}
