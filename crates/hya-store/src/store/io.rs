//! Deadlines and blocking I/O shared by readers, the writer and startup.
use super::StoreError;
use std::{future::Future, time::Duration};

pub(crate) async fn run_with_timeout<F, T>(
    operation: &'static str,
    timeout: Duration,
    fut: F,
) -> Result<T, StoreError>
where
    F: Future<Output = Result<T, StoreError>>,
{
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| StoreError::StorageTimeout { operation, timeout })?
}

pub(crate) async fn run_on_detached_thread<F, T>(f: F) -> Result<T, StoreError>
where
    F: FnOnce() -> Result<T, StoreError> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("hya-store-io".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(|err| crate::store::error::sqlite(sqlx::Error::Io(err)))?;
    rx.await
        .unwrap_or_else(|_| Err(crate::store::error::sqlite(sqlx::Error::WorkerCrashed)))
}
