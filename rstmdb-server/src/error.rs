//! Server error types.

use rstmdb_protocol::ErrorCode;
use thiserror::Error;

/// Server errors.
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("protocol error: {0}")]
    Protocol(#[from] rstmdb_protocol::ProtocolError),

    #[error("core error: {0}")]
    Core(#[from] rstmdb_core::CoreError),

    #[error("storage error: {0}")]
    Storage(#[from] rstmdb_storage::StorageError),

    #[error("WAL error: {0}")]
    Wal(#[from] rstmdb_wal::WalError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("session not authenticated")]
    NotAuthenticated,

    #[error("authentication failed: {0}")]
    AuthFailed(String),

    #[error("invalid request: {0}")]
    InvalidRequest(String),

    #[error("machine version limit exceeded: {0}")]
    MachineVersionLimitExceeded(String),

    #[error("server shutting down")]
    ShuttingDown,

    #[error("TLS configuration error: {0}")]
    TlsConfig(String),

    #[error("TLS handshake failed: {0}")]
    TlsHandshake(String),

    #[error("server is in read-only mode (replica)")]
    ReadOnlyMode,

    #[error("replication timeout: {0}")]
    ReplicationTimeout(String),

    #[error("replication error: {0}")]
    ReplicationError(String),

    #[error("internal error: {0}")]
    Internal(String),

    #[error("not found: {0}")]
    NotFound(String),

    /// An atomic batch did not commit. `committed` is 0 when validation
    /// rejected the batch (nothing was applied).
    #[error("{message}")]
    AtomicBatchFailed {
        /// Index of the failing operation in `ops`.
        index: usize,
        /// Operations committed before the failure.
        committed: usize,
        /// Whether validation rejected the batch before anything was written.
        rejected: bool,
        /// Error code of the failing operation itself.
        op_code: ErrorCode,
        message: String,
    },
}

impl ServerError {
    /// Converts to protocol error code.
    pub fn error_code(&self) -> ErrorCode {
        match self {
            ServerError::Io(_) => ErrorCode::InternalError,
            ServerError::Protocol(_) => ErrorCode::BadRequest,
            ServerError::Core(e) => match e.error_code() {
                "MACHINE_NOT_FOUND" => ErrorCode::MachineNotFound,
                "MACHINE_VERSION_EXISTS" => ErrorCode::MachineVersionExists,
                "INSTANCE_NOT_FOUND" => ErrorCode::InstanceNotFound,
                "INSTANCE_EXISTS" => ErrorCode::InstanceExists,
                "INVALID_TRANSITION" => ErrorCode::InvalidTransition,
                "GUARD_FAILED" => ErrorCode::GuardFailed,
                "GUARD_UNKNOWN" => ErrorCode::GuardUnknown,
                "CONFLICT" => ErrorCode::Conflict,
                "IDEMPOTENCY_CONFLICT" => ErrorCode::IdempotencyConflict,
                "BAD_REQUEST" => ErrorCode::BadRequest,
                "WAL_IO_ERROR" => ErrorCode::WalIoError,
                _ => ErrorCode::InternalError,
            },
            ServerError::Storage(rstmdb_storage::StorageError::Wal(
                rstmdb_wal::WalError::SegmentDetached { .. },
            )) => ErrorCode::WalIoError,
            ServerError::Storage(_) => ErrorCode::InternalError,
            ServerError::Wal(_) => ErrorCode::WalIoError,
            ServerError::Json(_) => ErrorCode::BadRequest,
            ServerError::NotAuthenticated => ErrorCode::Unauthorized,
            ServerError::AuthFailed(_) => ErrorCode::AuthFailed,
            ServerError::InvalidRequest(_) => ErrorCode::BadRequest,
            ServerError::MachineVersionLimitExceeded(_) => ErrorCode::MachineVersionLimitExceeded,
            ServerError::ShuttingDown => ErrorCode::InternalError,
            ServerError::TlsConfig(_) => ErrorCode::InternalError,
            ServerError::TlsHandshake(_) => ErrorCode::InternalError,
            ServerError::ReadOnlyMode => ErrorCode::ReadOnlyMode,
            ServerError::ReplicationTimeout(_) => ErrorCode::ReplicationTimeout,
            ServerError::ReplicationError(_) => ErrorCode::ReplicationError,
            ServerError::Internal(_) => ErrorCode::InternalError,
            ServerError::NotFound(_) => ErrorCode::NotFound,
            ServerError::AtomicBatchFailed {
                rejected, op_code, ..
            } => {
                if *rejected {
                    ErrorCode::BadRequest
                } else {
                    *op_code
                }
            }
        }
    }

    /// Returns whether this error is retryable.
    pub fn is_retryable(&self) -> bool {
        self.error_code().is_retryable()
    }
}
