//! Persistence failures retain their cause without requiring the driver in consumers.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;

use hya_domain::domain::{ProjectId, SessionId};

/// Errors returned by session repositories and their reducers.
#[derive(Clone, Error, Debug)]
pub enum StoreError {
    /// A bundle-owned projection reducer failed.
    #[error("projection reducer: {0}")]
    Reducer(String),
    /// Underlying sqlx/SQLite I/O or query error.
    #[error("sqlite: {0}")]
    Sqlite(#[source] Arc<DatabaseFailure>),
    /// A queued submission cannot fit in the store's WAL.
    #[error("submission exceeds the {ceiling}-byte WAL limit")]
    WalPayloadTooLarge {
        /// Configured WAL ceiling in bytes.
        ceiling: u64,
    },
    /// Migration runner failure while applying `migrations/`.
    #[error("migrate: {0}")]
    Migrate(#[source] Arc<dyn std::error::Error + Send + Sync>),
    /// The session database predates the v2 schema baseline.
    #[error("database at `{path}` uses an unsupported or pre-v2 schema ({reason})")]
    UnsupportedDatabase {
        /// Path to the unmigrated database file (or `<memory>`).
        path: String,
        /// Reason the schema check failed.
        reason: String,
    },
    /// JSON (de)serialization of event payloads or metadata.
    #[error("json: {0}")]
    Json(#[source] Arc<serde_json::Error>),
    /// An event-log row cannot be decoded under the current event contract.
    #[error("event log decode failed for session {session} at sequence {seq}: {source}")]
    EventDecode {
        /// Owning session of the stored row.
        session: SessionId,
        /// Global event-log sequence.
        seq: i64,
        /// JSON error, including an unrecognized event tag when applicable.
        #[source]
        source: Arc<serde_json::Error>,
    },
    /// A stored session key is not a current `hysec_` text key.
    #[error("session key data: {0}")]
    SessionKeyData(String),
    /// Corrupt or invalid `bundle_state` input or row data.
    #[error("bundle state: {0}")]
    BundleStateData(String),
    /// Optimistic-concurrency version mismatch on `bundle_state`.
    #[error("bundle state `{bundle}` ({scope}/{key}) version conflict")]
    BundleStateConflict {
        /// Owning bundle identifier.
        bundle: String,
        /// Logical scope within the bundle.
        scope: String,
        /// Entry key within `(bundle, scope)`.
        key: String,
    },
    /// Bundle claim could not be acquired because an active non-expired lease already exists.
    #[error("bundle claim `{claim_key}` for bundle `{bundle}` is already held")]
    BundleClaimConflict {
        /// Owning bundle identifier.
        bundle: String,
        /// Claimed resource key.
        claim_key: String,
    },
    /// Claim fence, renewal, or release failed: owner, epoch, expiry, or state no longer matches.
    #[error("bundle claim `{claim_key}` for bundle `{bundle}` is stale or expired")]
    StaleBundleClaim {
        /// Owning bundle identifier.
        bundle: String,
        /// Claimed resource key.
        claim_key: String,
    },
    /// A batch expected a session's log to end at a sequence it has moved past.
    #[error("session {session} log ends at {actual}, not the expected {expected}")]
    StaleSessionSeq {
        /// Session whose log moved.
        session: SessionId,
        /// Last sequence the caller expected.
        expected: u64,
        /// Last sequence in the log.
        actual: u64,
    },
    /// Takeover / recover found no active claim for this bundle key.
    #[error("bundle claim `{claim_key}` for bundle `{bundle}` has no active claim")]
    BundleClaimUnavailable {
        /// Owning bundle identifier.
        bundle: String,
        /// Claimed resource key.
        claim_key: String,
    },
    /// Corrupt or invalid `bundle_claim` input or row data.
    #[error("bundle claim data: {0}")]
    BundleClaimData(String),
    /// Event failed pre-append validation.
    #[error("invalid event: {0}")]
    InvalidEvent(String),
    /// Raw SQLite transactions cannot cross a committed writer handoff.
    #[error("writer delegated to successor; use a guarded append for durable events")]
    WriterDelegated,
    /// Another runtime/store handle owns the exclusive runtime-owner lock.
    #[error("RUNTIME_OWNER_BUSY: runtime owner lock is already held")]
    RuntimeOwnerBusy,
    /// Startup recovery requires this store to hold the matching owner claim.
    #[error("RUNTIME_OWNER_CLAIM_REQUIRED: matching runtime owner claim is required")]
    RuntimeOwnerClaimRequired,
    /// Runtime-owner lock file I/O failed.
    #[error("runtime owner lock {path}: {source}")]
    RuntimeOwnerLock {
        /// Lock-file path used by this store.
        path: PathBuf,
        /// Underlying filesystem failure.
        #[source]
        source: Arc<std::io::Error>,
    },
    /// Corrupt or invalid persisted model effort preference data.
    #[error("model effort preference {field}: {detail}")]
    InvalidPreferenceData {
        /// Field that failed validation.
        field: &'static str,
        /// Validation detail.
        detail: String,
    },
    /// A Project name is empty or only whitespace.
    #[error("PROJECT_NAME_EMPTY: a project needs a non-empty name")]
    ProjectNameEmpty,
    /// A Project was given no roots; a Project has at least one.
    #[error("PROJECT_ROOTS_EMPTY: a project needs at least one root")]
    ProjectRootsEmpty,
    /// A Project root (or a path to resolve) is not an absolute path.
    #[error("PROJECT_ROOT_NOT_ABSOLUTE: {path:?} is not an absolute path")]
    ProjectRootNotAbsolute {
        /// Path as given.
        path: String,
    },
    /// A Project root (or a path to resolve) cannot be normalized lexically.
    #[error("PROJECT_ROOT_INVALID: {path:?}: {reason}")]
    ProjectRootInvalid {
        /// Path as given.
        path: String,
        /// Why the path was rejected.
        reason: &'static str,
    },
    /// No Project with this id exists.
    #[error("PROJECT_NOT_FOUND: project {project} does not exist")]
    ProjectNotFound {
        /// Requested Project.
        project: ProjectId,
    },
    /// A Project cannot be deleted while non-archived root sessions use it.
    #[error("PROJECT_IN_USE: project {project} has {sessions} non-archived session(s)")]
    ProjectInUse {
        /// Project whose delete was refused.
        project: ProjectId,
        /// Non-archived root sessions that reference it.
        sessions: u64,
    },
    /// Corrupt `project` / `project_root` row data.
    #[error("project data: {0}")]
    ProjectData(String),
    /// A bounded storage operation exceeded its timeout.
    #[error("storage timeout during {operation} after {timeout:?}")]
    StorageTimeout {
        /// Bounded operation name.
        operation: &'static str,
        /// Configured wait timeout.
        timeout: Duration,
    },
    /// Operation refused because the write queue is degraded or halted.
    #[error("store is degraded: {reason}")]
    StoreDegraded {
        /// First fault or timeout reason recorded on the store.
        reason: String,
    },
}

/// Classification provided by the storage driver when an operation fails.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum FailureClass {
    Permanent,
    Storage,
    Contention,
}

#[derive(Debug, Error)]
#[error("{source}")]
pub struct DatabaseFailure {
    pub class: FailureClass,
    #[source]
    pub source: Box<dyn std::error::Error + Send + Sync>,
}

impl StoreError {
    /// Whether this error is a transient storage, locking, or timeout fault
    /// rather than a constraint, decoding, or domain failure.
    #[must_use]
    pub fn is_storage_fault(&self) -> bool {
        match self {
            Self::StorageTimeout { .. } | Self::StoreDegraded { .. } => true,
            Self::Sqlite(err) => err.class != FailureClass::Permanent,
            _ => false,
        }
    }

    /// Whether a rejected write can succeed if resubmitted once the writer
    /// recovers: a degraded queue, a storage timeout, or SQLite lock
    /// contention (`SQLITE_BUSY` / `SQLITE_LOCKED`).
    pub fn is_transient_write_fault(&self) -> bool {
        match self {
            Self::StorageTimeout { .. } | Self::StoreDegraded { .. } => true,
            Self::Sqlite(err) => err.class == FailureClass::Contention,
            _ => false,
        }
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(Arc::new(error))
    }
}
