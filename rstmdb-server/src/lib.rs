//! # rstmdb-server
//!
//! TCP server for rstmdb.
//!
//! This crate provides:
//! - TCP connection handling with async I/O
//! - Protocol framing and message dispatch
//! - Session management
//! - Command handlers for all RCP operations
//! - Token-based authentication
//! - Automatic compaction
//! - Optional TLS support

pub mod auth;
mod backup;
mod blocking;
pub mod broadcast;
pub mod compaction;
pub mod config;
pub mod error;
pub mod handler;
pub mod metrics;
pub mod replication;
pub mod server;
pub mod session;
pub mod stream;
pub mod tls;
pub mod tombstones;

#[cfg(test)]
pub(crate) mod test_support;

pub use auth::TokenValidator;
pub use backup::{backup_head, BackupOpError, BackupRegistry, BeginOutcome, CHUNK_SIZE};
pub use broadcast::{EventBroadcaster, EventFilter, InstanceEvent, Subscription, SubscriptionType};
pub use compaction::CompactionManager;
pub use config::{
    AuthConfig, CompactionConfig, Config, MetricsConfig, NetworkConfig, ReplicationConfig,
    ReplicationMode, ReplicationRole, StorageConfig, TlsConfig,
};
pub use error::ServerError;
pub use handler::CommandHandler;
pub use metrics::{run_metrics_server, Metrics};
pub use replication::{ReplicaClient, ReplicationManager};
pub use server::{Server, ServerConfig};
pub use session::Session;
pub use tombstones::TombstoneSweeper;
