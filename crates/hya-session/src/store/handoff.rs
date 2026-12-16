//! Compatibility metadata and the mutations supported across a writer transition.
use super::{BundleClaim, BundleStateEntry, GuardedAppend, SavedPermission, StoreError};
use futures::future::BoxFuture;
use hya_domain::domain::{Envelope, Event, FinishCause, SessionId};
use serde::{Deserialize, Serialize};

/// Compatibility classification for an embedded SQLite schema migration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationCompat {
    /// Additive-only DDL (`CREATE TABLE IF NOT EXISTS`, `CREATE INDEX`,
    /// nullable `ALTER TABLE ... ADD COLUMN`, or equivalent index/trigger
    /// refinements) that preserves every query issued by older binaries on the
    /// same `schema_meta.format_version = 2` baseline.
    #[default]
    OnlineAdditive,
    /// Destructive or structural DDL (table rebuilds, column drops/renames,
    /// namespace moves, or `schema_meta.format_version` changes) that must not
    /// execute while an older daemon still holds active pinned sessions.
    BreakingRequiresDrain,
}

impl MigrationCompat {
    /// Canonical string representation persisted in `schema_meta`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnlineAdditive => "online_additive",
            Self::BreakingRequiresDrain => "breaking_requires_drain",
        }
    }

    /// Parse a compatibility value stored in `schema_meta`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "online_additive" => Some(Self::OnlineAdditive),
            "breaking_requires_drain" => Some(Self::BreakingRequiresDrain),
            _ => None,
        }
    }

    /// Combine two compatibility requirements, returning the stricter level.
    #[must_use]
    pub const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::BreakingRequiresDrain, _) | (_, Self::BreakingRequiresDrain) => {
                Self::BreakingRequiresDrain
            }
            (Self::OnlineAdditive, Self::OnlineAdditive) => Self::OnlineAdditive,
        }
    }
}

/// Return type of [`DelegatedWriteTransport::append_guarded`].
pub type GuardedAppendResult = Result<(Vec<Envelope>, Vec<BundleClaim>), StoreError>;

/// Remote write transport used only by a draining predecessor server process after
/// handing SQLite writer ownership to its successor.
pub trait DelegatedWriteTransport: Send + Sync {
    /// Forward an event/blob batch to the sole SQLite writer and return committed envelopes.
    fn append_events(
        &self,
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
        interactive: bool,
    ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>>;

    /// Forward a guarded append batch (fences, expected seqs, claims, events, blobs).
    fn append_guarded(&self, batch: GuardedAppend) -> BoxFuture<'_, GuardedAppendResult>;

    /// Forward a `bundle_state` upsert/CAS mutation.
    fn put_scoped_bundle_state(
        &self,
        bundle: String,
        scope: String,
        key: String,
        value: Vec<u8>,
        expected_version: Option<u64>,
    ) -> BoxFuture<'_, Result<BundleStateEntry, StoreError>>;

    /// Forward a `bundle_state` deletion.
    fn delete_scoped_bundle_state(
        &self,
        bundle: String,
        scope: String,
        key: String,
    ) -> BoxFuture<'_, Result<bool, StoreError>>;

    /// Forward a `bundle_claim` acquire mutation.
    fn acquire_bundle_claim_at(
        &self,
        bundle: String,
        claim_key: String,
        owner: String,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<BundleClaim, StoreError>>;

    /// Forward a `bundle_claim` renew mutation.
    fn renew_bundle_claim_at(
        &self,
        claim: BundleClaim,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<BundleClaim, StoreError>>;

    /// Forward a `bundle_claim` release mutation.
    fn release_bundle_claim_at(
        &self,
        claim: BundleClaim,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Forward a `saved_permission` insert.
    fn save_permission(&self, entry: SavedPermission) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Forward a `saved_permission` delete.
    fn remove_saved_permission(&self, id: String) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Forward `close_open_turns` terminalization.
    fn close_open_turns(
        &self,
        session: SessionId,
        cause: FinishCause,
        reason: String,
    ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>>;
}

/// The successor also reclaims log space when the predecessor releases its reader.
pub trait SuccessorWriter: DelegatedWriteTransport {
    fn predecessor_disconnected(&self) -> BoxFuture<'_, ()>;
}
