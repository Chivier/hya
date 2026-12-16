//! Generic bundle-scoped lease/claim table (`bundle_claim`).
//!
//! Replaces the v1 domain-specific `resident_actor_claim` table with a generic
//! `(bundle, claim_key)` lease carrying `owner`, monotonic `epoch`, optional
//! TTL `expires_at`, and opaque JSON `metadata`.

use super::claim_sql::{decode_claim, validate_bundle, validate_bundle_and_key};
use crate::store::error::sqlite;
use hya_domain::domain::{OwnerRunId, now_millis};

use crate::store::durable_write::MutationKind;
use crate::store::{SessionStore, StoreError, StoreTransaction};

/// Active or recovered bundle-scoped lease/claim.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BundleClaim {
    /// Owning bundle identifier.
    pub bundle: String,
    /// Resource key claimed within the bundle.
    pub claim_key: String,
    /// Current owner identifier.
    pub owner: String,
    /// Monotonic claim incarnation epoch (`>= 1`).
    pub epoch: u64,
    /// Optional expiry timestamp in Unix epoch milliseconds (`None` = no TTL).
    pub expires_at: Option<i64>,
    /// Opaque JSON metadata attached to the lease.
    pub metadata: serde_json::Value,
    /// Unix epoch milliseconds when this incarnation was acquired.
    pub acquired_at: i64,
    /// Unix epoch milliseconds when this lease was last updated/renewed.
    pub updated_at: i64,
}

impl SessionStore {
    /// Atomically acquire a never-claimed, released, or expired lease at the current time.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleClaimConflict`] if an active non-expired lease exists,
    /// [`StoreError::BundleClaimData`] for invalid inputs, or SQLite errors.
    pub async fn acquire_bundle_claim(
        &self,
        bundle: &str,
        claim_key: &str,
        owner: &str,
        ttl_ms: Option<u64>,
        metadata: Option<&serde_json::Value>,
    ) -> Result<BundleClaim, StoreError> {
        self.acquire_bundle_claim_at(bundle, claim_key, owner, ttl_ms, metadata, now_millis())
            .await
    }

    /// Atomically acquire a lease using an explicit `now_ms` timestamp (useful for deterministic tests).
    ///
    /// # Errors
    /// Returns [`StoreError::BundleClaimConflict`] if an active non-expired lease exists,
    /// [`StoreError::BundleClaimData`] for invalid inputs, or SQLite errors.
    pub async fn acquire_bundle_claim_at(
        &self,
        bundle: &str,
        claim_key: &str,
        owner: &str,
        ttl_ms: Option<u64>,
        metadata: Option<&serde_json::Value>,
        now_ms: i64,
    ) -> Result<BundleClaim, StoreError> {
        if let Some(transport) = self.handoff.delegated_or_wait().await {
            return transport
                .acquire_bundle_claim_at(
                    bundle.to_owned(),
                    claim_key.to_owned(),
                    owner.to_owned(),
                    ttl_ms,
                    metadata.cloned(),
                    now_ms,
                )
                .await;
        }
        let bytes = bundle.len()
            + claim_key.len()
            + owner.len()
            + metadata.map_or(0, |value| value.to_string().len());
        self.mutate(
            MutationKind::BundleClaim,
            bytes,
            (
                bundle.to_owned(),
                claim_key.to_owned(),
                owner.to_owned(),
                metadata.cloned(),
            ),
            move |(bundle, claim_key, owner, metadata), conn| {
                Box::pin(Self::acquire_bundle_claim_on(
                    conn,
                    bundle,
                    claim_key,
                    owner,
                    ttl_ms,
                    metadata.as_ref(),
                    now_ms,
                ))
            },
        )
        .await
    }

    /// Renew an active, non-expired lease held by `claim`'s exact `(owner, epoch)`.
    ///
    /// # Errors
    /// Returns [`StoreError::StaleBundleClaim`] if the lease was released, expired, or taken over.
    pub async fn renew_bundle_claim(
        &self,
        claim: &BundleClaim,
        ttl_ms: Option<u64>,
        metadata: Option<&serde_json::Value>,
    ) -> Result<BundleClaim, StoreError> {
        self.renew_bundle_claim_at(claim, ttl_ms, metadata, now_millis())
            .await
    }

    /// Renew a lease using an explicit `now_ms` timestamp.
    ///
    /// # Errors
    /// Returns [`StoreError::StaleBundleClaim`] if the lease was released, expired, or taken over.
    pub async fn renew_bundle_claim_at(
        &self,
        claim: &BundleClaim,
        ttl_ms: Option<u64>,
        metadata: Option<&serde_json::Value>,
        now_ms: i64,
    ) -> Result<BundleClaim, StoreError> {
        if let Some(transport) = self.handoff.delegated_or_wait().await {
            return transport
                .renew_bundle_claim_at(claim.clone(), ttl_ms, metadata.cloned(), now_ms)
                .await;
        }
        let bytes = claim.bundle.len()
            + claim.claim_key.len()
            + claim.owner.len()
            + metadata.map_or(0, |value| value.to_string().len());
        self.mutate(
            MutationKind::BundleClaim,
            bytes,
            (claim.clone(), metadata.cloned()),
            move |(claim, metadata), conn| {
                Box::pin(Self::renew_bundle_claim_on(
                    conn,
                    claim,
                    ttl_ms,
                    metadata.as_ref(),
                    now_ms,
                ))
            },
        )
        .await
    }

    /// Release a lease matching `claim`'s exact `(bundle, claim_key, owner, epoch)`.
    ///
    /// Repeating a matching release is idempotent; a newer owner or bumped epoch
    /// returns [`StoreError::StaleBundleClaim`].
    ///
    /// # Errors
    /// Returns [`StoreError::StaleBundleClaim`] when fenced out, or SQLite errors.
    pub async fn release_bundle_claim(&self, claim: &BundleClaim) -> Result<(), StoreError> {
        self.release_bundle_claim_at(claim, now_millis()).await
    }

    /// Release a lease using an explicit `now_ms` timestamp.
    ///
    /// # Errors
    /// Returns [`StoreError::StaleBundleClaim`] when fenced out, or SQLite errors.
    pub async fn release_bundle_claim_at(
        &self,
        claim: &BundleClaim,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        if let Some(transport) = self.handoff.delegated_or_wait().await {
            return transport
                .release_bundle_claim_at(claim.clone(), now_ms)
                .await;
        }
        let bytes = claim.bundle.len() + claim.claim_key.len() + claim.owner.len();
        self.mutate(
            MutationKind::BundleClaim,
            bytes,
            claim.clone(),
            move |claim, conn| Box::pin(Self::release_bundle_claim_on(conn, claim, now_ms)),
        )
        .await
    }

    /// Take over an active claim under runtime ownership (startup crash recovery),
    /// atomically bumping its epoch and returning `(new_claim, previous_epoch)`.
    ///
    /// # Errors
    /// Returns [`StoreError::RuntimeOwnerClaimRequired`] if this store does not hold
    /// `owner_run_id`, [`StoreError::BundleClaimUnavailable`] if no active row exists,
    /// or SQLite errors.
    pub async fn takeover_bundle_claim(
        &self,
        bundle: &str,
        claim_key: &str,
        new_owner: &str,
        owner_run_id: OwnerRunId,
        ttl_ms: Option<u64>,
        metadata: Option<&serde_json::Value>,
    ) -> Result<(BundleClaim, u64), StoreError> {
        let bytes = bundle.len()
            + claim_key.len()
            + new_owner.len()
            + metadata.map_or(0, |value| value.to_string().len());
        self.mutate_owned(
            owner_run_id,
            MutationKind::BundleClaim,
            bytes,
            (
                bundle.to_owned(),
                claim_key.to_owned(),
                new_owner.to_owned(),
                metadata.cloned(),
            ),
            move |(bundle, claim_key, new_owner, metadata), conn| {
                Box::pin(Self::takeover_bundle_claim_on(
                    conn,
                    bundle,
                    claim_key,
                    new_owner,
                    ttl_ms,
                    metadata.as_ref(),
                    now_millis(),
                ))
            },
        )
        .await
    }

    /// Point-check whether `claim` is still active, un-expired, and owned by `(owner, epoch)`.
    ///
    /// # Errors
    /// Returns [`StoreError::StaleBundleClaim`] if stale or expired, or SQLite errors.
    pub async fn validate_bundle_claim(&self, claim: &BundleClaim) -> Result<(), StoreError> {
        self.validate_bundle_claim_at(claim, now_millis()).await
    }

    /// Point-check `claim` against `now_ms`.
    ///
    /// # Errors
    /// Returns [`StoreError::StaleBundleClaim`] if stale or expired, or SQLite errors.
    pub async fn validate_bundle_claim_at(
        &self,
        claim: &BundleClaim,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        claim
            .active_query(now_ms)?
            .fetch_optional(self.read_pool_checked()?)
            .await
            .map_err(sqlite)?
            .map(|_| ())
            .ok_or_else(|| claim.stale())
    }

    /// Fence `claim` inside an open [`StoreTransaction`] (acquiring SQLite's writer lock).
    ///
    /// # Errors
    /// Returns [`StoreError::StaleBundleClaim`] if stale or expired, or SQLite errors.
    pub async fn fence_bundle_claim_in_tx_at(
        tx: &mut StoreTransaction<'_>,
        claim: &BundleClaim,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        Self::fence_bundle_claim_on(tx, claim, now_ms).await
    }

    /// Fetch the active, non-expired claim for `(bundle, claim_key)` at `now_ms`.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleClaimData`] for invalid inputs or SQLite errors.
    pub async fn get_bundle_claim_at(
        &self,
        bundle: &str,
        claim_key: &str,
        now_ms: i64,
    ) -> Result<Option<BundleClaim>, StoreError> {
        validate_bundle_and_key(bundle, claim_key)?;
        let row = sqlx::query(
            "SELECT bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at \
             FROM bundle_claim \
             WHERE bundle = ? AND claim_key = ? AND state = 'active' \
               AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(bundle)
        .bind(claim_key)
        .bind(now_ms)
        .fetch_optional(self.read_pool_checked()?)
        .await
        .map_err(sqlite)?;
        row.map(decode_claim).transpose()
    }

    /// List all active, non-expired claims for `bundle` at `now_ms`.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleClaimData`] for invalid inputs or SQLite errors.
    pub async fn list_active_bundle_claims_at(
        &self,
        bundle: &str,
        now_ms: i64,
    ) -> Result<Vec<BundleClaim>, StoreError> {
        validate_bundle(bundle)?;
        let rows = sqlx::query(
            "SELECT bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at \
             FROM bundle_claim \
             WHERE bundle = ? AND state = 'active' \
               AND (expires_at IS NULL OR expires_at > ?) \
             ORDER BY claim_key",
        )
        .bind(bundle)
        .bind(now_ms)
        .fetch_all(self.read_pool_checked()?)
        .await
        .map_err(sqlite)?;
        rows.into_iter().map(decode_claim).collect()
    }
}
