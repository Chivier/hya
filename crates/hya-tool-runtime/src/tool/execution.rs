//! Per-call scopes supplied by the host and consumed by an executing tool.
use crate::tool::permission_batch::BatchSnapshot;
use std::sync::Arc;
use tokio_util::task::TaskTracker;

pub type PolicySource = Arc<dyn Fn() -> Arc<dyn BatchSnapshot> + Send + Sync>;
tokio::task_local! { static GREP_POLICY: PolicySource; }

pub async fn with_grep_policy<T>(
    source: impl Fn() -> Arc<dyn BatchSnapshot> + Send + Sync + 'static,
    execute: impl Future<Output = T>,
) -> T {
    GREP_POLICY.scope(Arc::new(source), execute).await
}

pub fn grep_policy() -> Option<PolicySource> {
    GREP_POLICY.try_with(Arc::clone).ok()
}

tokio::task_local! {
    static SHELL_JOB_CONTEXT: TaskTracker;
}
pub async fn with_shell_job_context<T>(jobs: TaskTracker, f: impl Future<Output = T>) -> T {
    SHELL_JOB_CONTEXT.scope(jobs, f).await
}

pub fn shell_job_context() -> Option<TaskTracker> {
    SHELL_JOB_CONTEXT.try_with(Clone::clone).ok()
}
