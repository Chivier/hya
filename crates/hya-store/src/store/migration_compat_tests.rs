#![allow(clippy::unwrap_used)]
use sqlx::migrate::MigrateError;

use super::migration_compat::*;
use crate::store::{SessionStore, StoreError, embedded_migrator};

#[test]
fn migration_compat_table_matches_store_migrations_one_to_one() {
    assert_eq!(STORE_MIGRATIONS.len(), STORE_MIGRATION_COMPAT.len());
    for (&(m_ver, _, _), &(c_ver, _)) in STORE_MIGRATIONS.iter().zip(STORE_MIGRATION_COMPAT.iter())
    {
        assert_eq!(
            m_ver, c_ver,
            "version mismatch between migrations and compat"
        );
    }
}

#[test]
fn published_handoff_limits_match_the_open_store_api() {
    use hya_version::handoff;
    assert_eq!(
        SessionStore::EVENT_CODEC_VERSION,
        handoff::EVENT_CODEC_VERSION
    );
    assert_eq!(
        SessionStore::compiled_schema_version(),
        handoff::STORE_SCHEMA_VERSION
    );
    assert_eq!(
        SessionStore::pending_migration_compat(handoff::STORE_SCHEMA_VERSION - 1).as_str(),
        handoff::STORE_MIGRATION_CLASS
    );
    assert_eq!(
        SessionStore::min_online_handoff_from_version(),
        handoff::MIN_ONLINE_HANDOFF_FROM_VERSION
    );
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
