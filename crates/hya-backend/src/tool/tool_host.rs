//! Host-only tool execution metadata that does not cross the Rust ABI.

use std::path::Path;
use std::sync::{Arc, PoisonError};

use hya_native_v3_wire::domain::{Event, MessageId};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// Run once the staged event's transaction commits.
pub type OnCommit = Option<Box<dyn FnOnce() + Send>>;

/// Offer an event for the current tool-result transaction.
pub type Stage = dyn Fn(Event, OnCommit) -> Result<(), String> + Send + Sync;

/// Borrow the live write reservation if it covers a path.
pub type Reserve = dyn Fn(&Path) -> Option<Arc<dyn Send + Sync>> + Send + Sync;

/// Reserve newly resolved targets before any access.
pub type Extend = dyn Fn(
        Vec<String>,
        bool,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), crate::tool::ToolError>> + Send>,
    > + Send
    + Sync;

/// Captured by a host tool adapter before dispatching outside the turn task.
pub struct Metadata {
    /// Original argument bytes when the provider supplied them and hooks kept them intact.
    pub raw_input: Option<Arc<str>>,
    /// Override the static notices policy for this result.
    pub notices: Arc<std::sync::OnceLock<crate::tool::Notices>>,
    /// Message owning the tool invocation.
    pub message: MessageId,
    /// Agent depth.
    pub depth: u32,
    /// Offer events for the active tool-result transaction.
    pub stager: Option<Arc<Stage>>,
    /// Check and borrow write coverage from the originating tool call.
    pub reserve: Arc<Reserve>,
    /// Acquire secondary effects within the active scheduler reservation.
    pub extend: Arc<Extend>,
    /// Generation capacity acquired by the engine before the workspace reservation.
    pub bundle_slot: std::sync::Mutex<Option<tokio::sync::OwnedSemaphorePermit>>,
    /// Track external work through cancellation and until it acknowledges exit.
    pub tasks: TaskTracker,
}

tokio::task_local! {
    /// Metadata for a tool implementation running through an engine.
    pub static CONTEXT: Metadata;
}

/// Submissions that became eligible during one poll of the step scheduler.
#[derive(Default)]
pub struct Batch(std::sync::Mutex<std::collections::BTreeMap<usize, Box<dyn Pending>>>);

trait Pending: Send {
    fn items(&mut self) -> &mut dyn std::any::Any;
    fn flush(self: Box<Self>);
}

impl<T: Send + 'static> Pending for (Vec<T>, fn(Vec<T>)) {
    fn items(&mut self) -> &mut dyn std::any::Any {
        &mut self.0
    }

    fn flush(self: Box<Self>) {
        self.1(self.0);
    }
}

impl Batch {
    /// Add an authorized call to its adapter's group for this poll.
    pub fn push<T: Send + 'static>(&self, key: usize, item: T, flush: fn(Vec<T>)) {
        let mut queued = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let group = queued
            .entry(key)
            .or_insert_with(|| Box::new((Vec::<T>::new(), flush)));
        let Some(items) = group.items().downcast_mut::<Vec<T>>() else {
            unreachable!("each batch key belongs to one adapter item type");
        };
        items.push(item);
    }

    /// Poll ready tool bodies before sending the collected submissions.
    pub fn poll<T>(self: &Arc<Self>, poll: impl FnOnce() -> T) -> T {
        let result = BATCH.sync_scope(self.clone(), poll);
        let queued = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        for group in queued.into_values() {
            group.flush();
        }
        result
    }
}

tokio::task_local! {
    /// Active only while a host scheduler polls tool bodies.
    pub static BATCH: Arc<Batch>;
}

/// Acquire the generation's execution slot without holding a workspace lock.
pub async fn acquire_bundle_slot(
    slots: Option<&Arc<tokio::sync::Semaphore>>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, crate::tool::ToolError> {
    let Some(slots) = slots else {
        return Ok(None);
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(crate::tool::ToolError::Cancelled),
        // A closed semaphore means the bundle is shutting down.
        permit = slots.clone().acquire_owned() =>
            permit.map(Some).map_err(|_| crate::tool::ToolError::Cancelled),
    }
}

tokio::task_local! {
    static POST_WRITE_CANCEL: CancellationToken;
}

/// Make the current tool cancellation available to host-local normalizers
/// while the file writer retains its reservation.
pub async fn with_post_write_cancel<T>(
    cancel: &CancellationToken,
    normalize: impl std::future::Future<Output = T>,
) -> T {
    POST_WRITE_CANCEL.scope(cancel.clone(), normalize).await
}

/// Cancellation of the tool that holds the current post-write reservation.
pub fn post_write_cancel() -> Option<CancellationToken> {
    POST_WRITE_CANCEL.try_with(Clone::clone).ok()
}
