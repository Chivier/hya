//! Shared SQLite handles and the lifetime of a store's runtime claim.
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::preference_cache::PreferenceCache;
use super::projection_cache::ProjectionCache;
use super::runtime_owner::RuntimeOwnerState;
use super::session_index::SessionSummaryIndex;
use super::session_placement::{PlacementFeed, SessionPlacementObserver};
use super::write_queue::WriteQueue;
use super::write_routing::WriterHandoffState;
use super::{OwnerRunId, StoreError};
use hya_install_layout::database::DatabasePaths;

#[derive(Clone, Debug)]
pub(super) struct MemoryFallbackInfo {
    pub(super) path: PathBuf,
    pub(super) reason: String,
}

/// SQLite-backed session event log, bundle storage/claims, and related tables.
///
/// Construct with [`SessionStore::connect`] (file) or [`SessionStore::connect_memory`].
/// Projection is folded on read via `hya_domain::domain::Projection` — there is no separate
/// materialized read model; folds are cached (in-process and as durable
/// snapshots) as a pure cache of that reducer, shared by every clone.
#[derive(Clone)]
pub struct SessionStore {
    pub(super) writer_pool: sqlx::SqlitePool,
    pub(super) read_pool: sqlx::SqlitePool,
    pub(super) interactive_reads: sqlx::SqlitePool,
    pub(super) write_queue: Option<WriteQueue>,
    pub(super) read_timeout: Duration,
    pub(super) runtime_owner: Arc<RuntimeOwnerState>,
    pub(super) projections: Arc<ProjectionCache>,
    pub(super) placements: Arc<PlacementFeed>,
    pub(super) session_index: Arc<SessionSummaryIndex>,
    pub(super) preferences: Arc<PreferenceCache>,
    pub(super) pending_resume_nonempty: Arc<AtomicBool>,
    pub(super) read_only: bool,
    pub(super) project_changes_indexed: bool,
    pub(super) memory_fallback: Option<Arc<MemoryFallbackInfo>>,
    pub(super) exit_reported: Arc<std::sync::atomic::AtomicBool>,
    pub(super) handoff: Arc<WriterHandoffState>,
    /// In-memory stores only: an idle connection that keeps the database
    /// alive. SQLite drops an in-memory database with its last connection,
    /// and the pool closes its one connection when a query future is dropped
    /// mid-flight (a cancelled turn), reconnecting to a fresh, empty database.
    pub(super) _memory_keeper: Option<Arc<Mutex<sqlx::SqliteConnection>>>,
}

impl SessionStore {
    /// Enqueue placement changes from the writer before reading a startup snapshot.
    /// Retain the observer while subscribed. It runs under the writer's
    /// publication barrier and must only enqueue the supplied change.
    pub fn observe_session_placements(&self, observer: &Arc<SessionPlacementObserver>) {
        self.placements.subscribe(observer);
    }

    /// On-disk database and runtime files, when this store is file-backed.
    pub fn paths(&self) -> Option<&DatabasePaths> {
        self.runtime_owner.paths()
    }

    /// Claim this store as the runtime owner for startup recovery and Workflow control.
    ///
    /// File-backed stores hold an exclusive lock next to the canonical SQLite file
    /// until explicitly released after drain or every clone of this store is dropped.
    /// In-memory stores retain the
    /// owner identity in the store instance. Repeating the claim with the same owner
    /// is idempotent; a different owner is rejected while the claim is held.
    pub fn claim_runtime_owner(&self, owner: OwnerRunId) -> Result<(), StoreError> {
        self.runtime_owner.claim(owner)
    }
    /// Release this store's runtime-owner claim before a successor opens it.
    /// The caller must have quiesced all writes first.
    pub fn release_runtime_owner(&self, owner: OwnerRunId) -> Result<(), StoreError> {
        self.runtime_owner.release(owner)
    }

    /// Require a matching runtime-owner claim before a startup-only mutation.
    pub(crate) fn require_runtime_owner(&self, owner: OwnerRunId) -> Result<(), StoreError> {
        self.runtime_owner.require(owner)
    }
}
