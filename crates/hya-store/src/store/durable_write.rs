//! Queue submissions whose result depends on committed SQLite state.

use crate::store::error::sqlite;
use std::any::Any;

use futures::future::BoxFuture;
use hya_domain::domain::{Envelope, Event, EventSeq, SessionId};
use sqlx::{Sqlite, SqliteConnection, Transaction};

use crate::store::{BundleClaim, SessionStore, StoreError};

/// Request to acquire one claim in a guarded append.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ClaimRequest {
    /// Owning bundle identifier.
    pub bundle: String,
    /// Resource key inside the bundle.
    pub claim_key: String,
    /// Requested claim owner.
    pub owner: String,
    /// Lease lifetime in milliseconds, or none for a claim without expiry.
    pub ttl_ms: Option<u64>,
    /// Bundle-provided claim metadata.
    pub metadata: serde_json::Value,
}

/// Atomic event append with optional claim and sequence guards.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct GuardedAppend {
    /// Claim that must still be active when the batch runs.
    pub fence: Option<BundleClaim>,
    /// Expected last event sequence per session.
    pub expect: Vec<(SessionId, EventSeq)>,
    /// Claims to acquire before appending events.
    pub acquire: Vec<ClaimRequest>,
    /// Events to append in order, paired with their destination sessions.
    pub events: Vec<(SessionId, Event)>,
    /// Claims to release after the append.
    pub release: Vec<BundleClaim>,
    /// Content-addressed blob rows as (session, hash, bytes).
    pub blobs: Vec<(SessionId, String, Vec<u8>)>,
}

pub(super) type Value = Box<dyn Any + Send + Sync>;

#[derive(Default)]
pub(super) struct WriteResult {
    pub envelopes: Vec<Envelope>,
    pub value: Option<Value>,
    pub snapshot_written: bool,
}

pub(super) trait Mutation: Send + Sync {
    fn execute<'a>(
        &'a self,
        conn: &'a mut SqliteConnection,
    ) -> BoxFuture<'a, Result<Value, StoreError>>;
}

#[derive(Clone, Copy)]
pub(super) enum MutationKind {
    BundleClaim,
    BundleState,
    Other,
}

#[allow(clippy::large_enum_variant)]
pub(super) enum DurableWrite {
    Guarded(Guards),
    Mutation(MutationKind, Box<dyn Mutation>),
    Snapshot {
        session: SessionId,
        seq: u64,
        reducers_epoch: u64,
        payload: Vec<u8>,
    },
}

pub(super) struct Guards {
    pub(super) fence: Option<BundleClaim>,
    pub(super) expect: Vec<(SessionId, EventSeq)>,
    pub(super) acquire: Vec<ClaimRequest>,
    pub(super) release: Vec<BundleClaim>,
}

impl Guards {
    pub(super) fn fence_only(&self) -> bool {
        self.fence.is_some()
            && self.expect.is_empty()
            && self.acquire.is_empty()
            && self.release.is_empty()
    }

    pub(super) fn bytes(&self) -> usize {
        let claim_bytes =
            |claim: &BundleClaim| claim.bundle.len() + claim.claim_key.len() + claim.owner.len();
        self.fence
            .iter()
            .chain(&self.release)
            .map(claim_bytes)
            .sum::<usize>()
            + self.expect.len() * std::mem::size_of::<(SessionId, EventSeq)>()
            + self
                .acquire
                .iter()
                .map(|request| {
                    request.bundle.len()
                        + request.claim_key.len()
                        + request.owner.len()
                        + request.metadata.to_string().len()
                })
                .sum::<usize>()
    }

    pub(super) fn is_unconditional(&self) -> bool {
        self.fence.is_none()
            && self.expect.is_empty()
            && self.acquire.is_empty()
            && self.release.is_empty()
    }

    pub(super) fn fence_only_claim(&self) -> Option<&BundleClaim> {
        if self.expect.is_empty() && self.acquire.is_empty() && self.release.is_empty() {
            self.fence.as_ref()
        } else {
            None
        }
    }

    pub(super) async fn check_and_acquire(
        &self,
        conn: &mut SqliteConnection,
        now: i64,
    ) -> Result<Vec<BundleClaim>, StoreError> {
        if let Some(fence) = &self.fence {
            SessionStore::fence_bundle_claim_on(conn, fence, now).await?;
        }
        crate::store::expect_last_seqs_on(conn, &self.expect).await?;
        let mut acquired = Vec::with_capacity(self.acquire.len());
        for request in &self.acquire {
            acquired.push(
                SessionStore::acquire_bundle_claim_on(
                    conn,
                    &request.bundle,
                    &request.claim_key,
                    &request.owner,
                    request.ttl_ms,
                    Some(&request.metadata),
                    now,
                )
                .await?,
            );
        }
        Ok(acquired)
    }

    pub(super) async fn release(
        &self,
        conn: &mut SqliteConnection,
        now: i64,
    ) -> Result<(), StoreError> {
        for claim in &self.release {
            SessionStore::release_bundle_claim_on(conn, claim, now).await?;
        }
        Ok(())
    }
}

impl WriteResult {
    pub(super) fn into_value<T: Send + Sync + 'static>(self) -> T {
        let Some(value) = self.value.and_then(|value| value.downcast().ok()) else {
            unreachable!("the writer returns the submitting operation's result type");
        };
        *value
    }
}

pub(super) async fn insert_blobs(
    tx: &mut Transaction<'_, Sqlite>,
    blobs: &[(SessionId, String, Vec<u8>)],
) -> Result<(), StoreError> {
    for (session, hash, content) in blobs {
        sqlx::query(
            "INSERT OR IGNORE INTO file_blob (session_id, hash, size, content) VALUES (?, ?, ?, ?)",
        )
        .bind(session.storage_key())
        .bind(hash)
        .bind(i64::try_from(content.len()).unwrap_or(i64::MAX))
        .bind(content.as_slice())
        .execute(&mut **tx)
        .await
        .map_err(sqlite)?;
    }
    Ok(())
}
