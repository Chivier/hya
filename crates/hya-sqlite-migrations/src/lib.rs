//! SQLx migration construction shared by independent SQLite databases.

use sqlx::error::BoxDynError;
use sqlx::migrate::{MigrateError, Migration, MigrationSource, MigrationType, Migrator};

/// SQL migrations embedded as `(version, description, sql)` in version order.
pub type EmbeddedMigrations = &'static [(i64, &'static str, &'static str)];

/// Build a migrator from embedded migrations. Each version, description and
/// SHA-384 checksum equals what `sqlx::migrate!` recorded in `_sqlx_migrations`
/// for the same `<version>_<description>.sql` file, so existing databases
/// still validate.
pub async fn embedded_migrator(migrations: EmbeddedMigrations) -> Result<Migrator, MigrateError> {
    #[derive(Debug)]
    struct Embedded(EmbeddedMigrations);
    impl MigrationSource<'static> for Embedded {
        fn resolve(
            self,
        ) -> std::pin::Pin<
            Box<dyn Future<Output = Result<Vec<Migration>, BoxDynError>> + Send + 'static>,
        > {
            let migrations = self
                .0
                .iter()
                .map(|&(version, description, sql)| {
                    Migration::new(
                        version,
                        description.into(),
                        MigrationType::Simple,
                        sql.into(),
                        false,
                    )
                })
                .collect();
            Box::pin(std::future::ready(Ok(migrations)))
        }
    }
    Migrator::new(Embedded(migrations)).await
}

#[cfg(test)]
mod tests {
    use super::embedded_migrator;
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
}
