//! Cross-version SQLite schema migration compatibility metadata and checks.
//!
//! Every embedded migration in [`STORE_MIGRATIONS`] is annotated with a
//! [`MigrationCompat`] level so Tier 2 online handoffs can decide whether a
//! pending schema upgrade is safe while a predecessor daemon still holds a
//! WAL read pool, and so older binaries can safely reopen a database after an
//! aborted `OnlineAdditive` migration or rollback without hitting sqlx
//! `VersionMissing`.

use crate::store::error::migration;
use crate::store::error::sqlite;
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::migrate::{MigrateError, Migrator};

use crate::store::StoreError;
use crate::store::connect::STORE_MIGRATIONS;

/// Prefix for per-migration compatibility rows stored in `schema_meta`.
pub(crate) const MIGRATION_COMPAT_META_PREFIX: &str = "migration_compat.";

/// Current domain `Event` JSON codec version understood by [`crate::store::SessionStore`].
pub const EVENT_CODEC_VERSION: u32 = 1;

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

/// Compatibility classification for every entry in [`STORE_MIGRATIONS`], in
/// matching version order.
pub(crate) const STORE_MIGRATION_COMPAT: &[(i64, MigrationCompat)] = &[
    // 0001_init.sql: initial v2 schema baseline.
    (1, MigrationCompat::BreakingRequiresDrain),
    // 0002_session_fence_claims.sql: moves active claim rows to a new bundle namespace.
    (2, MigrationCompat::BreakingRequiresDrain),
    // 0003_session_fence_holder.sql: adds optional `$.holder` metadata field.
    (3, MigrationCompat::OnlineAdditive),
    // 0004_bundle_state_scope_version.sql: drops and rebuilds `bundle_state` with new PK.
    (4, MigrationCompat::BreakingRequiresDrain),
    // 0005_project_changes_indexes.sql: nullable column + new table/indexes/triggers.
    (5, MigrationCompat::OnlineAdditive),
    // 0006_permission_grant_index.sql: additive partial indexes.
    (6, MigrationCompat::OnlineAdditive),
    // 0007_session_archive_lookup.sql: additive partial index.
    (7, MigrationCompat::OnlineAdditive),
    // 0008_perf_event_log_indexes.sql: equivalent index/trigger refinements.
    (8, MigrationCompat::OnlineAdditive),
];

const _: () = assert!(
    STORE_MIGRATIONS.len() == STORE_MIGRATION_COMPAT.len(),
    "STORE_MIGRATION_COMPAT must classify every migration in STORE_MIGRATIONS",
);

/// Compute the strictest [`MigrationCompat`] required to advance from
/// `disk_schema` across `compat`.
#[must_use]
pub(crate) fn pending_migration_compat_for(
    compat: &[(i64, MigrationCompat)],
    disk_schema: i64,
) -> MigrationCompat {
    compat
        .iter()
        .filter(|&&(version, _)| version > disk_schema)
        .fold(MigrationCompat::OnlineAdditive, |acc, &(_, level)| {
            acc.combine(level)
        })
}

/// Lowest `disk_schema` from which all pending migrations in `compat` are
/// [`MigrationCompat::OnlineAdditive`].
#[must_use]
pub(crate) fn min_online_handoff_from_version_for(compat: &[(i64, MigrationCompat)]) -> i64 {
    compat
        .iter()
        .filter_map(|&(version, level)| {
            (level == MigrationCompat::BreakingRequiresDrain).then_some(version)
        })
        .max()
        .unwrap_or(0)
}

/// Persist the compatibility class of each migration in `compat` into
/// `schema_meta` so older binaries can safely verify higher-numbered additive
/// rows if a handoff aborts or rolls back.
pub(crate) async fn record_migration_compat_metadata(
    conn: &mut sqlx::SqliteConnection,
    compat: &[(i64, MigrationCompat)],
) -> Result<(), StoreError> {
    for &(version, level) in compat {
        let key = format!("{MIGRATION_COMPAT_META_PREFIX}{version}");
        sqlx::query("INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?, ?)")
            .bind(&key)
            .bind(level.as_str())
            .execute(&mut *conn)
            .await
            .map_err(sqlite)?;
    }
    Ok(())
}

/// Apply embedded migrations inside an open `BEGIN IMMEDIATE` transaction while
/// tolerating higher-numbered applied rows in `_sqlx_migrations` that were
/// recorded as [`MigrationCompat::OnlineAdditive`] under `format_version = 2`.
///
/// Callers must run baseline schema validation (`check_existing_schema`) before
/// invoking this function so `schema_meta.format_version == "2"` and the v1
/// baseline checksum are already verified for non-empty databases.
pub(crate) async fn run_migrations_with_compat(
    tx: &mut sqlx::SqliteConnection,
    migrator: &mut Migrator,
    compat: &[(i64, MigrationCompat)],
) -> Result<(), StoreError> {
    let compiled_max = migrator
        .migrations
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or(0);

    let has_migrations_table: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = '_sqlx_migrations')",
    )
    .fetch_one(&mut *tx)
    .await.map_err(sqlite)?;

    if has_migrations_table == 0 {
        migrator.run_direct(&mut *tx).await.map_err(migration)?;
        record_migration_compat_metadata(&mut *tx, compat).await?;
        if compiled_max > 0 {
            sqlx::query(&format!("PRAGMA user_version = {compiled_max}"))
                .execute(&mut *tx)
                .await
                .map_err(sqlite)?;
        }
        return Ok(());
    }

    let rows =
        sqlx::query("SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version ASC")
            .fetch_all(&mut *tx)
            .await
            .map_err(sqlite)?;

    let compiled_by_version: HashMap<i64, &[u8]> = migrator
        .migrations
        .iter()
        .map(|m| (m.version, m.checksum.as_ref()))
        .collect();

    let mut applied_versions = HashSet::with_capacity(rows.len());
    let mut has_higher_additive = false;
    let mut highest_applied = compiled_max;

    for row in rows {
        let version: i64 = row.try_get("version").map_err(sqlite)?;
        let checksum: Vec<u8> = row.try_get("checksum").map_err(sqlite)?;
        let success: bool = row.try_get("success").map_err(sqlite)?;
        if !success {
            return Err(migration(MigrateError::Dirty(version)));
        }
        if let Some(expected_checksum) = compiled_by_version.get(&version) {
            if checksum.as_slice() != *expected_checksum {
                return Err(migration(MigrateError::VersionMismatch(version)));
            }
            applied_versions.insert(version);
            highest_applied = highest_applied.max(version);
            continue;
        }
        if version > compiled_max {
            let key = format!("{MIGRATION_COMPAT_META_PREFIX}{version}");
            let recorded: Option<String> =
                sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
                    .bind(&key)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(sqlite)?;
            if recorded.as_deref().and_then(MigrationCompat::parse)
                == Some(MigrationCompat::OnlineAdditive)
            {
                has_higher_additive = true;
                highest_applied = highest_applied.max(version);
                continue;
            }
        }
        return Err(migration(MigrateError::VersionMissing(version)));
    }

    let all_compiled_applied = migrator
        .migrations
        .iter()
        .all(|m| applied_versions.contains(&m.version));

    if has_higher_additive {
        if !all_compiled_applied {
            migrator.set_ignore_missing(true);
            migrator.run_direct(&mut *tx).await.map_err(migration)?;
        }
        record_migration_compat_metadata(&mut *tx, compat).await?;
        if highest_applied > 0 {
            sqlx::query(&format!("PRAGMA user_version = {highest_applied}"))
                .execute(&mut *tx)
                .await
                .map_err(sqlite)?;
        }
        return Ok(());
    }

    migrator.run_direct(&mut *tx).await.map_err(migration)?;
    record_migration_compat_metadata(&mut *tx, compat).await?;
    if compiled_max > 0 {
        sqlx::query(&format!("PRAGMA user_version = {compiled_max}"))
            .execute(&mut *tx)
            .await
            .map_err(sqlite)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use sqlx::migrate::MigrateError;

    use super::*;
    use crate::store::{SessionStore, StoreError, embedded_migrator};

    #[test]
    fn migration_compat_table_matches_store_migrations_one_to_one() {
        assert_eq!(STORE_MIGRATIONS.len(), STORE_MIGRATION_COMPAT.len());
        for (&(m_ver, _, _), &(c_ver, _)) in
            STORE_MIGRATIONS.iter().zip(STORE_MIGRATION_COMPAT.iter())
        {
            assert_eq!(
                m_ver, c_ver,
                "version mismatch between migrations and compat"
            );
        }
    }

    #[test]
    fn pending_migration_compat_classifies_ranges() {
        assert_eq!(
            SessionStore::pending_migration_compat(0),
            MigrationCompat::BreakingRequiresDrain
        );
        assert_eq!(
            SessionStore::pending_migration_compat(3),
            MigrationCompat::BreakingRequiresDrain
        );
        assert_eq!(
            SessionStore::pending_migration_compat(4),
            MigrationCompat::OnlineAdditive
        );
        assert_eq!(
            SessionStore::pending_migration_compat(SessionStore::compiled_schema_version()),
            MigrationCompat::OnlineAdditive
        );
        assert_eq!(SessionStore::min_online_handoff_from_version(), 4);
    }

    #[tokio::test]
    async fn older_binary_tolerates_higher_online_additive_migration() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("additive-rollback.db");
        let db_str = db.to_str().unwrap();

        // Start with the current compiled schema (1..=8).
        let store = SessionStore::connect(db_str).await.unwrap();
        drop(store);

        // Simulate a newer binary applying an OnlineAdditive v99 migration.
        let mut raw = sqlx::SqlitePool::connect(db_str).await.unwrap();
        sqlx::query("CREATE TABLE future_additive_cache (k TEXT PRIMARY KEY, v BLOB NOT NULL)")
            .execute(&raw)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, installed_on, success, checksum, execution_time)
             VALUES (99, 'future additive cache', CURRENT_TIMESTAMP, 1, X'deadbeef', 1)",
        )
        .execute(&raw)
        .await
        .unwrap();
        sqlx::query("INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('migration_compat.99', 'online_additive')")
            .execute(&raw)
            .await
            .unwrap();
        sqlx::query("PRAGMA user_version = 99")
            .execute(&raw)
            .await
            .unwrap();
        raw.close().await;

        // Reopening with this older binary must succeed cleanly without VersionMissing!
        let reopened = SessionStore::connect(db_str).await.unwrap();
        assert_eq!(
            SessionStore::schema_version_read_only(db_str)
                .await
                .unwrap(),
            Some(99)
        );
        drop(reopened);

        // Verify user_version was preserved (not downgraded below 99).
        raw = sqlx::SqlitePool::connect(db_str).await.unwrap();
        let uv: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&raw)
            .await
            .unwrap();
        assert_eq!(uv, 99);
        raw.close().await;
    }

    #[tokio::test]
    async fn older_binary_rejects_higher_breaking_or_unmarked_migration() {
        for (label, meta_val) in [
            ("breaking", Some("breaking_requires_drain")),
            ("unmarked", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join(format!("{label}.db"));
            let db_str = db.to_str().unwrap();

            let store = SessionStore::connect(db_str).await.unwrap();
            drop(store);

            let raw = sqlx::SqlitePool::connect(db_str).await.unwrap();
            sqlx::query(
                "INSERT INTO _sqlx_migrations (version, description, installed_on, success, checksum, execution_time)
                 VALUES (99, 'future breaking', CURRENT_TIMESTAMP, 1, X'deadbeef', 1)",
            )
            .execute(&raw)
            .await
            .unwrap();
            if let Some(v) = meta_val {
                sqlx::query(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('migration_compat.99', ?)",
                )
                .bind(v)
                .execute(&raw)
                .await
                .unwrap();
            }
            sqlx::query("PRAGMA user_version = 99")
                .execute(&raw)
                .await
                .unwrap();
            raw.close().await;

            let err = SessionStore::connect(db_str).await.err().unwrap();
            assert!(
                matches!(
                    err,
                    StoreError::Migrate(ref m) if matches!(m.downcast_ref::<MigrateError>(), Some(MigrateError::VersionMissing(99)))
                ),
                "{label}: expected VersionMissing(99), got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn format_version_mismatch_is_rejected_even_with_online_additive_marker() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("format-v3.db");
        let db_str = db.to_str().unwrap();

        let store = SessionStore::connect(db_str).await.unwrap();
        drop(store);

        let raw = sqlx::SqlitePool::connect(db_str).await.unwrap();
        sqlx::query("UPDATE schema_meta SET value = '3' WHERE key = 'format_version'")
            .execute(&raw)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, installed_on, success, checksum, execution_time)
             VALUES (99, 'future format bump', CURRENT_TIMESTAMP, 1, X'deadbeef', 1)",
        )
        .execute(&raw)
        .await
        .unwrap();
        sqlx::query("INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('migration_compat.99', 'online_additive')")
            .execute(&raw)
            .await
            .unwrap();
        sqlx::query("PRAGMA user_version = 99")
            .execute(&raw)
            .await
            .unwrap();
        raw.close().await;

        let err = SessionStore::connect(db_str).await.err().unwrap();
        assert!(
            matches!(err, StoreError::UnsupportedDatabase { .. }),
            "expected UnsupportedDatabase on format_version=3, got {err:?}"
        );
    }

    #[tokio::test]
    async fn connect_runtime_handoff_defers_migration_until_run_pending_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("deferred-handoff.db");
        let db_str = db.to_str().unwrap();

        // Seed a v5 database (migrations 1..=5 only; 6..=8 are pending OnlineAdditive).
        {
            use sqlx::Connection as _;
            let mut conn = sqlx::SqliteConnection::connect_with(
                &sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&db)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
            embedded_migrator(&STORE_MIGRATIONS[..5])
                .await
                .unwrap()
                .run(&mut conn)
                .await
                .unwrap();
        }
        assert_eq!(
            SessionStore::schema_version_read_only(db_str)
                .await
                .unwrap(),
            Some(5)
        );

        // Opening via connect_runtime_handoff must NOT apply migrations 6..=8 yet!
        let handoff_store = SessionStore::connect_runtime_handoff(db_str).await.unwrap();
        assert_eq!(
            SessionStore::schema_version_read_only(db_str)
                .await
                .unwrap(),
            Some(5),
            "connect_runtime_handoff must defer migrations until run_pending_migrations()"
        );

        // Explicit run_pending_migrations() advances schema to compiled_schema_version().
        handoff_store.run_pending_migrations().await.unwrap();
        assert_eq!(
            SessionStore::schema_version_read_only(db_str)
                .await
                .unwrap(),
            Some(SessionStore::compiled_schema_version())
        );
        drop(handoff_store);
    }
}
