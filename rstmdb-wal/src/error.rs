//! WAL error types.

use thiserror::Error;

/// Errors that can occur during WAL operations.
#[derive(Debug, Error)]
pub enum WalError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("record corrupted at offset {offset}: CRC mismatch (expected {expected:#x}, got {actual:#x})")]
    CorruptedRecord {
        offset: u64,
        expected: u32,
        actual: u32,
    },

    #[error("invalid record header at offset {offset}: {reason}")]
    InvalidHeader { offset: u64, reason: String },

    #[error("record too large: {size} bytes (max {max})")]
    RecordTooLarge { size: usize, max: usize },

    #[error("segment not found: {0}")]
    SegmentNotFound(u64),

    #[error("WAL offset {requested} is before earliest available {earliest}")]
    OffsetTooOld { requested: u64, earliest: u64 },

    #[error("WAL sequence {requested} is before earliest available {earliest}")]
    SequenceTooOld { requested: u64, earliest: u64 },

    #[error("WAL is closed")]
    Closed,

    #[error("invalid WAL state: {0}")]
    InvalidState(String),

    /// The open segment is no longer the file at its path, so a write could
    /// not be recovered after a restart. Sticky until the WAL is reopened.
    #[error(
        "WAL segment {path} is no longer the file this server writes to ({reason}); \
         writes are refused until the server is restarted"
    )]
    SegmentDetached { path: String, reason: String },

    /// A write or fsync of the open segment failed in a way that leaves its
    /// on-disk state unknown (after a failed fsync the kernel may already
    /// have dropped the dirty pages). Sticky until the WAL is reopened. The
    /// outcome of the write that failed is unknown: it may or may not be
    /// present after a restart.
    #[error(
        "WAL segment {path} could not be written safely ({reason}); \
         writes are refused until the server is restarted"
    )]
    WriteFailed { path: String, reason: String },

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

impl WalError {
    /// Returns whether this error is retryable.
    pub fn is_retryable(&self) -> bool {
        matches!(self, WalError::Io(_))
    }

    /// Whether the WAL has latched into refusing every write until restart
    /// ([`WalError::SegmentDetached`] or [`WalError::WriteFailed`]).
    pub fn is_fail_closed(&self) -> bool {
        matches!(
            self,
            WalError::SegmentDetached { .. } | WalError::WriteFailed { .. }
        )
    }
}
