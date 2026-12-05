//! Nested tool calls: a tool invoking the other tools of its caller's view.
//!
//! The engine connects a [`NestedToolPlane`] for every model tool call. A
//! nested call is authorized like a model call of that tool and its file
//! changes are recorded against the calling tool call; it emits no tool events
//! of its own and runs with a disconnected plane, so nesting is one level deep.
//! The plane also carries the calling turn's workspace revision
//! (`workspace.state`).

use std::sync::Arc;

use futures::future::BoxFuture;
use hya_native_v3_wire::domain::ToolSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tool::tool::ToolError;

/// Generic request to execute one child agent turn via the host's
/// child-execution capability (`agent.run`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NestedAgentRunRequest {
    /// Target agent identifier.
    pub agent: String,
    /// Prompt delivered to the child session.
    pub prompt: String,
    /// Optional short task description.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional model override.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional reasoning effort override.
    #[serde(default)]
    pub effort: Option<String>,
    /// Optional execution timeout in seconds.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Terminal outcome of one [`NestedAgentRunRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedAgentRunOutcome {
    /// Handle identifying the child run.
    pub handle: String,
    /// Child session identifier.
    pub session: String,
    /// Terminal status: `"done"`, `"failed"`, `"cancelled"`, or `"timeout"`.
    pub status: String,
    /// Final assistant report text (or error summary on failure).
    pub report: String,
}

/// Host side of [`NestedToolPlane`], implemented by the engine.
pub trait NestedTools: Send + Sync {
    /// Schemas of the tools the calling tool may invoke.
    fn list(&self) -> Vec<ToolSchema>;
    /// What the sources of the listed tools say about their namespaces.
    fn namespaces(&self) -> Vec<crate::tool::ToolNamespace> {
        Vec::new()
    }
    /// Run one tool as part of the calling tool call.
    fn call<'a>(&'a self, name: &'a str, input: Value) -> BoxFuture<'a, Result<Value, ToolError>>;
    /// Reconcile the calling session's workspace record and return its
    /// session-scoped revision; `None` when the record cannot see new files.
    fn workspace_state<'a>(&'a self) -> BoxFuture<'a, Result<Option<String>, ToolError>>;
    /// Run one child agent turn through the host's generic child-execution
    /// contract.
    fn run_agent<'a>(
        &'a self,
        _request: NestedAgentRunRequest,
    ) -> BoxFuture<'a, Result<NestedAgentRunOutcome, ToolError>> {
        Box::pin(async move {
            Err(ToolError::Other(
                "child agent execution is unavailable".to_string(),
            ))
        })
    }
}

/// Call-scoped access to the calling agent's other tools.
#[derive(Clone)]
pub struct NestedToolPlane {
    tools: Option<Arc<dyn NestedTools>>,
}

impl NestedToolPlane {
    /// A plane that lists nothing and refuses every call.
    #[must_use]
    pub fn disconnected() -> Self {
        Self { tools: None }
    }

    /// A plane backed by `tools`.
    #[must_use]
    pub fn new(tools: Arc<dyn NestedTools>) -> Self {
        Self { tools: Some(tools) }
    }

    /// Whether nested calls are available.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.tools.is_some()
    }

    /// Schemas of the callable tools; empty when disconnected.
    #[must_use]
    pub fn list(&self) -> Vec<ToolSchema> {
        self.tools
            .as_ref()
            .map(|tools| tools.list())
            .unwrap_or_default()
    }

    /// What the sources of the callable tools say about their namespaces.
    #[must_use]
    pub fn namespaces(&self) -> Vec<crate::tool::ToolNamespace> {
        self.tools
            .as_ref()
            .map(|tools| tools.namespaces())
            .unwrap_or_default()
    }

    /// Run `name` with `input` as part of the calling tool call.
    ///
    /// # Errors
    ///
    /// [`ToolError::Other`] when disconnected; otherwise the nested tool's error.
    pub async fn call(&self, name: &str, input: Value) -> Result<Value, ToolError> {
        let tools = self
            .tools
            .as_ref()
            .ok_or_else(|| ToolError::Other("nested tool calls are unavailable".to_string()))?;
        tools.call(name, input).await
    }

    /// The calling session's workspace revision; `None` when disconnected.
    ///
    /// # Errors
    ///
    /// The engine's reconcile error.
    pub async fn workspace_state(&self) -> Result<Option<String>, ToolError> {
        match &self.tools {
            Some(tools) => tools.workspace_state().await,
            None => Ok(None),
        }
    }

    /// Run one child agent turn through the host's generic child-execution
    /// contract.
    ///
    /// # Errors
    ///
    /// [`ToolError::Other`] when disconnected or disabled; otherwise the child
    /// execution error.
    pub async fn run_agent(
        &self,
        request: NestedAgentRunRequest,
    ) -> Result<NestedAgentRunOutcome, ToolError> {
        let tools = self
            .tools
            .as_ref()
            .ok_or_else(|| ToolError::Other("nested tool calls are unavailable".to_string()))?;
        tools.run_agent(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn disconnected_plane_lists_nothing_and_refuses_calls() {
        let plane = NestedToolPlane::disconnected();
        assert!(!plane.is_connected());
        assert!(plane.list().is_empty());
        let error = plane.call("read", json!({})).await.err();
        assert!(matches!(error, Some(ToolError::Other(_))), "{error:?}");
    }
}
