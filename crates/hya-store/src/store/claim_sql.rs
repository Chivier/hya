//! Lease validation and transaction-local claim operations. No queue submission.
use super::{BundleClaim, SessionStore, StoreError};
use crate::store::error::sqlite;
use sqlx::Row;

pub(super) fn validate_claim_args(
    bundle: &str,
    claim_key: &str,
    owner: &str,
) -> Result<(), StoreError> {
    validate_bundle_and_key(bundle, claim_key)?;
    if owner.trim().is_empty() {
        return Err(StoreError::BundleClaimData(
            "owner must not be empty".to_string(),
        ));
    }
    Ok(())
}

pub(super) fn validate_bundle_and_key(bundle: &str, claim_key: &str) -> Result<(), StoreError> {
    validate_bundle(bundle)?;
    if claim_key.is_empty() {
        return Err(StoreError::BundleClaimData(
            "claim_key must not be empty".to_string(),
        ));
    }
    Ok(())
}

pub(super) fn validate_bundle(bundle: &str) -> Result<(), StoreError> {
    if bundle.trim().is_empty() {
        return Err(StoreError::BundleClaimData(
            "bundle identifier must not be empty".to_string(),
        ));
    }
    Ok(())
}

fn compute_expires_at(now_ms: i64, ttl_ms: Option<u64>) -> Option<i64> {
    ttl_ms.map(|ttl| now_ms.saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX)))
}

impl BundleClaim {
    pub(super) fn checked_epoch(&self) -> Result<i64, StoreError> {
        validate_claim_args(&self.bundle, &self.claim_key, &self.owner)?;
        if self.epoch == 0 {
            return Err(StoreError::BundleClaimData(
                "claim epoch must be >= 1".to_string(),
            ));
        }
        i64::try_from(self.epoch).map_err(|_| {
            StoreError::BundleClaimData("claim epoch exceeds SQLite INTEGER range".into())
        })
    }

    pub(super) fn stale(&self) -> StoreError {
        StoreError::StaleBundleClaim {
            bundle: self.bundle.clone(),
            claim_key: self.claim_key.clone(),
        }
    }

    pub(super) fn active_query(
        &self,
        now_ms: i64,
    ) -> Result<
        sqlx::query::QueryScalar<'_, sqlx::Sqlite, i64, sqlx::sqlite::SqliteArguments<'_>>,
        StoreError,
    > {
        let epoch = self.checked_epoch()?;
        Ok(sqlx::query_scalar(
            "SELECT 1 FROM bundle_claim \
             WHERE bundle = ? AND claim_key = ? AND owner = ? AND epoch = ? \
               AND state = 'active' AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(&self.bundle)
        .bind(&self.claim_key)
        .bind(&self.owner)
        .bind(epoch)
        .bind(now_ms))
    }
}

pub(super) fn decode_claim(row: sqlx::sqlite::SqliteRow) -> Result<BundleClaim, StoreError> {
    let epoch_raw: i64 = row.try_get("epoch").map_err(sqlite)?;
    let epoch = u64::try_from(epoch_raw)
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| StoreError::BundleClaimData("invalid claim epoch".to_string()))?;
    let metadata_str: String = row.try_get("metadata").map_err(sqlite)?;
    let metadata = serde_json::from_slice(metadata_str.as_bytes()).map_err(|err| {
        StoreError::BundleClaimData(format!("invalid claim metadata JSON: {err}"))
    })?;
    Ok(BundleClaim {
        bundle: row.try_get("bundle").map_err(sqlite)?,
        claim_key: row.try_get("claim_key").map_err(sqlite)?,
        owner: row.try_get("owner").map_err(sqlite)?,
        epoch,
        expires_at: row.try_get("expires_at").map_err(sqlite)?,
        metadata,
        acquired_at: row.try_get("acquired_at").map_err(sqlite)?,
        updated_at: row.try_get("updated_at").map_err(sqlite)?,
    })
}

impl SessionStore {
    pub(super) async fn acquire_bundle_claim_on(
        conn: &mut sqlx::SqliteConnection,
        bundle: &str,
        claim_key: &str,
        owner: &str,
        ttl_ms: Option<u64>,
        metadata: Option<&serde_json::Value>,
        now_ms: i64,
    ) -> Result<BundleClaim, StoreError> {
        validate_claim_args(bundle, claim_key, owner)?;
        let expires_at = compute_expires_at(now_ms, ttl_ms);
        let metadata_json = match metadata {
            Some(value) => serde_json::to_string(value)?,
            None => "{}".to_string(),
        };
        let row = sqlx::query(
            "INSERT INTO bundle_claim \
             (bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at, state) \
             VALUES (?, ?, ?, 1, ?, ?, ?, ?, 'active') \
             ON CONFLICT(bundle, claim_key) DO UPDATE SET \
                 owner = excluded.owner, \
                 epoch = bundle_claim.epoch + 1, \
                 expires_at = excluded.expires_at, \
                 metadata = excluded.metadata, \
                 acquired_at = excluded.acquired_at, \
                 updated_at = excluded.updated_at, \
                 state = 'active' \
             WHERE (bundle_claim.state = 'released' \
                    OR (bundle_claim.expires_at IS NOT NULL AND bundle_claim.expires_at <= ?)) \
               AND bundle_claim.epoch < 9223372036854775807 \
             RETURNING bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at",
        )
        .bind(bundle)
        .bind(claim_key)
        .bind(owner)
        .bind(expires_at)
        .bind(metadata_json)
        .bind(now_ms)
        .bind(now_ms)
        .bind(now_ms)
        .fetch_optional(&mut *conn)
        .await.map_err(sqlite)?;

        match row {
            Some(row) => decode_claim(row),
            None => Err(StoreError::BundleClaimConflict {
                bundle: bundle.to_owned(),
                claim_key: claim_key.to_owned(),
            }),
        }
    }
    pub(super) async fn release_bundle_claim_on(
        conn: &mut sqlx::SqliteConnection,
        claim: &BundleClaim,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let epoch = claim.checked_epoch()?;
        let updated = sqlx::query(
            "UPDATE bundle_claim SET state = 'released', updated_at = ? \
             WHERE bundle = ? AND claim_key = ? AND owner = ? AND epoch = ? AND state = 'active'",
        )
        .bind(now_ms)
        .bind(&claim.bundle)
        .bind(&claim.claim_key)
        .bind(&claim.owner)
        .bind(epoch)
        .execute(&mut *conn)
        .await
        .map_err(sqlite)?;
        if updated.rows_affected() == 1 {
            return Ok(());
        }
        let state: Option<String> = sqlx::query_scalar(
            "SELECT state FROM bundle_claim \
             WHERE bundle = ? AND claim_key = ? AND owner = ? AND epoch = ?",
        )
        .bind(&claim.bundle)
        .bind(&claim.claim_key)
        .bind(&claim.owner)
        .bind(epoch)
        .fetch_optional(&mut *conn)
        .await
        .map_err(sqlite)?;
        if state.as_deref() == Some("released") {
            return Ok(());
        }
        Err(claim.stale())
    }
    pub(super) async fn takeover_bundle_claim_on(
        conn: &mut sqlx::SqliteConnection,
        bundle: &str,
        claim_key: &str,
        new_owner: &str,
        ttl_ms: Option<u64>,
        metadata: Option<&serde_json::Value>,
        now_ms: i64,
    ) -> Result<(BundleClaim, u64), StoreError> {
        validate_claim_args(bundle, claim_key, new_owner)?;
        let expires_at = compute_expires_at(now_ms, ttl_ms);
        let metadata_json = metadata.map(serde_json::to_string).transpose()?;
        let row = sqlx::query(
            "UPDATE bundle_claim SET \
                 owner = ?, \
                 epoch = epoch + 1, \
                 expires_at = ?, \
                 metadata = COALESCE(?, metadata), \
                 updated_at = ? \
             WHERE bundle = ? AND claim_key = ? AND state = 'active' \
               AND epoch < 9223372036854775807 \
             RETURNING bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at",
        )
        .bind(new_owner)
        .bind(expires_at)
        .bind(metadata_json)
        .bind(now_ms)
        .bind(bundle)
        .bind(claim_key)
        .fetch_optional(conn)
        .await.map_err(sqlite)?;
        let Some(row) = row else {
            return Err(StoreError::BundleClaimUnavailable {
                bundle: bundle.to_owned(),
                claim_key: claim_key.to_owned(),
            });
        };
        let claim = decode_claim(row)?;
        let previous_epoch = claim.epoch.saturating_sub(1);
        Ok((claim, previous_epoch))
    }
    pub(super) async fn renew_bundle_claim_on(
        conn: &mut sqlx::SqliteConnection,
        claim: &BundleClaim,
        ttl_ms: Option<u64>,
        metadata: Option<&serde_json::Value>,
        now_ms: i64,
    ) -> Result<BundleClaim, StoreError> {
        let epoch = claim.checked_epoch()?;
        let expires_at = compute_expires_at(now_ms, ttl_ms);
        let metadata_json = metadata.map(serde_json::to_string).transpose()?;
        let row = sqlx::query(
            "UPDATE bundle_claim SET \
                 expires_at = ?, \
                 metadata = COALESCE(?, metadata), \
                 updated_at = ? \
             WHERE bundle = ? AND claim_key = ? AND owner = ? AND epoch = ? \
               AND state = 'active' \
               AND (expires_at IS NULL OR expires_at > ?) \
             RETURNING bundle, claim_key, owner, epoch, expires_at, metadata, acquired_at, updated_at",
        )
        .bind(expires_at)
        .bind(metadata_json)
        .bind(now_ms)
        .bind(&claim.bundle)
        .bind(&claim.claim_key)
        .bind(&claim.owner)
        .bind(epoch)
        .bind(now_ms)
        .fetch_optional(conn)
        .await.map_err(sqlite)?;
        decode_claim(row.ok_or_else(|| claim.stale())?)
    }
    pub(super) async fn fence_bundle_claim_on(
        conn: &mut sqlx::SqliteConnection,
        claim: &BundleClaim,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        claim
            .active_query(now_ms)?
            .fetch_optional(conn)
            .await
            .map_err(sqlite)?
            .map(|_| ())
            .ok_or_else(|| claim.stale())
    }
}
