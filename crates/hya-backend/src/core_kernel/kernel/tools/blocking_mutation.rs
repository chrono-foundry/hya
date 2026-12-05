//! Keep a tool's reservation alive across non-abortable filesystem work.

use std::{future::Future, sync::Arc};
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

tokio::task_local! { static MUTATION: (TaskTracker, Arc<dyn Send + Sync>); }

pub async fn with_reservation<T>(
    tasks: TaskTracker,
    res: Arc<dyn Send + Sync>,
    body: impl Future<Output = T>,
) -> T {
    MUTATION.scope((tasks, res), body).await
}
pub fn spawn<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> JoinHandle<T> {
    let g = MUTATION.try_with(|(t, r)| (t.token(), r.clone())).ok();
    tokio::task::spawn_blocking(move || {
        let _g = g;
        work()
    })
}
