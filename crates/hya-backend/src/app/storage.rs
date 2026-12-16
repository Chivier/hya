//! Select the CLI database and its open mode before constructing the application.
use crate::store::SessionStore;
use anyhow::Context as _;

#[derive(Debug, thiserror::Error)]
#[error("{context}")]
pub struct RuntimeStoreOpenError {
    context: String,
    #[source]
    source: crate::store::StoreError,
}

impl RuntimeStoreOpenError {
    pub fn is_owner_busy(&self) -> bool {
        matches!(self.source, crate::store::StoreError::RuntimeOwnerBusy)
    }

    fn into_anyhow(self) -> anyhow::Error {
        anyhow::Error::new(self.source).context(self.context)
    }
}

pub async fn open_runtime_store(db: &str) -> Result<SessionStore, RuntimeStoreOpenError> {
    open_store_inner(db, false, false).await
}

pub async fn open_runtime_store_handoff(db: &str) -> Result<SessionStore, RuntimeStoreOpenError> {
    open_store_inner(db, false, true).await
}

pub async fn open_runtime_store_or_memory(db: &str) -> Result<SessionStore, RuntimeStoreOpenError> {
    let store = open_store_inner(db, true, false).await?;
    if let Some((path, reason)) = store.memory_fallback() {
        eprintln!(
            "warning: could not open store at {} ({reason}); running in memory — nothing will be persisted",
            path.display()
        );
    }
    Ok(store)
}

async fn open_store_inner(
    db: &str,
    fallback: bool,
    handoff: bool,
) -> Result<SessionStore, RuntimeStoreOpenError> {
    // This process can run tools: stop those that hya processes which died
    // without cleaning up left behind.
    hya_builtins::tools::tool_owner::sweep_orphans_in_background();
    let res = match (db, fallback, handoff) {
        ("", _, _) => SessionStore::connect_memory().await,
        (_, _, true) => SessionStore::connect_runtime_handoff(db).await,
        (_, true, false) => SessionStore::connect_runtime_or_memory(db).await,
        (_, false, false) => SessionStore::connect_runtime(db).await,
    };
    res.map_err(|source| RuntimeStoreOpenError {
        context: if db.is_empty() {
            "open in-memory store".into()
        } else {
            format!("open store at {db}")
        },
        source,
    })
}

pub async fn open_ro_store(db: &str) -> anyhow::Result<SessionStore> {
    SessionStore::connect_read_only(db)
        .await
        .with_context(|| format!("open existing database read-only at {db}"))
}

pub async fn open_store(db: &str) -> anyhow::Result<SessionStore> {
    open_runtime_store(db)
        .await
        .map_err(RuntimeStoreOpenError::into_anyhow)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn open_store_strict_vs_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let (strict, fb) = (dir.path().join("strict"), dir.path().join("fallback"));
        std::fs::create_dir_all(&strict).unwrap();
        std::fs::create_dir_all(&fb).unwrap();
        assert!(
            open_store(&strict.to_string_lossy())
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("open store")
        );
        assert!(
            open_runtime_store_or_memory(&fb.to_string_lossy())
                .await
                .unwrap()
                .memory_fallback()
                .is_some()
        );
    }
}
