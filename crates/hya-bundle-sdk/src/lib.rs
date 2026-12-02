//! Rust authoring SDK for the native ABI v3 C boundary.

/// Reasoning replay and compacted-context markers shared by token accounting
/// and the request encoders.
pub mod context;

/// Canonical streaming `Event` enum and ordered `Envelope` unit for the log and bus.
pub mod event;
/// Strong id newtypes (`SessionId`, message/part/tool ids, claim epochs, etc.).
pub mod ids;
/// Model-facing `Message` / `Part` / finish and usage value types.
pub mod message;
/// Agent, model, and tool name newtypes plus the model-facing tool schema.
pub mod model;
/// Durable permission audit payloads.
pub mod permission;
/// Recent activity of a Project's sessions (`ProjectChanges`).
pub mod project;
/// Idempotent event-log reducer: `Projection` and session/team view structs.
pub mod projection;
/// File snapshot and revert value types (`FilesChanged`, `SessionReverted`).
pub mod revert;
/// Default session titles shared by title generation and forks.
pub mod title;
/// Session todo rows (`TodosUpdated` event and projection).
pub mod todo;
/// Wire types for token accounting (mode and count provenance).
pub mod tokens;
/// Session-level billed-usage fold keyed by serving model and purpose.
pub mod usage;
/// Compat workspace-adapter list entry.
pub mod workspace;

pub use event::{CompactionStrategy, Envelope, Event, SessionKind, StepCut};
pub use ids::{
    ActorClaim, ActorEpoch, ConfigGeneration, EventSeq, MemberId, MessageId, OperationId,
    OwnerRunId, PartId, PermissionRequestId, ProjectId, QuestionRequestId, SESSION_FENCE_CLAIMS,
    SessionId, ToolCallId,
};
pub use message::{
    FinishCause, FinishReason, Message, Part, Role, TokenUsage, ToolPartState, UsagePurpose,
};
pub use model::{AgentName, ModelRef, ToolName, ToolSchema};
pub use project::{ProjectChanges, ProjectFileChange, ProjectSessionChange};
pub use projection::{
    MessageError, MessageProjection, PROJECTION_REDUCER_VERSION, PartProjection, Projection,
    ProjectionReducer, ProjectionReducerRegistry, SessionArchiveError, SessionProjection,
    session_archive_event,
};
pub use revert::{FileChange, FileChangeRecord, FileRestore, FileState, RevertProjection};
pub use todo::{TodoItem, TodoStatus};
pub use usage::{MessageUsage, OutputSplit, SessionUsage, UNATTRIBUTED_MODEL, UsageTotals};
#[allow(deprecated, reason = "retain the public compatibility path")]
pub use workspace::WorkspaceAdapterInfo;

/// Targeted state access for host projection reducers that only update bundle
/// state and tool eviction notices.
pub trait ProjectionExtensionState {
    /// Update one bundle's state.
    fn update_bundle(
        &mut self,
        bundle: &str,
        update: &mut dyn FnMut(std::collections::btree_map::Entry<'_, String, serde_json::Value>),
    );

    /// Replace tool eviction notices in newest-message order.
    fn replace_tool_outputs(&mut self, outputs: Vec<(PartId, String)>);
}

/// Unix-epoch milliseconds. Used for `Envelope.ts_millis` and DB timestamps.
#[must_use]
pub fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

pub mod bundle;
pub mod context_tokens;
pub mod tool_error;
pub use tool_error::{Action, PermissionError, Resource, ToolError};

pub mod conduit;
pub mod conversion;
mod entry;
pub mod reducer;
pub mod test_host;
pub mod tools;

pub use entry::{BundleAuthor, CallContext, HostRuntime, NegotiateContext, Router, ServiceTask};
pub use hya_native_v3_wire::bundle_runtime::AttachmentData;
pub use hya_native_v3_wire::rpc::{CallError, FrameBatch, Method, Packet, WireMessage};
pub use hya_native_v3_wire::{dispatch, wire};

/// JSON values for tool arguments, API bodies, and bundle state.
pub use serde_json;

/// Native terminal status codes.
pub mod status {
    pub use hya_native_v3_wire::ffi::{
        STATUS_ABORTED, STATUS_ALREADY_EXISTS, STATUS_CANCELLED, STATUS_CLOSED, STATUS_DATA_LOSS,
        STATUS_DEADLINE_EXCEEDED, STATUS_FAILED_PRECONDITION, STATUS_INTERNAL,
        STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND, STATUS_OK, STATUS_OUT_OF_RANGE,
        STATUS_PERMISSION_DENIED, STATUS_RESOURCE_EXHAUSTED, STATUS_TRY_AGAIN, STATUS_UNAVAILABLE,
        STATUS_UNIMPLEMENTED,
    };
}

/// This crate's independent SDK version.
pub const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");

#[doc(hidden)]
pub mod __private {
    pub use crate::entry::enter;
    pub use hya_native_v3_wire::ffi::{BundleTable, HostTable, StatusCode};
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
