//! Performance baseline: write throughput and latency for each fsync policy.
//!
//! For every (fsync policy, connections) pair, starts a server on a fresh data
//! directory, creates instances, then has each connection apply events as
//! fast as it can for a fixed time, recording every request's latency as the
//! client sees it (network round trip on loopback, WAL append, fsync per the
//! policy, state update). Prints a markdown table and optionally writes JSON.
//!
//!   cargo run --release -p rstmdb-bench --bin baseline -- --duration-secs 20
//!
//! Numbers depend on the machine, and for `every_write` mostly on the disk's
//! fsync latency: publish them together with `--label` describing both.

use clap::Parser;
use rstmdb_client::{Client, ConnectionConfig};
use rstmdb_core::StateMachineEngine;
use rstmdb_server::{Server, ServerConfig};
use rstmdb_wal::{FsyncPolicy, WalConfig};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
#[command(
    name = "baseline",
    about = "Write throughput and latency per fsync policy"
)]
struct Args {
    /// Measured time per run, after the warm-up.
    #[arg(long, default_value_t = 10)]
    duration_secs: u64,

    /// Warm-up time per run, not measured.
    #[arg(long, default_value_t = 2)]
    warmup_secs: u64,

    /// Fsync policies to run: every_write, every_n:N, every_ms:N, never.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "every_write,every_n:100,every_ms:10,never"
    )]
    policies: Vec<String>,

    /// Concurrent client connections to run each policy with.
    #[arg(long, value_delimiter = ',', default_value = "1,32")]
    connections: Vec<usize>,

    /// Instances each connection writes to (round robin).
    #[arg(long, default_value_t = 100)]
    instances_per_connection: usize,

    /// Directory for the runs' data (default: the system temp dir). Put it
    /// on the disk you want to measure.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Description of the machine and disk, recorded with the results.
    #[arg(long, default_value = "")]
    label: String,

    /// Also write the results as JSON here.
    #[arg(long)]
    json: Option<PathBuf>,
}

fn parse_policy(s: &str) -> FsyncPolicy {
    match s {
        "every_write" => FsyncPolicy::EveryWrite,
        "never" => FsyncPolicy::Never,
        _ => {
            if let Some(n) = s.strip_prefix("every_n:") {
                FsyncPolicy::EveryN(n.parse().expect("every_n:<count>"))
            } else if let Some(ms) = s.strip_prefix("every_ms:") {
                FsyncPolicy::EveryMs(ms.parse().expect("every_ms:<millis>"))
            } else {
                panic!("unknown fsync policy {s:?}")
            }
        }
    }
}

struct RunResult {
    policy: String,
    connections: usize,
    ops: usize,
    secs: f64,
    /// Sorted latencies in microseconds.
    latencies: Vec<u32>,
}

impl RunResult {
    fn ops_per_sec(&self) -> f64 {
        self.ops as f64 / self.secs
    }

    /// Latency at quantile `q`, in milliseconds.
    fn pct(&self, q: f64) -> f64 {
        if self.latencies.is_empty() {
            return f64::NAN;
        }
        let i = ((self.latencies.len() as f64 * q).ceil() as usize).clamp(1, self.latencies.len());
        self.latencies[i - 1] as f64 / 1000.0
    }

    fn to_json(&self) -> Value {
        json!({
            "fsync_policy": self.policy,
            "connections": self.connections,
            "ops": self.ops,
            "seconds": self.secs,
            "ops_per_sec": self.ops_per_sec(),
            "latency_ms": {
                "p50": self.pct(0.50),
                "p90": self.pct(0.90),
                "p99": self.pct(0.99),
                "p999": self.pct(0.999),
                "max": self.pct(1.0),
            }
        })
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

async fn client(addr: SocketAddr) -> Client {
    let client = Client::new(ConnectionConfig::new(addr));
    client.connect().await.expect("connect");
    let conn = client.connection();
    tokio::spawn(async move {
        let _ = conn.read_loop().await;
    });
    client
}

async fn run(args: &Args, policy: &str, connections: usize) -> RunResult {
    let base = args.data_dir.clone().unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::TempDir::new_in(&base).unwrap();
    let wal = WalConfig::new(dir.path().join("wal"))
        .with_segment_size(64 * 1024 * 1024)
        .with_fsync_policy(parse_policy(policy));
    let engine = Arc::new(StateMachineEngine::new(wal).unwrap());

    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut config = ServerConfig::new(addr);
    config.max_connections = config.max_connections.max(connections + 8);
    let server = Arc::new(Server::new(config, engine));
    let handle = {
        let server = server.clone();
        tokio::spawn(async move {
            let _ = server.run().await;
        })
    };
    while tokio::net::TcpStream::connect(addr).await.is_err() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    client(addr)
        .await
        .put_machine("m", 1, machine())
        .await
        .unwrap();

    // Set up every connection and its instances first: under every_write
    // creating them takes seconds and must not eat into the measured time.
    let per = args.instances_per_connection;
    let mut setup = Vec::new();
    for w in 0..connections {
        setup.push(tokio::spawn(async move {
            let c = client(addr).await;
            let ids: Vec<String> = (0..per).map(|i| format!("w{w}-i{i}")).collect();
            for id in &ids {
                c.create_instance("m", 1, Some(id), None, None)
                    .await
                    .unwrap();
            }
            (c, ids)
        }));
    }
    let mut ready = Vec::new();
    for s in setup {
        ready.push(s.await.unwrap());
    }

    let measure_from = Instant::now() + Duration::from_secs(args.warmup_secs);
    let deadline = measure_from + Duration::from_secs(args.duration_secs);
    let mut workers = Vec::new();
    for (c, ids) in ready {
        workers.push(tokio::spawn(async move {
            let mut in_b = vec![false; ids.len()];
            let mut latencies = Vec::new();
            let mut n = 0usize;
            loop {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let slot = n % ids.len();
                let event = if in_b[slot] { "BACK" } else { "GO" };
                c.apply_event(&ids[slot], event, Some(json!({"n": n})), None, None)
                    .await
                    .unwrap();
                in_b[slot] = !in_b[slot];
                n += 1;
                if now >= measure_from {
                    latencies.push(now.elapsed().as_micros().min(u32::MAX as u128) as u32);
                }
            }
            latencies
        }));
    }
    let mut latencies = Vec::new();
    for w in workers {
        latencies.extend(w.await.unwrap());
    }
    latencies.sort_unstable();

    server.shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;

    RunResult {
        policy: policy.to_string(),
        connections,
        ops: latencies.len(),
        secs: args.duration_secs as f64,
        latencies,
    }
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let system = format!(
        "{} {}, {} CPUs",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism().map_or(0, |n| n.get())
    );
    eprintln!(
        "baseline: {system}; {}s per run after {}s warm-up",
        args.duration_secs, args.warmup_secs
    );

    let mut results = Vec::new();
    for policy in &args.policies {
        for &connections in &args.connections {
            eprintln!("running {policy} with {connections} connections...");
            results.push(run(&args, policy, connections).await);
        }
    }

    println!(
        "{}",
        if args.label.is_empty() {
            system.clone()
        } else {
            format!("{} ({system})", args.label)
        }
    );
    println!();
    println!(
        "| fsync_policy | connections | ops/s | p50 ms | p90 ms | p99 ms | p99.9 ms | max ms |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|");
    for r in &results {
        println!(
            "| {} | {} | {:.0} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} |",
            r.policy,
            r.connections,
            r.ops_per_sec(),
            r.pct(0.50),
            r.pct(0.90),
            r.pct(0.99),
            r.pct(0.999),
            r.pct(1.0)
        );
    }

    if let Some(path) = &args.json {
        let doc = json!({
            "label": args.label,
            "system": system,
            "version": env!("CARGO_PKG_VERSION"),
            "duration_secs": args.duration_secs,
            "warmup_secs": args.warmup_secs,
            "results": results.iter().map(RunResult::to_json).collect::<Vec<_>>(),
        });
        std::fs::write(path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        eprintln!("wrote {}", path.display());
    }
}
