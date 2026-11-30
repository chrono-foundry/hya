use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use hya_proto::{ActorClaim, OperationId, SessionId, ToolCallId, ToolName, ToolSchema};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::handle::{ArtifactPlane, HandleRouter, UriSchemaPlane};
use crate::interaction::InteractionPlane;
use crate::permission::PermissionPlane;
use crate::skill::SkillPlane;

pub use crate::registry::{
    AliasVisibility, DuplicateName, ResolvedTool, ToolPermission, ToolRegistry,
    ToolRegistrySnapshot, ToolViewFlags, ToolViewInject,
};
pub use hya_proto::tool_error::ToolError;

/// Canonical tool names permanently reserved for the `hya-core` kernel loop.
///
/// No bundle, plugin, MCP server, or registry caller may register, override,
/// shadow, or alias either name (ADR-0035, ADR-0039).
pub const RESERVED_KERNEL_TOOLS: [&str; 2] = ["rewrite", hya_proto::context::TODO_TOOL];

/// Whether `name` is permanently reserved for the kernel loop (`rewrite` or `todo`).
#[must_use]
pub fn is_reserved_kernel_tool(name: &str) -> bool {
    RESERVED_KERNEL_TOOLS.contains(&name)
}

/// Source files of this crate whose types cross the Native ABI v2 boundary
/// (every file a [`ToolCtx`] field type, or a type such a field holds or
/// returns, lives in); `hya-runtime-abi` normalizes and hashes them into its
/// lockstep digest. Host-only modules (`registry.rs`, `permission/policy.rs`)
/// are intentionally excluded.
#[doc(hidden)]
pub const NATIVE_ABI_SOURCES: &[&[u8]] = &[
    include_bytes!("tool.rs"),
    include_bytes!("rewrite.rs"),
    include_bytes!("agents.rs"),
    include_bytes!("handle/plane.rs"),
    include_bytes!("handle/router.rs"),
    // `HandleError` (`DynamicUriHandler`'s error) and the `HandleScheme` it holds.
    include_bytes!("handle/mod.rs"),
    include_bytes!("handle/reference.rs"),
    include_bytes!("deadline.rs"),
    include_bytes!("skill.rs"),
    include_bytes!("permission.rs"),
    include_bytes!("interaction.rs"),
    include_bytes!("nested.rs"),
];

/// Parent session identity attached to [`ToolCtx::extensions`] for nested or
/// subagent turns.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ParentSession(pub SessionId);

/// Stable capability token identifying a typed extension plane carried in
/// [`ExtensionPlanes`].
///
/// Keying by an explicit capability enum rather than [`std::any::TypeId`] or
/// [`std::any::type_name`] pointer casts keeps extension lookup 100% sound and
/// safe across lockstep Native ABI v2 `cdylib` boundaries.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[non_exhaustive]
pub enum ExtensionPlaneId {
    /// Parent session identity ([`ParentSession`]).
    ParentSession,
    /// Agent roster available to tools (`Arc<[AgentDef]>`).
    AgentRoster,
    /// Ordered in-lock post-write file normalizers ([`crate::PostWritePlane`]).
    PostWrite,
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::ParentSession {}
    impl Sealed for std::sync::Arc<[crate::AgentDef]> {}
    impl Sealed for crate::PostWritePlane {}
}

#[doc(hidden)]
#[derive(Clone)]
pub enum StoredPlane {
    ParentSession(ParentSession),
    AgentRoster(Arc<[crate::AgentDef]>),
    PostWrite(crate::PostWritePlane),
}

/// Typed capability plane that can be soundly stored in [`ExtensionPlanes`]
/// across the lockstep Native ABI v2 boundary without `unsafe` downcasting.
pub trait ExtensionPlane: sealed::Sealed + Send + Sync + 'static {
    /// Stable capability token identifying this plane.
    const ID: ExtensionPlaneId;

    #[doc(hidden)]
    fn into_stored(self) -> StoredPlane;

    #[doc(hidden)]
    fn from_stored(stored: &StoredPlane) -> Option<&Self>;
}

impl ExtensionPlane for ParentSession {
    const ID: ExtensionPlaneId = ExtensionPlaneId::ParentSession;

    fn into_stored(self) -> StoredPlane {
        StoredPlane::ParentSession(self)
    }

    fn from_stored(stored: &StoredPlane) -> Option<&Self> {
        match stored {
            StoredPlane::ParentSession(value) => Some(value),
            StoredPlane::AgentRoster(_) | StoredPlane::PostWrite(_) => None,
        }
    }
}

impl ExtensionPlane for Arc<[crate::AgentDef]> {
    const ID: ExtensionPlaneId = ExtensionPlaneId::AgentRoster;

    fn into_stored(self) -> StoredPlane {
        StoredPlane::AgentRoster(self)
    }

    fn from_stored(stored: &StoredPlane) -> Option<&Self> {
        match stored {
            StoredPlane::AgentRoster(value) => Some(value),
            StoredPlane::ParentSession(_) | StoredPlane::PostWrite(_) => None,
        }
    }
}

impl ExtensionPlane for crate::PostWritePlane {
    const ID: ExtensionPlaneId = ExtensionPlaneId::PostWrite;

    fn into_stored(self) -> StoredPlane {
        StoredPlane::PostWrite(self)
    }

    fn from_stored(stored: &StoredPlane) -> Option<&Self> {
        match stored {
            StoredPlane::PostWrite(value) => Some(value),
            StoredPlane::ParentSession(_) | StoredPlane::AgentRoster(_) => None,
        }
    }
}

/// Capability-indexed container of optional domain planes attached to [`ToolCtx`].
///
/// Core `hya-bare` passes an empty [`ExtensionPlanes`]. Host adapters attach
/// typed planes implementing [`ExtensionPlane`] (such as [`ParentSession`] or
/// `Arc<[AgentDef]>`) keyed by [`ExtensionPlaneId`] so tools can read host
/// state safely across the lockstep Native ABI v2 boundary (ADR-0039).
#[derive(Clone, Default)]
pub struct ExtensionPlanes {
    planes: Option<Arc<BTreeMap<ExtensionPlaneId, StoredPlane>>>,
}

impl std::fmt::Debug for ExtensionPlanes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionPlanes")
            .field("count", &self.len())
            .finish()
    }
}

impl ExtensionPlanes {
    /// Create an empty extension plane set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of registered extension planes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.planes.as_ref().map_or(0, |map| map.len())
    }

    /// Whether no extension planes are attached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Insert or replace an extension plane of type `T`.
    pub fn insert<T: ExtensionPlane>(&mut self, plane: T) {
        let map = Arc::make_mut(self.planes.get_or_insert_with(|| Arc::new(BTreeMap::new())));
        map.insert(T::ID, plane.into_stored());
    }

    /// Builder-style variant of [`Self::insert`].
    #[must_use]
    pub fn with<T: ExtensionPlane>(mut self, plane: T) -> Self {
        self.insert(plane);
        self
    }

    /// Borrow an attached extension plane of type `T`, if present.
    #[must_use]
    pub fn get<T: ExtensionPlane>(&self) -> Option<&T> {
        self.planes.as_ref()?.get(&T::ID).and_then(T::from_stored)
    }

    /// Whether an extension plane of type `T` is attached.
    #[must_use]
    pub fn contains<T: ExtensionPlane>(&self) -> bool {
        self.contains_id(T::ID)
    }

    /// Whether an extension plane matching capability token `id` is attached.
    #[must_use]
    pub fn contains_id(&self, id: ExtensionPlaneId) -> bool {
        self.planes
            .as_ref()
            .is_some_and(|map| map.contains_key(&id))
    }
}

/// Per-call runtime context passed to every [`Tool::execute`].
///
/// Contains only single-agent v2 core planes plus [`ExtensionPlanes`] for
/// optional bundle/domain planes (ADR-0039); tools assert permissions and call
/// planes without holding the session engine itself.
#[derive(Clone)]
pub struct ToolCtx {
    /// Session working directory used for path resolution.
    pub workdir: PathBuf,
    /// Workspace roots of the session (ADR-0024), resolved fresh at each
    /// turn start: a Project session's roots in order (the workdir prepended
    /// when it lies inside none of them), otherwise just `[workdir]`. Ordered
    /// and deduplicated; never empty for an engine-built context. The file
    /// tools' path boundary ([`crate::ProjectScope`], ADR-0026).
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
    /// (disconnected inside a nested call; see [`crate::nested`]).
    pub nested: crate::NestedToolPlane,
    /// Optional domain planes attached by extension bundles and host adapters.
    pub extensions: ExtensionPlanes,
    /// Guidance layer of the calling turn's system prompt (for example the
    /// project's `AGENTS.md`), for turns the call starts on its behalf.
    pub guidance: Option<Arc<str>>,
}

impl ToolCtx {
    /// Build a minimal single-agent [`ToolCtx`] with disconnected optional
    /// planes and empty [`ExtensionPlanes`].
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
            nested: crate::NestedToolPlane::disconnected(),
            extensions: ExtensionPlanes::default(),
            guidance: None,
        }
    }

    /// Attach or replace a typed domain plane in [`Self::extensions`].
    #[must_use]
    pub fn with_extension<T: ExtensionPlane>(mut self, plane: T) -> Self {
        self.extensions.insert(plane);
        self
    }

    /// Borrow a typed domain plane from [`Self::extensions`], if attached.
    #[must_use]
    pub fn extension<T: ExtensionPlane>(&self) -> Option<&T> {
        self.extensions.get::<T>()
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
    /// Returns [`crate::handle::SchemeRegistryError`] if the handler attempts to
    /// claim an internal scheme (`artifact`, `skill`, `local`) or collides with
    /// an already registered dynamic scheme.
    pub fn with_uri_handler(
        mut self,
        handler: Arc<dyn crate::handle::DynamicUriHandler>,
    ) -> Result<Self, crate::handle::SchemeRegistryError> {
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
#[async_trait]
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
    async fn execute(&self, ctx: &ToolCtx, input: Value) -> Result<Value, ToolError>;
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

#[async_trait]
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

    async fn execute(&self, ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
        self.inner.execute(ctx, input).await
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

    #[async_trait]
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

        async fn execute(&self, _ctx: &ToolCtx, _input: Value) -> Result<Value, ToolError> {
            Ok(Value::Null)
        }
    }

    struct DefaultPolicyTool;

    #[async_trait]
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

        async fn execute(&self, _ctx: &ToolCtx, _input: Value) -> Result<Value, ToolError> {
            Ok(Value::Null)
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

    #[test]
    fn extension_planes_insert_get_replace_and_clone() {
        let first = SessionId::new();
        let second = SessionId::new();
        let roster: Arc<[crate::AgentDef]> = Arc::from([crate::AgentDef {
            name: "scout".to_string(),
            description: Some("reads files".to_string()),
            category: None,
            mode: "subagent".to_string(),
            effort: None,
            effort_source: None,
        }]);

        let mut planes = ExtensionPlanes::new();
        assert!(planes.is_empty());
        assert_eq!(planes.len(), 0);
        assert!(!planes.contains::<ParentSession>());
        assert!(!planes.contains_id(ExtensionPlaneId::ParentSession));
        assert_eq!(planes.get::<ParentSession>(), None);

        planes.insert(ParentSession(first));
        assert!(!planes.is_empty());
        assert_eq!(planes.len(), 1);
        assert!(planes.contains::<ParentSession>());
        assert!(planes.contains_id(ExtensionPlaneId::ParentSession));
        assert_eq!(planes.get::<ParentSession>(), Some(&ParentSession(first)));

        let cloned = planes.clone();
        planes.insert(ParentSession(second));
        assert_eq!(planes.get::<ParentSession>(), Some(&ParentSession(second)));
        assert_eq!(cloned.get::<ParentSession>(), Some(&ParentSession(first)));

        let (permission, _rx) = PermissionPlane::new(crate::PermissionRules::default());
        let post_write = crate::PostWritePlane::new(Vec::new());
        let ctx = ToolCtx::new(PathBuf::from("."), permission, CancellationToken::new())
            .with_extension(ParentSession(first))
            .with_extension(Arc::clone(&roster))
            .with_extension(post_write);
        assert_eq!(
            ctx.extension::<ParentSession>(),
            Some(&ParentSession(first))
        );
        let Some(got_roster) = ctx.extension::<Arc<[crate::AgentDef]>>() else {
            panic!("agent roster present");
        };
        assert_eq!(got_roster.len(), 1);
        assert_eq!(got_roster[0].name, "scout");
        assert!(Arc::ptr_eq(got_roster, &roster));
        assert!(ctx.extension::<crate::PostWritePlane>().is_some());
        assert_eq!(ctx.extensions.len(), 3);
        assert!(ctx.extensions.contains_id(ExtensionPlaneId::AgentRoster));
        assert!(ctx.extensions.contains_id(ExtensionPlaneId::PostWrite));
    }
}
