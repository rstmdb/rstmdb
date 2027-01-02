//! rstmdb - State Machine Database
//!
//! A TCP-based state machine database with WAL durability and snapshot compaction.

use clap::{Args, Parser, Subcommand};
use rstmdb_core::StateMachineEngine;
use rstmdb_server::auth::TokenValidator;
use rstmdb_server::{
    run_metrics_server, tls, CompactionManager, Config, Metrics, ReplicaClient, ReplicationManager,
    ReplicationRole, Server, ServerConfig,
};
use rstmdb_storage::SnapshotStore;
use rstmdb_wal::{FsyncPolicy, Wal, WalConfig};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing_subscriber::EnvFilter;

/// rstmdb — state machine database with WAL durability.
#[derive(Parser)]
#[command(name = "rstmdb", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the database server (this is also the default with no subcommand).
    Serve,
    /// Create a physical backup of a data directory into a `.rstmbak` archive.
    ///
    /// The server should be stopped (or point at a replica's data dir) for a
    /// fully consistent snapshot.
    Backup(BackupArgs),
    /// Restore a `.rstmbak` archive into a data directory. The server must be
    /// stopped; it replays the restored WAL on next start.
    Restore(RestoreArgs),
    /// Verify a `.rstmbak` archive's manifest and per-file checksums.
    Verify(VerifyArgs),
}

#[derive(Args)]
struct BackupArgs {
    /// Data directory to back up. Required — pass explicitly, or set
    /// RSTMDB_CONFIG to reuse the server's configured storage.data_dir.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Output archive path, or "-" for stdout.
    #[arg(short, long, default_value = "-")]
    output: String,
    /// Compression: gzip | none.
    #[arg(long, default_value = "gzip")]
    compression: String,
}

#[derive(Args)]
struct RestoreArgs {
    /// Archive to restore (path, or "-" for stdin).
    archive: String,
    /// Data directory to restore into. Required — pass explicitly, or set
    /// RSTMDB_CONFIG to reuse the server's configured storage.data_dir.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Overwrite a non-empty data directory.
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
struct VerifyArgs {
    /// Archive to verify (path, or "-" for stdin).
    archive: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // Arms the I/O fail points named in FAILPOINTS (crash-test builds only).
    #[cfg(feature = "failpoints")]
    let _failpoints = {
        tracing::warn!(
            "Built with fail points: FAILPOINTS={:?}",
            std::env::var("FAILPOINTS").ok()
        );
        fail::FailScenario::setup()
    };

    match Cli::parse().command {
        None | Some(Command::Serve) => serve().await,
        Some(Command::Backup(args)) => run_backup(args),
        Some(Command::Restore(args)) => run_restore(args),
        Some(Command::Verify(args)) => run_verify(args),
    }
}

/// Runs the database server (the default when no subcommand is given).
async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    // Load configuration (from file if RSTMDB_CONFIG is set, then env overrides)
    let mut config = match Config::load() {
        Ok(c) => {
            if std::env::var("RSTMDB_CONFIG").is_ok() {
                tracing::info!(
                    "Loaded config from {}",
                    std::env::var("RSTMDB_CONFIG").unwrap()
                );
            }
            c
        }
        Err(e) => {
            // If a config file was explicitly specified, fail on error
            if std::env::var("RSTMDB_CONFIG").is_ok() {
                tracing::error!("Failed to load config: {}", e);
                return Err(e.into());
            }
            // Otherwise fall back to defaults
            tracing::info!("Using default configuration");
            Config::default()
        }
    };

    // Load auth secrets from external file if configured
    if let Err(e) = config.load_secrets() {
        tracing::error!("Failed to load auth secrets: {}", e);
        return Err(e.into());
    }

    // Load replication auth secrets from external file if configured
    if let Err(e) = config.replication.load_secrets() {
        tracing::error!("Failed to load replication auth secrets: {}", e);
        return Err(e.into());
    }

    tracing::info!("Starting rstmdb server");
    tracing::info!("  Bind address: {}", config.network.bind_addr);
    tracing::info!("  Data directory: {}", config.storage.data_dir.display());
    if config.storage.max_machine_versions > 0 {
        tracing::info!(
            "  Max machine versions: {}",
            config.storage.max_machine_versions
        );
    }

    // Log auth config
    if config.auth.required {
        if config.auth.token_hashes.is_empty() {
            tracing::error!("auth.required=true but no tokens configured!");
            return Err("Authentication required but no tokens configured".into());
        }
        tracing::info!(
            "  Authentication: enabled ({} token(s))",
            config.auth.token_hashes.len()
        );
    } else {
        tracing::info!("  Authentication: disabled");
    }

    // Validate and log TLS config
    if let Err(e) = config.tls.validate() {
        tracing::error!("TLS configuration error: {}", e);
        return Err(e.into());
    }

    // Validate and log replication config
    if let Err(e) = config.replication.validate() {
        tracing::error!("Replication configuration error: {}", e);
        return Err(e.into());
    }

    // Validate cross-section constraints (e.g. FLUSH_ALL vs replication).
    if let Err(e) = config.validate() {
        tracing::error!("Configuration error: {}", e);
        return Err(e.into());
    }

    // Warn if a plaintext replication token is configured
    if config.replication.auth_token.is_some() {
        tracing::warn!(
            "replication.auth_token is set in plaintext — prefer replication.auth_token_hashes \
             (generate with: rstmdb-cli hash-token <token>) or replication.auth_secrets_file"
        );
    }

    match config.replication.role {
        ReplicationRole::Primary => {
            let auth_state = if config.replication.auth_required() {
                format!(
                    "auth: {} hash(es)",
                    config.replication.resolved_token_hashes().len()
                )
            } else {
                "auth: disabled".to_string()
            };
            tracing::info!(
                "  Replication: primary ({} mode, {})",
                if config.replication.mode == rstmdb_server::ReplicationMode::Sync {
                    "sync"
                } else {
                    "async"
                },
                auth_state,
            );
        }
        ReplicationRole::Replica => {
            tracing::info!(
                "  Replication: replica (upstream: {})",
                config.replication.upstream.as_deref().unwrap_or("?")
            );
        }
        ReplicationRole::Standalone => {
            tracing::info!("  Replication: standalone (disabled)");
        }
    }

    let tls_acceptor = if config.tls.enabled {
        let acceptor = tls::create_tls_acceptor(&config.tls)?;
        tracing::info!("  TLS: enabled");
        if config.tls.require_client_cert {
            tracing::info!("  mTLS: enabled (client certificate required)");
        }
        Some(acceptor)
    } else {
        tracing::info!("  TLS: disabled");
        None
    };

    // Create data directories
    let wal_dir = config.storage.wal_dir();
    let snapshot_dir = config.storage.snapshots_dir();
    std::fs::create_dir_all(&wal_dir)?;
    std::fs::create_dir_all(&snapshot_dir)?;

    tracing::info!("  WAL directory: {}", wal_dir.display());
    tracing::info!("  Snapshot directory: {}", snapshot_dir.display());

    // Configure WAL
    let fsync_policy = match config.storage.fsync_policy {
        rstmdb_server::config::FsyncPolicy::EveryWrite => FsyncPolicy::EveryWrite,
        rstmdb_server::config::FsyncPolicy::EveryN(n) => FsyncPolicy::EveryN(n),
        rstmdb_server::config::FsyncPolicy::EveryMs(ms) => FsyncPolicy::EveryMs(ms),
        rstmdb_server::config::FsyncPolicy::Never => FsyncPolicy::Never,
    };
    let wal_config = WalConfig::new(&wal_dir)
        .with_segment_size(config.storage.wal_segment_size())
        .with_fsync_policy(fsync_policy);

    // Open the snapshot store first: recovery needs it. One store is shared
    // by the command handler and the compaction manager.
    let snapshot_store = Arc::new(SnapshotStore::open(&snapshot_dir)?);

    // Recover: persisted machines + instance snapshots, then the remaining WAL.
    // This also runs on replicas. A replica never writes snapshots itself, so
    // any it has came with its WAL: from a primary backup restored into its
    // data dir (the documented way to rebuild one after compaction), or from
    // its own past as a primary. Either way snapshot offsets and local WAL
    // offsets come from the same WAL, and entries the replica appends later
    // land past every snapshot. Skipping them would recover only the WAL tail
    // of a restored backup and leave the replica silently diverged.
    let recovery = snapshot_store.load_recovery_state()?;

    // Create state machine engine
    let engine = Arc::new(
        StateMachineEngine::new_with_options(
            wal_config,
            recovery,
            rstmdb_core::EngineOptions {
                max_idempotency_keys: config.storage.max_idempotency_keys_per_instance,
            },
        )?
        .with_allow_instance_recreate(config.storage.allow_instance_recreate),
    );

    // A FLUSH_ALL marker newer than the snapshot store (crash before the
    // store was cleared): recovery already ignored the stale files, now
    // delete them so compaction never sees them.
    if let Some(flush_offset) = engine.last_flush_offset() {
        let discarded = snapshot_store.discard_before(flush_offset)?;
        if discarded > 0 {
            tracing::info!(
                "Discarded {} snapshots older than FLUSH_ALL at offset {}",
                discarded,
                flush_offset
            );
        }
    }

    // Create metrics if enabled
    let (metrics, shutdown_tx) = if config.metrics.enabled {
        let metrics = Arc::new(Metrics::new()?);
        metrics.set_wal(engine.wal().clone());
        let (shutdown_tx, _) = broadcast::channel::<()>(1);
        tracing::info!("  Metrics: enabled at {}", config.metrics.bind_addr);
        (Some(metrics), Some(shutdown_tx))
    } else {
        tracing::info!("  Metrics: disabled");
        (None, None)
    };

    // Configure server with snapshot, auth, TLS, and metrics support
    let mut server_config = ServerConfig::new(config.network.bind_addr);
    server_config.auth_required = config.auth.required;
    server_config.max_machine_versions = config.storage.max_machine_versions;
    server_config.allow_flush_all = config.storage.allow_flush_all;
    server_config.read_only = config.replication.is_replica();
    if let Some(acceptor) = tls_acceptor {
        server_config = server_config.with_tls(acceptor);
    }
    if let Some(ref m) = metrics {
        server_config = server_config.with_metrics(m.clone());
    }
    let mut server = Server::with_snapshot_store_and_auth(
        server_config,
        engine.clone(),
        snapshot_store.clone(),
        &config.auth,
    );

    // Set up replication based on role
    let _replication_manager = if config.replication.is_primary() {
        let repl_shutdown = server.subscribe_shutdown();
        // Client-auth validator, used as the replication fallback so an
        // operator who enables client auth but forgets a replication token
        // doesn't leave replication as an unauthenticated side-door. Built even
        // when token_hashes is empty (required but misconfigured) so it fails
        // closed rather than open.
        let fallback_validator = if config.auth.required {
            Some(TokenValidator::new(config.auth.token_hashes.clone()))
        } else {
            None
        };
        let mgr = ReplicationManager::new(
            config.replication.clone(),
            engine.clone(),
            repl_shutdown,
            metrics.clone(),
            fallback_validator,
        );
        // Positions of the replicas connected before this start were in
        // memory only: keep their segments for the retention window.
        mgr.hold_floor_after_restart();
        server.set_replication_manager(mgr.clone());
        Some(mgr)
    } else {
        None
    };

    let server = Arc::new(server);

    // Create and start compaction manager
    let sweeper_store = snapshot_store.clone();
    let compaction_manager = Arc::new(CompactionManager::new(
        engine.clone(),
        snapshot_store,
        config.compaction.clone(),
    ));

    // Shared gate so hot-backup staging and auto-compaction never overlap:
    // staging holds it while copying WAL segments/snapshots, compaction holds
    // it while mutating them.
    let compaction_gate = std::sync::Arc::new(parking_lot::Mutex::new(()));
    compaction_manager.set_compaction_gate(compaction_gate.clone());

    // Primary: never compact WAL segments a connected replica still needs.
    if let Some(ref mgr) = _replication_manager {
        compaction_manager.set_replica_floor(mgr.compaction_floor_source());
    }

    // Clear any staging dir orphaned by a previous crash.
    rstmdb_server::BackupRegistry::clean_staging_dir(&config.storage.data_dir);

    server.set_compaction_gate(compaction_gate.clone());

    // Reap abandoned hot-backup cursors every minute (10-min TTL).
    let backup_registry = server.backup_registry();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            tick.tick().await;
            backup_registry.sweep_expired(std::time::Duration::from_secs(600));
        }
    });

    // Replicas should not run compaction — it's a write operation that produces
    // snapshot files and could interact with WAL replay on restart. Compaction
    // is the primary's responsibility; replicas can reset or be rebuilt if disk
    // usage becomes a concern.
    let compaction_enabled = !config.replication.is_replica();

    // Log compaction config
    if !compaction_enabled {
        tracing::info!("  Auto-compaction: disabled (replica mode)");
    } else if config.compaction.is_disabled() {
        tracing::info!("  Auto-compaction: disabled");
    } else {
        tracing::info!(
            "  Auto-compaction: enabled (events={}, size={}MB)",
            config.compaction.events_threshold,
            config.compaction.size_threshold_mb
        );
    }

    // Spawn compaction manager (primary/standalone only)
    let compaction_handle = if compaction_enabled {
        let cm = compaction_manager.clone();
        Some(tokio::spawn(async move {
            cm.run().await;
        }))
    } else {
        None
    };

    // Tombstone retention sweep runs on every node. Replicas only purge
    // memory: snapshot files are the primary's, as with compaction.
    let retention_secs = config.storage.effective_tombstone_retention_secs();
    let mut sweeper = rstmdb_server::TombstoneSweeper::new(engine.clone(), retention_secs);
    if !config.replication.is_replica() {
        sweeper = sweeper.with_snapshot_store(sweeper_store, compaction_gate.clone());
    }
    if let Some(ref m) = metrics {
        sweeper = sweeper.with_metrics(m.clone());
    }
    let sweeper_handle = if retention_secs > 0 {
        tracing::info!("  Tombstone retention: {}s", retention_secs);
        if !config.storage.allow_instance_recreate {
            tracing::warn!(
                "storage.tombstone_retention_secs={} with allow_instance_recreate=false: \
                 deleted instance IDs can be re-created once their tombstone is purged",
                retention_secs
            );
        }
        let sweeper = Arc::new(sweeper);
        let shutdown_rx = server.subscribe_shutdown();
        Some(tokio::spawn(sweeper.run(shutdown_rx)))
    } else if config.storage.tombstone_retention_secs.is_none() {
        tracing::info!("  Tombstone retention: forever (allow_instance_recreate=false)");
        None
    } else {
        tracing::info!("  Tombstone retention: forever");
        None
    };

    // Spawn replica client if in replica mode
    let replica_handle = if config.replication.is_replica() {
        let upstream = config.replication.upstream.clone().unwrap();
        let auth_token = config.replication.auth_token.clone();
        let mut replica_client = ReplicaClient::new(
            config.replication.clone(),
            engine.clone(),
            upstream,
            auth_token,
        )
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        if let Some(ref m) = metrics {
            replica_client = replica_client.with_metrics(m.clone());
        }
        let replica_client = Arc::new(replica_client);
        // Give the server's handler a handle so `REPLICATION_STATUS` requests
        // can read this replica's lag.
        server.set_replica_client(replica_client.clone());
        let shutdown_rx = server.subscribe_shutdown();
        let client_for_task = replica_client.clone();
        Some(tokio::spawn(async move {
            client_for_task.run(shutdown_rx).await;
        }))
    } else {
        None
    };

    // Spawn metrics server if enabled
    let metrics_handle = if let (Some(ref m), Some(ref tx)) = (&metrics, &shutdown_tx) {
        let metrics_clone = m.clone();
        let shutdown_rx = tx.subscribe();
        let metrics_addr = config.metrics.bind_addr;
        Some(tokio::spawn(async move {
            if let Err(e) = run_metrics_server(metrics_addr, metrics_clone, shutdown_rx).await {
                tracing::error!("Metrics server error: {}", e);
            }
        }))
    } else {
        None
    };

    // Spawn periodic gauge refresher so WAL/instance/machine gauges stay
    // accurate on read-only replicas (which don't trigger write-path updates)
    // and to pick up any changes the write handlers missed.
    let gauge_refresher_handle = if let (Some(ref m), Some(ref tx)) = (&metrics, &shutdown_tx) {
        let engine_clone = engine.clone();
        let metrics_clone = m.clone();
        let shutdown_rx = tx.subscribe();
        Some(tokio::spawn(async move {
            rstmdb_server::metrics::run_gauge_refresher(
                engine_clone,
                metrics_clone,
                std::time::Duration::from_secs(5),
                shutdown_rx,
            )
            .await;
        }))
    } else {
        None
    };

    // Spawn shutdown signal handler
    let shutdown_server = server.clone();
    let shutdown_compaction = compaction_manager.clone();
    let shutdown_metrics = shutdown_tx;
    tokio::spawn(async move {
        let signal = shutdown_signal().await;
        tracing::info!("Received {}, stopping server...", signal);
        shutdown_server.shutdown();
        shutdown_compaction.shutdown();
        if let Some(tx) = shutdown_metrics {
            let _ = tx.send(());
        }
    });

    // Run server (blocks until shutdown)
    server.run().await?;

    // Wait for compaction manager to stop (if it was spawned)
    if let Some(handle) = compaction_handle {
        let _ = handle.await;
    }

    // Wait for metrics server to stop
    if let Some(handle) = metrics_handle {
        let _ = handle.await;
    }

    // Wait for replica client to stop
    if let Some(handle) = replica_handle {
        let _ = handle.await;
    }

    // Wait for tombstone sweeper to stop
    if let Some(handle) = sweeper_handle {
        let _ = handle.await;
    }

    // Wait for gauge refresher to stop
    if let Some(handle) = gauge_refresher_handle {
        let _ = handle.await;
    }

    // Sync WAL before exit
    if let Err(e) = engine.wal().sync() {
        tracing::error!("Failed to sync WAL on shutdown: {}", e);
    }

    tracing::info!("Server stopped");
    Ok(())
}

/// Resolves on SIGINT (Ctrl+C) or, on Unix, SIGTERM — the signal container
/// runtimes such as Kubernetes and Docker send before killing the process.
/// Returns the signal name for logging.
async fn shutdown_signal() -> &'static str {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!("Failed to listen for SIGINT: {}", e);
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(e) => {
                tracing::error!("Failed to listen for SIGTERM: {}", e);
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => "SIGINT",
        _ = terminate => "SIGTERM",
    }
}

// ===========================================================================
// Backup / restore / verify subcommands (offline; server should be stopped)
// ===========================================================================

/// Resolves the data dir from an explicit `--data-dir` or `RSTMDB_CONFIG`.
///
/// There is deliberately **no default** — backing up/restoring the wrong
/// directory silently is worse than failing, so the caller must name the data
/// dir explicitly (directly or via the same config the server uses). Reports the
/// resolved path (and its source) to stderr.
fn resolve_data_dir(explicit: Option<PathBuf>) -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Some(d) = explicit {
        eprintln!("data_dir: {} (from --data-dir)", d.display());
        return Ok(d);
    }
    if let Ok(cfg_path) = std::env::var("RSTMDB_CONFIG") {
        let c = Config::load()?;
        eprintln!(
            "data_dir: {} (from RSTMDB_CONFIG={})",
            c.storage.data_dir.display(),
            cfg_path
        );
        return Ok(c.storage.data_dir);
    }
    Err(
        "no data directory specified — pass --data-dir <path>, or set \
         RSTMDB_CONFIG=<file> to use the same data_dir as the server. \
         (A server running in a container keeps its data in a volume; run the \
         backup inside the container or against that volume's path.)"
            .into(),
    )
}

/// Reads the WAL head `(offset, sequence)` for the backup manifest, without side
/// effects on a populated data dir. Returns `(0, 0)` if the WAL isn't openable.
fn wal_head(data_dir: &Path) -> (u64, u64) {
    let wal_dir = data_dir.join("wal");
    // Only open if segments already exist — avoids creating an empty WAL here.
    let has_segments = std::fs::read_dir(&wal_dir)
        .map(|it| {
            it.filter_map(|e| e.ok())
                .any(|e| e.path().extension().map(|x| x == "wal").unwrap_or(false))
        })
        .unwrap_or(false);
    if !has_segments {
        return (0, 0);
    }
    // Read-only: a server may be running on this data dir.
    match Wal::open_read_only(WalConfig::new(&wal_dir).with_fsync_policy(FsyncPolicy::Never)) {
        Ok(wal) => {
            let seq = wal.next_sequence().saturating_sub(1);
            let off = wal.latest_offset().map(|o| o.as_u64()).unwrap_or(0);
            (off, seq)
        }
        Err(_) => (0, 0),
    }
}

fn run_backup(args: BackupArgs) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = resolve_data_dir(args.data_dir)?;
    let compression = match args.compression.as_str() {
        "gzip" => rstmdb_backup::Compression::Gzip,
        "none" => rstmdb_backup::Compression::None,
        other => return Err(format!("unknown compression '{other}' (use gzip|none)").into()),
    };

    let (wal_head_offset, wal_head_sequence) = wal_head(&data_dir);
    let meta = rstmdb_backup::ManifestMeta {
        rstmdb_version: env!("CARGO_PKG_VERSION").to_string(),
        wal_head_offset,
        wal_head_sequence,
        machine_count: None,
        instance_count: None,
        source: Some(serde_json::json!({
            "tool": "rstmdb backup",
            "data_dir": data_dir.display().to_string(),
        })),
    };

    let manifest = if args.output == "-" {
        let stdout = std::io::stdout();
        let w = std::io::BufWriter::new(stdout.lock());
        rstmdb_backup::write_backup(&data_dir, meta, compression, w)?
    } else {
        let f = std::fs::File::create(&args.output)?;
        rstmdb_backup::write_backup(&data_dir, meta, compression, std::io::BufWriter::new(f))?
    };

    eprintln!(
        "backup ok: {} segments, {} snapshots, wal head seq={} offset={} -> {}",
        manifest.segment_count,
        manifest.snapshot_count,
        manifest.wal_head_sequence,
        manifest.wal_head_offset,
        if args.output == "-" {
            "stdout"
        } else {
            &args.output
        }
    );
    Ok(())
}

fn run_restore(args: RestoreArgs) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = resolve_data_dir(args.data_dir)?;
    std::fs::create_dir_all(&data_dir)?;

    let manifest = if args.archive == "-" {
        let stdin = std::io::stdin();
        rstmdb_backup::read_backup(std::io::BufReader::new(stdin.lock()), &data_dir, args.force)?
    } else {
        let f = std::fs::File::open(&args.archive)?;
        rstmdb_backup::read_backup(std::io::BufReader::new(f), &data_dir, args.force)?
    };

    eprintln!(
        "restore ok: {} files ({} segments, {} snapshots, created {}) into {}",
        manifest.files.len(),
        manifest.segment_count,
        manifest.snapshot_count,
        manifest.created_at,
        data_dir.display(),
    );
    eprintln!("start the server on this data dir to replay and serve the restored state.");
    Ok(())
}

fn run_verify(args: VerifyArgs) -> Result<(), Box<dyn std::error::Error>> {
    let manifest = if args.archive == "-" {
        let stdin = std::io::stdin();
        rstmdb_backup::verify_backup(std::io::BufReader::new(stdin.lock()))?
    } else {
        let f = std::fs::File::open(&args.archive)?;
        rstmdb_backup::verify_backup(std::io::BufReader::new(f))?
    };
    println!("{}", serde_json::to_string_pretty(&manifest)?);
    eprintln!(
        "verify ok: checksums match ({} files)",
        manifest.files.len()
    );
    Ok(())
}
