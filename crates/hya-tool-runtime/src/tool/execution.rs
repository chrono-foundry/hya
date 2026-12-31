//! Per-call scopes supplied by the host and consumed by an executing tool.
use tokio_util::task::TaskTracker;

tokio::task_local! {
    static SHELL_JOB_CONTEXT: TaskTracker;
}
pub async fn with_shell_job_context<T>(jobs: TaskTracker, f: impl Future<Output = T>) -> T {
    SHELL_JOB_CONTEXT.scope(jobs, f).await
}

pub fn shell_job_context() -> Option<TaskTracker> {
    SHELL_JOB_CONTEXT.try_with(Clone::clone).ok()
}
