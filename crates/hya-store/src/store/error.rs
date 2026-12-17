//! Convert driver failures once at the SQL boundary, retaining their source and retry semantics.
pub use hya_session::store::error::*;
use std::sync::Arc;

fn classify(error: &sqlx::Error) -> FailureClass {
    match error {
        sqlx::Error::PoolTimedOut | sqlx::Error::Io(_) | sqlx::Error::WorkerCrashed => {
            FailureClass::Storage
        }
        sqlx::Error::Database(db) => match db
            .code()
            .and_then(|c| c.parse::<u32>().ok())
            .map(|code| code & 0xff)
        {
            Some(5 | 6) => FailureClass::Contention,
            Some(3 | 8 | 10 | 11 | 13 | 14 | 15 | 26) => FailureClass::Storage,
            _ => FailureClass::Permanent,
        },
        _ => FailureClass::Permanent,
    }
}

pub(crate) fn is_sqlite_storage_fault(error: &sqlx::Error) -> bool {
    classify(error) != FailureClass::Permanent
}

pub fn sqlite(error: sqlx::Error) -> StoreError {
    StoreError::Sqlite(Arc::new(DatabaseFailure {
        class: classify(&error),
        source: Box::new(error),
    }))
}

pub(crate) fn migration(error: sqlx::migrate::MigrateError) -> StoreError {
    StoreError::Migrate(Arc::new(error))
}
