//! The permission vocabulary, and the interfaces between tools, the engine's
//! rules and whoever answers for them.
use std::sync::Arc;

use futures::future::BoxFuture;
pub use hya_domain::domain::hook_matcher::glob_match;
pub use hya_domain::domain::tool_error::{Action, PermissionError, Resource};
use hya_domain::domain::{SessionId, ToolCallId};

mod gate;
mod types;
pub use gate::{ApprovedOutside, PermissionGate, ScanFilter};
pub use types::*;

/// The tool call a permission check belongs to, with its effective input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionToolCall {
    pub call_id: ToolCallId,
    pub tool: String,
    /// Whether the tool runs its `command` argument in a shell.
    pub runs_command: bool,
    pub input: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    AllowOnce,
    AllowAlways,
    Reject { feedback: Option<String> },
}

/// An intercept decision, or a deferral with an optional expiry.
pub type AskOutcome = (Option<Decision>, Option<std::time::Duration>);

pub trait PermissionInterceptor: Send + Sync {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        None
    }
    fn intercept<'a>(
        &'a self,
        session: Option<SessionId>,
        call: Option<&'a Arc<PermissionToolCall>>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>>;
    /// Intercept or defer, optionally setting an expiry on a deferred request.
    fn intercept_with_expiry<'a>(
        &'a self,
        session: Option<SessionId>,
        call: Option<&'a Arc<PermissionToolCall>>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, AskOutcome> {
        Box::pin(async move { (self.intercept(session, call, action, resource).await, None) })
    }
}
