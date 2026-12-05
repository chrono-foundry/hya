//! Keep a tool's reservation alive across non-abortable filesystem work.

use std::future::Future;
use std::sync::Arc;

use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

tokio::task_local! {
    static MUTATION: (TaskTracker, Arc<dyn Send + Sync>);
}

/// Associate blocking filesystem work with the running tool's reservation.
pub(crate) async fn with_reservation<T>(
    tasks: TaskTracker,
    reservation: Arc<dyn Send + Sync>,
    body: impl Future<Output = T>,
) -> T {
    MUTATION.scope((tasks, reservation), body).await
}

/// Run a blocking filesystem mutation, retaining the scope through worker exit.
pub(crate) fn spawn<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> JoinHandle<T> {
    let guard = MUTATION
        .try_with(|(tasks, reservation)| (tasks.token(), reservation.clone()))
        .ok();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        work()
    })
}
