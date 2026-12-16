//! Track non-abortable filesystem work through tool cancellation.

use std::future::Future;
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

tokio::task_local! { static MUTATION: TaskTracker; }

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
