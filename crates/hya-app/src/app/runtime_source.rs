//! Common result and declaration format for plugin and MCP sources.
use crate::engine::{RuntimeRefreshError, RuntimeSource, RuntimeSourceId};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub(crate) type SourceId = RuntimeSourceId;
pub(crate) type PreparedResult = Result<RuntimeSource, (SourceId, String)>;

#[derive(Debug, Error)]
pub(crate) enum ReconcileError {
    #[error("desired revision exhausted")]
    RevisionExhausted,
    #[error("duplicate desired source {0}")]
    DuplicateSource(SourceId),
    #[error("stale reconciliation attempt for revision {attempted}; current is {current}")]
    StaleAttempt { attempted: u64, current: u64 },
    #[error("invalid prepared result: {0}")]
    InvalidPrepared(String),
    #[error("source preparation failed for {source_id}: {error}")]
    PreparationFailed { source_id: SourceId, error: String },
    #[error(transparent)]
    Runtime(#[from] RuntimeRefreshError),
}

// The protocol hashes a native-width big-endian length before each field.
pub(crate) fn update_bytes(digest: &mut Sha256, value: &[u8]) {
    digest.update(value.len().to_be_bytes());
    digest.update(value);
}
