//! Host-only tool execution metadata that does not cross the Rust ABI.

use std::path::Path;
use std::sync::{Arc, PoisonError};

use hya_proto::{Event, MessageId};
use tokio_util::task::TaskTracker;

/// Run once the staged event's transaction commits.
pub type OnCommit = Option<Box<dyn FnOnce() + Send>>;

/// Offer an event for the current tool-result transaction.
pub type Stage = dyn Fn(Event, OnCommit) -> Result<(), String> + Send + Sync;

/// Borrow the live write reservation if it covers a path.
pub type Reserve = dyn Fn(&Path) -> Option<Arc<dyn Send + Sync>> + Send + Sync;

/// Captured by a host tool adapter before dispatching outside the turn task.
pub struct Metadata {
    /// Message owning the tool invocation.
    pub message: MessageId,
    /// Agent depth.
    pub depth: u32,
    /// Offer events for the active tool-result transaction.
    pub stager: Option<Arc<Stage>>,
    /// Check and borrow write coverage from the originating tool call.
    pub reserve: Arc<Reserve>,
    /// Track external work through cancellation and until it acknowledges exit.
    pub tasks: TaskTracker,
}

tokio::task_local! {
    /// Metadata for a tool implementation running through an engine.
    pub static CONTEXT: Metadata;
}
