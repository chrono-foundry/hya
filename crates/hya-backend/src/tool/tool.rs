use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{
    ActorClaim, OperationId, SessionId, ToolCallId, ToolName, ToolSchema,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::tool::handle::{ArtifactPlane, HandleRouter, UriSchemaPlane};
use crate::tool::interaction::InteractionPlane;
use crate::tool::permission::PermissionPlane;
use crate::tool::skill::SkillPlane;

pub use crate::tool::registry::{
    AliasVisibility, DuplicateName, ResolvedTool, ToolPermission, ToolRegistry,
    ToolRegistrySnapshot, ToolViewFlags, ToolViewInject,
};
pub use hya_native_v3_wire::domain::tool_error::ToolError;

/// Canonical tool names permanently reserved for the `hya-core` kernel loop.
///
/// No bundle, plugin, MCP server, or registry caller may register, override,
/// shadow, or alias either name (ADR-0035, ADR-0039).
pub const RESERVED_KERNEL_TOOLS: [&str; 2] =
    ["rewrite", hya_native_v3_wire::domain::context::TODO_TOOL];

/// Whether `name` is permanently reserved for the kernel loop (`rewrite` or `todo`).
#[must_use]
pub fn is_reserved_kernel_tool(name: &str) -> bool {
    RESERVED_KERNEL_TOOLS.contains(&name)
}

/// Per-call runtime context passed to every [`Tool::execute`].
///
/// Tools assert permissions and call planes without holding the session
/// engine itself.
#[derive(Clone)]
pub struct ToolCtx {
    /// Session working directory used for path resolution.
    pub workdir: PathBuf,
    /// Workspace roots of the session (ADR-0024), resolved fresh at each
    /// turn start: a Project session's roots in order (the workdir prepended
    /// when it lies inside none of them), otherwise just `[workdir]`. Ordered
    /// and deduplicated; never empty for an engine-built context. The file
    /// tools' path boundary ([`crate::tool::ProjectScope`], ADR-0026).
    pub roots: Vec<PathBuf>,
    /// Cancellation token for cooperative abort.
    pub cancel: CancellationToken,
    /// Active session id when the tool runs inside a session.
    pub session: Option<SessionId>,
    /// Persisted operation identity for this tool call.
    pub operation: ToolOperation,
    /// Call-scoped permission plane (after invocation authorization).
    pub permission: PermissionPlane,
    /// Channel for human questions (`question` / `ask_user` / `plan_exit`).
    pub interaction: InteractionPlane,
    /// Skill catalog plane for the `skill` tool.
    pub skills: SkillPlane,
    /// Spilled tool-output artifact store (`artifact://`).
    pub artifacts: ArtifactPlane,
    /// Dynamic URI scheme handlers registered on this context's handle router.
    pub schemas: UriSchemaPlane,
    /// The calling agent's other tools, callable as part of this call
    /// (disconnected inside a nested call; see [`crate::tool::nested`]).
    pub nested: crate::tool::NestedToolPlane,
    /// Parent session of a nested or subagent turn.
    pub parent_session: Option<SessionId>,
    /// Agent roster available to tools, when the host supplies one.
    pub agents: Option<Arc<[crate::tool::AgentDef]>>,
    /// Ordered in-lock post-write file normalizers, when any are registered.
    pub post_write: Option<crate::tool::PostWritePlane>,
    /// Guidance layer of the calling turn's system prompt (for example the
    /// project's `AGENTS.md`), for turns the call starts on its behalf.
    pub guidance: Option<Arc<str>>,
}

impl ToolCtx {
    /// Build a minimal single-agent [`ToolCtx`] with disconnected optional
    /// planes.
    #[must_use]
    pub fn new(workdir: PathBuf, permission: PermissionPlane, cancel: CancellationToken) -> Self {
        let roots = vec![workdir.clone()];
        Self {
            workdir,
            roots,
            cancel,
            session: None,
            operation: ToolOperation::from_tool_call(ToolCallId::new()),
            permission,
            interaction: InteractionPlane::new().0,
            skills: SkillPlane::default(),
            artifacts: ArtifactPlane,
            schemas: UriSchemaPlane::default(),
            nested: crate::tool::NestedToolPlane::disconnected(),
            parent_session: None,
            agents: None,
            post_write: None,
            guidance: None,
        }
    }

    /// Internal resource URLs reachable from this call.
    ///
    /// Built from the call's own `workdir` and skill catalog rather than stored
    /// alongside them, so a router can never resolve against a different session
    /// than the context it came from.
    ///
    /// This is the agent's own namespace — spilled output, skill bodies, scratch
    /// payloads. It has no bearing on how `read`, `write`, `grep`, or `bash`
    /// treat an ordinary filesystem path.
    #[must_use]
    pub fn handles(&self) -> HandleRouter {
        HandleRouter::new(&self.workdir)
            .with_skills(self.skills.clone())
            .with_artifacts(self.artifacts.store(&self.workdir))
            .with_actor_claim(self.operation.actor_claim())
            .with_uri_handlers(Arc::clone(self.schemas.uri_handlers()))
    }

    /// Register a dynamic URI scheme handler on this context's handle router.
    ///
    /// # Errors
    /// Returns [`crate::tool::handle::SchemeRegistryError`] if the handler attempts to
    /// claim an internal scheme (`artifact`, `skill`, `local`) or collides with
    /// an already registered dynamic scheme.
    pub fn with_uri_handler(
        mut self,
        handler: Arc<dyn crate::tool::handle::DynamicUriHandler>,
    ) -> Result<Self, crate::tool::handle::SchemeRegistryError> {
        self.schemas = self.schemas.with_uri_handler(handler)?;
        Ok(self)
    }
}

/// Immutable identity of the persisted tool invocation and its admission operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolOperation {
    source_tool_call_id: ToolCallId,
    operation_id: OperationId,
    actor_claim: Option<ActorClaim>,
}

impl ToolOperation {
    /// Derive operation identity from a provider tool-call id (no actor claim yet).
    #[must_use]
    pub fn from_tool_call(source_tool_call_id: ToolCallId) -> Self {
        Self {
            source_tool_call_id,
            operation_id: OperationId::from_tool_call(source_tool_call_id),
            actor_claim: None,
        }
    }

    /// Attach the optional actor claim used by resident/subagent fences.
    #[must_use]
    pub const fn with_actor_claim(mut self, actor_claim: Option<ActorClaim>) -> Self {
        self.actor_claim = actor_claim;
        self
    }

    /// Provider-facing tool-call id that originated this operation.
    #[must_use]
    pub fn source_tool_call_id(self) -> ToolCallId {
        self.source_tool_call_id
    }

    /// Stable operation id used for admission and conflict detection.
    #[must_use]
    pub fn operation_id(self) -> OperationId {
        self.operation_id
    }

    /// Actor claim, when this call runs under a fenced resident or subagent.
    #[must_use]
    pub const fn actor_claim(self) -> Option<ActorClaim> {
        self.actor_claim
    }
}

/// Policy used when bounding a successful tool result before persistence.
///
/// The default keeps the historical 5,000-character tail behavior. Coding
/// tools opt into shape-aware bounds so their presentation envelope remains
/// structured while large fields are capped independently.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolResultPolicy {
    /// Apply the legacy display-text cap to arbitrary JSON values.
    #[default]
    Default,
    /// Preserve a structured result whose tool already bounds its display text.
    SelfBudgeted,
    /// Preserve a bounded coding-tool presentation envelope.
    Coding,
    /// Preserve a coding envelope and an independently bounded edit diff.
    CodingWithDiff,
}

/// Notices `tool.execute.after` hooks may add after a call ([`Tool::notices`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Notices {
    /// Notices may join this result and later ones.
    #[default]
    Allowed,
    /// The result already shows everything pending: no notice joins it.
    NotInResult,
    /// The result shows part of what is pending and leaves the rest to a
    /// later call: no notice joins it or any later result of the round.
    NotInRound,
}

/// Model-callable capability: stable name, advertised schema, and async execution.
///
/// Implementations must not assume a particular UI. They assert permissions on
/// [`ToolCtx::permission`], use planes for side effects, and return JSON values
/// the engine bounds according to [`Tool::result_policy`].
pub trait Tool: Send + Sync {
    /// Canonical tool name as registered and advertised to the model.
    fn name(&self) -> &str;
    /// JSON Schema describing required and optional arguments.
    fn schema(&self) -> ToolSchema;
    /// Result bounding policy used after successful execution.
    ///
    /// The default keeps external tools source-compatible and preserves the
    /// historical arbitrary-value cap. Built-in coding adapters override this
    /// method explicitly rather than relying on their name.
    fn result_policy(&self) -> ToolResultPolicy {
        ToolResultPolicy::Default
    }
    /// Whether a successful invocation ends the turn after all calls in the round.
    ///
    /// When offered to the model, a turn-ending tool can also be named in
    /// deadline notices as the way to deliver the result.
    fn ends_turn(&self) -> bool {
        false
    }
    /// Which notices `tool.execute.after` hooks may add after a successful
    /// call that returned `output`.
    fn notices(&self, _output: &Value) -> Notices {
        Notices::Allowed
    }
    /// Run the tool body with validated (or raw) `input` and the call context.
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>>;
}

/// A tool exposed under a different provider-facing name than its inner
/// implementation. Used for qualified contributed names
/// (`{namespace}__{local}`) and legacy alias spellings; `execute` always
/// delegates to the inner tool.
pub struct NamedTool {
    name: String,
    inner: Arc<dyn Tool>,
}

impl NamedTool {
    /// Wrap `inner` so it is registered and advertised as `name`.
    pub fn new(name: impl Into<String>, inner: Arc<dyn Tool>) -> Self {
        Self {
            name: name.into(),
            inner,
        }
    }
}

impl Tool for NamedTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn schema(&self) -> ToolSchema {
        let mut schema = self.inner.schema();
        schema.name = ToolName::new(self.name.clone());
        schema
    }

    fn result_policy(&self) -> ToolResultPolicy {
        self.inner.result_policy()
    }

    fn ends_turn(&self) -> bool {
        self.inner.ends_turn()
    }

    fn notices(&self, output: &Value) -> Notices {
        self.inner.notices(output)
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move { self.inner.execute(ctx, input).await })
    }
}

/// Construct an object-input tool schema from property and required-key sets.
#[must_use]
pub fn obj_schema(name: &str, description: &str, props: Value, required: &[&str]) -> ToolSchema {
    ToolSchema {
        name: ToolName::new(name),
        description: description.to_string(),
        input_schema: json!({ "type": "object", "properties": props, "required": required }),
        output_schema: None,
    }
}

#[cfg(test)]
mod result_policy_tests {
    use super::*;

    struct ExplicitPolicyTool;

    impl Tool for ExplicitPolicyTool {
        fn name(&self) -> &str {
            "wrapped"
        }

        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: ToolName::new("wrapped"),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: None,
            }
        }

        fn result_policy(&self) -> ToolResultPolicy {
            ToolResultPolicy::CodingWithDiff
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCtx,
            _input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move { Ok(Value::Null) })
        }
    }

    struct DefaultPolicyTool;

    impl Tool for DefaultPolicyTool {
        fn name(&self) -> &str {
            "read"
        }

        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: ToolName::new("read"),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: None,
            }
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCtx,
            _input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move { Ok(Value::Null) })
        }
    }

    #[test]
    fn external_tool_gets_legacy_policy_by_default() {
        assert_eq!(DefaultPolicyTool.result_policy(), ToolResultPolicy::Default);
    }

    #[test]
    fn named_tool_forwards_inner_policy() {
        let named = NamedTool {
            name: "alias".to_string(),
            inner: Arc::new(ExplicitPolicyTool),
        };
        assert_eq!(named.name(), "alias");
        assert_eq!(named.result_policy(), ToolResultPolicy::CodingWithDiff);
    }
}
