//! Track non-abortable filesystem work through tool cancellation.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

tokio::task_local! {
    static MUTATION: TaskTracker;
    pub(crate) static WRITE_PREFLIGHT: Arc<AtomicBool>;
}

// A rejected built-in edit must not claim an unrelated shell write. Once a file
// is opened for truncation, even a failed or cancelled write can change it.
pub(super) fn prepare_write() -> impl FnOnce() {
    let flag = WRITE_PREFLIGHT.try_with(Arc::clone).ok();
    if let Some(f) = &flag {
        f.store(true, Ordering::Relaxed);
    }
    move || {
        if let Some(f) = flag {
            f.store(false, Ordering::Relaxed);
        }
    }
}

pub async fn track<T>(tasks: TaskTracker, body: impl Future<Output = T>) -> T {
    MUTATION.scope(tasks, body).await
}

pub fn spawn<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> JoinHandle<T> {
    let g = MUTATION.try_with(TaskTracker::token).ok();
    tokio::task::spawn_blocking(move || {
        let _g = g;
        work()
    })
}
