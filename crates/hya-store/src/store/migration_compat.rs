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

use sqlx::Row as _;
use sqlx::migrate::{MigrateError, Migrator};

use crate::store::StoreError;
use hya_sqlite_migrations::EmbeddedMigrations;

/// Prefix for per-migration compatibility rows stored in `schema_meta`.
pub(crate) const MIGRATION_COMPAT_META_PREFIX: &str = "migration_compat.";

pub use hya_version::handoff::EVENT_CODEC_VERSION;

pub use hya_session::store::MigrationCompat;

pub(crate) const STORE_MIGRATIONS: EmbeddedMigrations = &[
    (1, "init", include_str!("../../migrations/0001_init.sql")),
    (
        2,
        "session fence claims",
        include_str!("../../migrations/0002_session_fence_claims.sql"),
    ),
    (
        3,
        "session fence holder",
        include_str!("../../migrations/0003_session_fence_holder.sql"),
    ),
    (
        4,
        "bundle state scope version",
        include_str!("../../migrations/0004_bundle_state_scope_version.sql"),
    ),
    (
        5,
        "project changes indexes",
        include_str!("../../migrations/0005_project_changes_indexes.sql"),
    ),
    (
        6,
        "permission grant index",
        include_str!("../../migrations/0006_permission_grant_index.sql"),
    ),
    (
        7,
        "session archive lookup",
        include_str!("../../migrations/0007_session_archive_lookup.sql"),
    ),
    (
        8,
        "perf event log indexes",
        include_str!("../../migrations/0008_perf_event_log_indexes.sql"),
    ),
];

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

// Release staging can compile with the version contract alone. Check the
// published limits here, where both the SQL and the classifications exist.
const _: () = {
    use hya_version::handoff::{MIN_ONLINE_HANDOFF_FROM_VERSION, STORE_SCHEMA_VERSION};
    assert!(
        STORE_MIGRATIONS.len() == STORE_MIGRATION_COMPAT.len(),
        "STORE_MIGRATION_COMPAT must classify every migration in STORE_MIGRATIONS",
    );
    let mut i = 0;
    while i < STORE_MIGRATIONS.len() {
        assert!(STORE_MIGRATIONS[i].0 == STORE_MIGRATION_COMPAT[i].0);
        assert!(i == 0 || STORE_MIGRATIONS[i - 1].0 < STORE_MIGRATIONS[i].0);
        i += 1;
    }
    assert!(
        STORE_MIGRATIONS[STORE_MIGRATIONS.len() - 1].0 == STORE_SCHEMA_VERSION,
        "published schema version must match the embedded migrations",
    );
    assert!(
        min_online_handoff_from_version_for(STORE_MIGRATION_COMPAT)
            == MIN_ONLINE_HANDOFF_FROM_VERSION,
        "published handoff floor must match the last migration requiring a drain",
    );
};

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
pub(crate) const fn min_online_handoff_from_version_for(compat: &[(i64, MigrationCompat)]) -> i64 {
    let mut latest = 0;
    let mut i = 0;
    while i < compat.len() {
        let (version, level) = compat[i];
        if matches!(level, MigrationCompat::BreakingRequiresDrain) && version > latest {
            latest = version;
        }
        i += 1;
    }
    latest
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
