//! Cancellable tasks owned by a runtime or a group of request handlers.

use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub(crate) fn spawn_service<F: std::future::Future<Output = ()> + Send + 'static>(
    name: &'static str,
    task: F,
) -> tokio::task::JoinHandle<()> {
    super::startup_trace::mark("service", Some(name));
    tokio::spawn(crate::tool::deadline::inherit(task))
}

/// Dropping the owner shuts down its workers. Handles may still track work
/// while an explicit shutdown waits for in-flight tasks to finish.
#[derive(Default)]
pub struct TaskGroup {
    pub(crate) stop: CancellationToken,
    pub(crate) tasks: TaskTracker,
}
impl TaskGroup {
    pub fn tracker(&self) -> TaskTracker {
        self.tasks.clone()
    }
    pub fn stop_token(&self) -> CancellationToken {
        self.stop.clone()
    }
    pub fn shutdown(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        let (s, t) = (self.stop.clone(), self.tasks.clone());
        async move { cancel_and_join(&s, &t).await }
    }
    pub(crate) fn spawn(&self, fut: impl Future<Output = ()> + Send + 'static) {
        spawn_cancellable(&self.tasks, &self.stop, fut);
    }
}
impl Drop for TaskGroup {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub async fn cancel_and_join(stop: &CancellationToken, tasks: &TaskTracker) {
    stop.cancel();
    tasks.close();
    tasks.wait().await;
}

pub fn spawn_cancellable(
    tasks: &TaskTracker,
    stop: &CancellationToken,
    future: impl Future<Output = ()> + Send + 'static,
) {
    let tracked = tasks.token();
    if stop.is_cancelled() {
        return;
    }
    let stop = stop.clone();
    tokio::spawn(crate::tool::deadline::inherit(async move {
        let _t = tracked;
        tokio::select! { biased; _ = stop.cancelled() => {}, () = future => {} }
    }));
}
