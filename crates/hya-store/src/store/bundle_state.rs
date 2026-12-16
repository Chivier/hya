//! Generic bundle-scoped key/value state storage (`bundle_state`).

use crate::store::error::sqlite;
use hya_domain::domain::now_millis;
use sqlx::Row;

use crate::store::durable_write::MutationKind;
use crate::store::{SessionStore, StoreError};

/// One row stored in `bundle_state`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BundleStateEntry {
    /// Owning bundle identifier.
    pub bundle: String,
    /// Logical scope within the bundle (empty string for unscoped legacy keys).
    pub scope: String,
    /// Key within `(bundle, scope)`.
    pub key: String,
    /// Raw stored bytes.
    pub value: Vec<u8>,
    /// Monotonic optimistic-concurrency version counter (`>= 1`).
    pub version: u64,
    /// Unix epoch milliseconds when the entry was last written.
    pub updated_at: i64,
}

fn validate_bundle_and_key(bundle: &str, key: &str) -> Result<(), StoreError> {
    if bundle.trim().is_empty() {
        return Err(StoreError::BundleStateData(
            "bundle identifier must not be empty".to_string(),
        ));
    }
    if key.is_empty() {
        return Err(StoreError::BundleStateData(
            "bundle_state key must not be empty".to_string(),
        ));
    }
    Ok(())
}

fn validate_bundle(bundle: &str) -> Result<(), StoreError> {
    if bundle.trim().is_empty() {
        return Err(StoreError::BundleStateData(
            "bundle identifier must not be empty".to_string(),
        ));
    }
    Ok(())
}

impl SessionStore {
    /// Read the full [`BundleStateEntry`] (including `scope`, `version`, and
    /// `updated_at`) for injective `(bundle, scope, key)`.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn get_scoped_bundle_state_entry(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, StoreError> {
        validate_bundle_and_key(bundle, key)?;
        let bundle_owned = bundle.to_owned();
        let scope_owned = scope.to_owned();
        let key_owned = key.to_owned();
        self.run_read_bounded("get_scoped_bundle_state_entry", async |conn| {
            let row = sqlx::query(
                "SELECT bundle, scope, key, value, version, updated_at \
                 FROM bundle_state WHERE bundle = ? AND scope = ? AND key = ?",
            )
            .bind(bundle_owned)
            .bind(scope_owned)
            .bind(key_owned)
            .fetch_optional(conn)
            .await
            .map_err(sqlite)?;
            row.map(decode_entry).transpose()
        })
        .await
    }

    /// Write `(bundle, scope, key)` atomically with optional optimistic-concurrency
    /// `expected_version` CAS, returning the persisted entry with its new monotonic
    /// `version`.
    ///
    /// - `expected_version == None`: unconditional upsert (inserts at version `1`,
    ///   or increments existing `version` by `1`).
    /// - `expected_version == Some(0)`: insert-only; fails with
    ///   [`StoreError::BundleStateConflict`] if the row already exists.
    /// - `expected_version == Some(v)` (`v >= 1`): conditional update; succeeds only
    ///   when the row exists with `version == v` and increments it to `v + 1`, else
    ///   fails with [`StoreError::BundleStateConflict`].
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateConflict`] on CAS mismatch,
    /// [`StoreError::BundleStateData`] for invalid inputs, or SQLite errors.
    pub async fn put_scoped_bundle_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: &[u8],
        expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, StoreError> {
        validate_bundle_and_key(bundle, key)?;
        if let Some(transport) = self.handoff.delegated_or_wait().await {
            return transport
                .put_scoped_bundle_state(
                    bundle.to_owned(),
                    scope.to_owned(),
                    key.to_owned(),
                    value.to_vec(),
                    expected_version,
                )
                .await;
        }
        self.mutate(
            MutationKind::BundleState,
            bundle.len() + scope.len() + key.len() + value.len(),
            (
                bundle.to_owned(),
                scope.to_owned(),
                key.to_owned(),
                value.to_vec(),
            ),
            move |(bundle, scope, key, value), conn| {
                Box::pin(async move {
                    let now = now_millis();
                    let row = match expected_version {
            None => {
                sqlx::query(
                    "INSERT INTO bundle_state (bundle, scope, key, value, version, updated_at) \
                     VALUES (?, ?, ?, ?, 1, ?) \
                     ON CONFLICT(bundle, scope, key) DO UPDATE SET \
                         value = excluded.value, \
                         version = bundle_state.version + 1, \
                         updated_at = excluded.updated_at \
                     RETURNING bundle, scope, key, value, version, updated_at",
                )
                .bind(bundle)
                .bind(scope)
                .bind(key)
                .bind(value)
                .bind(now)
                .fetch_optional(conn)
                .await.map_err(sqlite)?
            }
            Some(0) => {
                sqlx::query(
                    "INSERT OR IGNORE INTO bundle_state \
                     (bundle, scope, key, value, version, updated_at) \
                     VALUES (?, ?, ?, ?, 1, ?) \
                     RETURNING bundle, scope, key, value, version, updated_at",
                )
                .bind(bundle)
                .bind(scope)
                .bind(key)
                .bind(value)
                .bind(now)
                .fetch_optional(conn)
                .await.map_err(sqlite)?
            }
            Some(expected) => {
                let expected_i64 = i64::try_from(expected).map_err(|_| {
                    StoreError::BundleStateData(
                        "expected_version exceeds SQLite INTEGER range".to_string(),
                    )
                })?;
                sqlx::query(
                    "UPDATE bundle_state \
                     SET value = ?, version = version + 1, updated_at = ? \
                     WHERE bundle = ? AND scope = ? AND key = ? AND version = ? \
                     RETURNING bundle, scope, key, value, version, updated_at",
                )
                .bind(value)
                .bind(now)
                .bind(bundle)
                .bind(scope)
                .bind(key)
                .bind(expected_i64)
                .fetch_optional(conn)
                .await.map_err(sqlite)?
            }
        };
                    let Some(row) = row else {
                        return Err(StoreError::BundleStateConflict {
                            bundle: bundle.clone(),
                            scope: scope.clone(),
                            key: key.clone(),
                        });
                    };
                    decode_entry(row)
                })
            },
        )
        .await
    }

    /// Delete injective `(bundle, scope, key)`. Returns `true` if a row existed.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn delete_scoped_bundle_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<bool, StoreError> {
        validate_bundle_and_key(bundle, key)?;
        if let Some(transport) = self.handoff.delegated_or_wait().await {
            return transport
                .delete_scoped_bundle_state(bundle.to_owned(), scope.to_owned(), key.to_owned())
                .await;
        }
        self.mutate(
            MutationKind::BundleState,
            bundle.len() + scope.len() + key.len(),
            (bundle.to_owned(), scope.to_owned(), key.to_owned()),
            move |(bundle, scope, key), conn| {
                Box::pin(async move {
                    let res = sqlx::query(
                        "DELETE FROM bundle_state WHERE bundle = ? AND scope = ? AND key = ?",
                    )
                    .bind(bundle)
                    .bind(scope)
                    .bind(key)
                    .execute(conn)
                    .await
                    .map_err(sqlite)?;
                    Ok(res.rows_affected() > 0)
                })
            },
        )
        .await
    }

    /// List entries under injective `(bundle, scope)` matching optional `prefix`,
    /// sorted by key.
    ///
    /// # Errors
    /// Returns [`StoreError::BundleStateData`] for invalid inputs or SQLite errors.
    pub async fn list_scoped_bundle_state(
        &self,
        bundle: &str,
        scope: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<BundleStateEntry>, StoreError> {
        validate_bundle(bundle)?;
        let bundle = bundle.to_owned();
        let scope = scope.to_owned();
        let prefix = prefix.filter(|p| !p.is_empty()).map(str::to_owned);
        self.run_read_bounded("list_scoped_bundle_state", async |conn| {
            let rows = match prefix {
                Some(prefix) => sqlx::query(
                    "SELECT bundle, scope, key, value, version, updated_at FROM bundle_state \
                         WHERE bundle = ? AND scope = ? AND instr(key, ?) = 1 ORDER BY key",
                )
                .bind(bundle)
                .bind(scope)
                .bind(prefix)
                .fetch_all(conn)
                .await
                .map_err(sqlite)?,
                None => sqlx::query(
                    "SELECT bundle, scope, key, value, version, updated_at FROM bundle_state \
                         WHERE bundle = ? AND scope = ? ORDER BY key",
                )
                .bind(bundle)
                .bind(scope)
                .fetch_all(conn)
                .await
                .map_err(sqlite)?,
            };
            rows.into_iter().map(decode_entry).collect()
        })
        .await
    }
}

fn decode_entry(row: sqlx::sqlite::SqliteRow) -> Result<BundleStateEntry, StoreError> {
    let version_raw: i64 = row.try_get("version").map_err(sqlite)?;
    let version = u64::try_from(version_raw)
        .ok()
        .filter(|v| *v >= 1)
        .ok_or_else(|| StoreError::BundleStateData("invalid bundle_state version".to_string()))?;
    Ok(BundleStateEntry {
        bundle: row.try_get("bundle").map_err(sqlite)?,
        scope: row.try_get("scope").map_err(sqlite)?,
        key: row.try_get("key").map_err(sqlite)?,
        value: row.try_get("value").map_err(sqlite)?,
        version,
        updated_at: row.try_get("updated_at").map_err(sqlite)?,
    })
}
