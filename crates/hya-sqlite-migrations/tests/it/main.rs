use hya_sqlite_migrations::embedded_migrator;
use sha2::{Digest as _, Sha384};

#[tokio::test]
async fn preserves_version_description_and_checksum_of_exact_sql_bytes()
-> Result<(), sqlx::migrate::MigrateError> {
    const SQL: &str = "-- UTF-8 ·\r\nSELECT 1;\n";
    let migrator =
        embedded_migrator(&[(7, "prior schema", SQL), (12, "next", "SELECT 2;")]).await?;
    let migrations: Vec<_> = migrator.iter().collect();
    assert_eq!(migrations.len(), 2);
    assert_eq!(migrations[0].version, 7);
    assert_eq!(migrations[0].description, "prior schema");
    assert_eq!(
        migrations[0].checksum.as_ref(),
        &Sha384::digest(SQL.as_bytes())[..]
    );
    assert_eq!(migrations[1].version, 12);
    Ok(())
}
