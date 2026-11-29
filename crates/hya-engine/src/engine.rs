use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use hya_proto::{MessageId, ModelRef, SessionId, ToolCallId};
use hya_provider::{ProviderRouter, ReasoningEffort};
use hya_store::SessionStore;
use hya_tool::handle::{ArtifactPlane, UriSchemaPlane};
use hya_tool::{InteractionPlane, PermissionPlane, ResolvedTool, ToolError};
use serde_json::Value;

use crate::agent_catalog::AgentDefinition;
use crate::bus::EventBus;
use crate::error::CoreError;
use crate::sidecar::SidecarEnvironment;
use crate::tokens::TokenAccounting;
use crate::{CategoryRegistry, RuntimeRegistry, TurnBinding};

/// Closed set of fixed Harness system-operation agents.
///
/// Exact catalog lookup only — not spawn, not roster, and not an arbitrary-ID
/// bypass. Callers cannot pass an open string.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FixedSystemAgent {
    Title,
}

impl FixedSystemAgent {
    /// Stable catalog id for this fixed system operation.
    const fn stable_id(self) -> &'static str {
        match self {
            Self::Title => "hya-title",
        }
    }
}

mod admission;
mod agent_binding;
mod events;
mod file_snapshot;
mod fork;
mod host_runtime;
mod model_probe;
mod models;
mod nested_tools;
mod permissions;
mod restart;
mod revert;
mod roots;
mod scope_binding;
mod session_hooks;
mod session_state;
mod session_title;
mod shell;
mod side_call;
mod stream_round;
mod summary;
mod text_complete;
mod tool_error;
mod turn;
mod turn_end;
mod turn_gate;

pub use agent_binding::AgentSpec;
use agent_binding::{agent_roster, agent_with_bound_skills};
pub(crate) use agent_binding::{
    agent_with_guidance_layer, effective_agent_for_binding,
    effective_agent_for_binding_with_sidecar_tools,
};
pub use model_probe::{MODEL_PROBE_PROMPT, ModelProbeReply};
pub use models::ProviderSnapshot;
use models::{ProviderSnapshots, TurnEffortFallback};
pub use scope_binding::RuntimeCatalogRefresh;
pub use session_state::CreateSession;
pub(crate) use session_state::projection_workdir;
use session_state::session_workdir;
use side_call::SideCallOptions;
pub use side_call::UsageCollector;
pub use turn::{
    DrivenTurn, DrivenTurnEnd, ExplicitModelRoute, ExplicitModelRouteCandidate, ExplicitTurnRoute,
    FencedSidecars,
};

async fn authorize_tool_call(
    resolved: &ResolvedTool,
    input: &Value,
    permission: PermissionPlane,
    message: MessageId,
    call: ToolCallId,
) -> Result<PermissionPlane, ToolError> {
    let invocation = resolved.invocation(input)?;
    permission
        .for_tool_call(message, call)
        .authorize(&invocation)
        .await
        .map_err(ToolError::from)
}

pub use file_snapshot::{MAX_DIRTY_BYTES, MAX_DIRTY_FILES, MAX_FILE_BYTES, MAX_SESSION_BLOB_BYTES};
pub use fork::{ForkAt, ForkError, fork_cut};
pub use revert::{RevertError, RevertOutcome, RevertTarget};
pub use scope_binding::{BundleRefresh, CatalogScopeCacheConfig};
pub use turn::advertise_tool;
pub use turn_end::{DRAIN_DEADLINE, TurnDrainReport};
pub use turn_gate::TurnLease;

/// Central session runtime: persistence, providers, tools, and turn execution.
///
/// Construct with [`SessionEngine::new`], then chain `with_*` builders for
/// interaction, hooks, and compaction. Turns append
/// events to the store and publish on the bus; observers never write the log.
///
/// Clones share execution handles and live provider publications.
pub struct SessionEngine {
    workspace_watches: hya_core::kernel::WorkspaceWatches,
    store: SessionStore,
    pure_context: bool,
    providers: ProviderSnapshots,
    /// Cross-model failover plane: preferred [`ModelRef`] → its ordered
    /// candidate chain (the preferred model itself first). Empty by default,
    /// which keeps turn streaming byte-identical to a direct router call.
    model_fallbacks: HashMap<ModelRef, Vec<ModelRef>>,
    /// Process-wide reasoning fallback applied after model defaults.
    global_reasoning: Option<ReasoningEffort>,
    /// A tool that, for an agent whose view holds it, is the only one offered
    /// to the model; the agent's other tools stay executable.
    exclusive_tool: Option<Arc<str>>,
    /// Configured Agent model categories used by fixed system-Agent calls.
    model_categories: Arc<CategoryRegistry>,
    runtime: Arc<RuntimeRegistry>,
    catalog_refresh: Option<Arc<dyn RuntimeCatalogRefresh>>,
    /// Scope overlay last-bind times and invalidation fan-out, shared by
    /// every clone of this engine.
    scope_cache: Arc<scope_binding::ScopeCache>,
    permission: PermissionPlane,
    interaction: InteractionPlane,
    native_services: Arc<RwLock<Vec<Arc<dyn hya_runtime_abi::NativeService>>>>,
    /// Every ABI v2 reducer registered so far; the store adapters are rebuilt
    /// from all of them, so owners and observers may register in any order.
    native_reducers: Arc<RwLock<Vec<Arc<dyn hya_runtime_abi::ProjectionReducer>>>>,
    project_activity: hya_tool::ProjectActivityPlane,
    /// Spilled tool-output artifact store carried to every tool call.
    artifacts: ArtifactPlane,
    /// Dynamic URI scheme handlers carried to every tool call.
    schemas: UriSchemaPlane,
    bus: EventBus,
    token_accounting: TokenAccounting,
    /// Context-reduction extensions the kernel runs before its own Rewrite,
    /// before each round and on `/summarize`.
    rewriters: Arc<[Arc<dyn hya_context::rewrite::Rewriter>]>,
    /// Process-wide hook chain: entries from every enabled source, in
    /// registration order. Per-binding bundle and plugin entries follow it.
    hooks: Arc<crate::hooks::HookChain>,
    /// Captured per-session lifecycle/event hooks ([`session_hooks`]).
    session_bundle_hooks: Arc<RwLock<session_hooks::SessionHookMap>>,
    transient_state: host_runtime::TransientState,
    /// Extension events staged by after-hooks of the tool result in flight.
    staged_events: host_runtime::StagedEvents,
    sidecar_environment: Option<Arc<dyn SidecarEnvironment>>,
    /// Runtime-owner claim used for durable stop/start records.
    runtime_owner: hya_proto::OwnerRunId,
    /// Single-active-turn registry shared by every clone of this engine.
    turn_gate: Arc<turn_gate::TurnGate>,
    /// Per-retry backoff schedule for transient/interrupted provider rounds.
    round_retry_waits: &'static [Duration],
}

impl Clone for SessionEngine {
    fn clone(&self) -> Self {
        Self {
            workspace_watches: self.workspace_watches.clone(),
            store: self.store.clone(),
            pure_context: self.pure_context,
            providers: self.providers.clone(),
            global_reasoning: self.global_reasoning,
            exclusive_tool: self.exclusive_tool.clone(),
            model_fallbacks: self.model_fallbacks.clone(),
            model_categories: self.model_categories.clone(),
            runtime: self.runtime.clone(),
            catalog_refresh: self.catalog_refresh.clone(),
            scope_cache: Arc::clone(&self.scope_cache),
            permission: self.permission.clone(),
            interaction: self.interaction.clone(),
            native_services: Arc::clone(&self.native_services),
            native_reducers: Arc::clone(&self.native_reducers),
            project_activity: self.project_activity.clone(),
            artifacts: self.artifacts,
            schemas: self.schemas.clone(),
            bus: self.bus.clone(),
            token_accounting: self.token_accounting.clone(),
            rewriters: Arc::clone(&self.rewriters),
            hooks: Arc::clone(&self.hooks),
            session_bundle_hooks: Arc::clone(&self.session_bundle_hooks),
            transient_state: Arc::clone(&self.transient_state),
            staged_events: Arc::clone(&self.staged_events),
            sidecar_environment: self.sidecar_environment.clone(),
            runtime_owner: self.runtime_owner,
            turn_gate: Arc::clone(&self.turn_gate),
            round_retry_waits: self.round_retry_waits,
        }
    }
}

impl SessionEngine {
    /// Set transient MCP sources for this session alone. Pass an empty list
    /// when the owning transport closes.
    pub fn set_session_mcp_sources(&self, session: SessionId, sources: Vec<crate::RuntimeSource>) {
        self.runtime.set_session_sources(session, sources);
    }

    /// Build an engine with an empty native extension chain and disconnected tool planes.
    ///
    /// Install runtime registrations with the relevant `with_*` builders.
    #[must_use]
    pub fn new(
        store: SessionStore,
        providers: Arc<ProviderRouter>,
        runtime: Arc<RuntimeRegistry>,
        permission: PermissionPlane,
        bus: EventBus,
    ) -> Self {
        if store.projection_reducers().is_empty() {
            store.set_projection_reducers(hya_tool::extension::projection_reducers());
        }
        let (interaction, _rx) = InteractionPlane::new();
        let (project_activity, activity_rx) = hya_tool::ProjectActivityPlane::new();
        let runtime_owner = hya_proto::OwnerRunId::new();
        let turn_gate = Arc::new(turn_gate::TurnGate::default());
        let artifacts = ArtifactPlane;
        let engine = Self {
            workspace_watches: Default::default(),
            store,
            providers: ProviderSnapshots::new(providers),
            pure_context: false,

            global_reasoning: None,
            exclusive_tool: None,
            model_fallbacks: HashMap::new(),
            model_categories: Arc::new(CategoryRegistry::default()),
            runtime,
            catalog_refresh: None,
            scope_cache: Arc::new(scope_binding::ScopeCache::new()),
            permission,
            interaction,
            native_services: Arc::new(RwLock::new(Vec::new())),
            native_reducers: Arc::new(RwLock::new(Vec::new())),
            project_activity,
            artifacts,
            schemas: UriSchemaPlane::default(),
            bus,
            token_accounting: TokenAccounting::default(),
            rewriters: Arc::from([]),
            hooks: Arc::new(crate::hooks::HookChain::default()),
            session_bundle_hooks: Arc::new(RwLock::new(HashMap::new())),
            transient_state: Arc::default(),
            staged_events: Arc::default(),
            sidecar_environment: None,
            runtime_owner,
            turn_gate,
            round_retry_waits: &crate::kernel::ROUND_RETRY_WAITS,
        };
        let store_for_activity = engine.store.clone();
        let gate_for_activity = Arc::clone(&engine.turn_gate);
        let active = Arc::new(move |session| gate_for_activity.is_active(session));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(crate::project_activity::serve(
                store_for_activity,
                active,
                activity_rx,
            ));
        }
        engine
    }

    /// Install native context rewriters in registration order.
    #[must_use]
    pub fn with_rewriters(
        mut self,
        rewriters: Vec<Arc<dyn hya_context::rewrite::Rewriter>>,
    ) -> Self {
        self.rewriters = rewriters.into();
        self
    }

    /// Record the id claimed with `SessionStore::claim_runtime_owner`.
    #[must_use]
    pub fn with_runtime_owner(mut self, owner: hya_proto::OwnerRunId) -> Self {
        self.runtime_owner = owner;
        self
    }
    /// The owner identity associated with this engine's store claim.
    #[must_use]
    pub fn runtime_owner(&self) -> hya_proto::OwnerRunId {
        self.runtime_owner
    }

    /// Install the cross-model failover plane: preferred [`ModelRef`] → its
    /// ordered candidate chain (the preferred model itself first, matching
    /// `ResolvedCategory.fallback_chain` semantics).
    ///
    /// Chains whose first candidate is not the preferred model are ignored
    /// rather than half-honored. With the default empty plane every request
    /// streams through its single preferred model exactly as before.
    #[must_use]
    pub fn with_model_fallbacks(mut self, fallbacks: HashMap<ModelRef, Vec<ModelRef>>) -> Self {
        self.model_fallbacks = fallbacks
            .into_iter()
            .filter(|(preferred, chain)| chain.first() == Some(preferred))
            .collect();
        self
    }

    /// Install the configured Agent model-category registry.
    #[must_use]
    pub fn with_model_categories(mut self, categories: Arc<CategoryRegistry>) -> Self {
        self.model_categories = categories;
        self
    }

    /// Skip external project instructions when recording a new session's context.
    #[must_use]
    pub fn with_pure_context(mut self, pure: bool) -> Self {
        self.pure_context = pure;
        self
    }

    /// Install the process-wide reasoning fallback.
    #[must_use]
    pub fn with_global_reasoning(mut self, reasoning: Option<ReasoningEffort>) -> Self {
        self.global_reasoning = reasoning;
        self
    }

    /// Offer only `tool` to the model of every agent whose view holds it.
    ///
    /// The agent's other tools stay executable (a tool reaches them through
    /// [`hya_tool::ToolCtx::nested`]) and are described inside `tool`'s
    /// description. A subagent's `report` stays offered. An agent without
    /// `tool` in its view is unaffected.
    #[must_use]
    pub fn with_exclusive_tool(mut self, tool: Option<String>) -> Self {
        self.exclusive_tool = tool.map(Arc::from);
        self
    }

    /// Append a hook to the process-wide chain.
    #[must_use]
    pub fn with_hooks(mut self, hook: Arc<dyn hya_runtime_abi::NativeHook>) -> Self {
        Arc::make_mut(&mut self.hooks).push(crate::hooks::HookEntry::new(hook));
        self
    }

    /// Replace the process-wide chain with the hooks of the enabled sources.
    #[must_use]
    pub fn with_hook_list(mut self, hooks: Vec<Arc<dyn hya_runtime_abi::NativeHook>>) -> Self {
        self.hooks = Arc::new(crate::hooks::HookChain::of_hooks(hooks));
        self
    }

    /// The process-wide hook chain.
    #[must_use]
    pub fn process_hooks(&self) -> &Arc<crate::hooks::HookChain> {
        &self.hooks
    }

    /// Replace dynamic URI scheme handlers on this engine's [`UriSchemaPlane`]
    /// with the given ABI v2 [`hya_runtime_abi::UriSchemaHandler`] list.
    ///
    /// Passing an empty list clears any default URI handlers (e.g. when
    /// `hya/agent-channels` is explicitly disabled).
    #[must_use]
    pub fn with_uri_schema_handlers(
        mut self,
        handlers: Vec<Arc<dyn hya_runtime_abi::UriSchemaHandler>>,
        runtime: Arc<dyn hya_runtime_abi::HostRuntime>,
    ) -> Self {
        let mut schemas = self.schemas.clear_uri_handlers();
        let mut described = BTreeMap::new();
        for handler in handlers {
            let scheme = (
                handler.scheme().to_owned(),
                handler.description().to_owned(),
            );
            let adapted =
                hya_runtime_abi::adapt_uri_schema_handler(handler, Some(Arc::clone(&runtime)));
            match schemas.clone().with_uri_handler(adapted) {
                Ok(updated) => {
                    schemas = updated;
                    described.insert(scheme.0, scheme.1);
                }
                Err(error) => {
                    tracing::warn!(%error, "skipping duplicate or protected ABI v2 URI handler");
                }
            }
        }
        self.schemas = schemas;
        self.runtime.set_uri_schemes(described);
        self
    }

    /// Read a process-local bundle value scoped to one session.
    pub fn get_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Option<Value> {
        host_runtime::get_transient(&self.transient_state, bundle, session, key)
    }

    /// Set a process-local bundle value or remove it with `None`.
    pub fn set_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
        value: Option<Value>,
    ) {
        host_runtime::set_transient(&self.transient_state, bundle, session, key, value);
    }

    /// Subscribe to changes of a process-local bundle value.
    pub fn subscribe_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> tokio::sync::watch::Receiver<Option<Value>> {
        host_runtime::subscribe_transient(&self.transient_state, bundle, session, key)
    }

    /// Suppress or re-enable in-turn unread-mail steering for `session`.
    pub fn set_mail_steer_suppressed(&self, session: SessionId, suppressed: bool) {
        self.set_transient_state(
            host_runtime::STEER_STATE_BUNDLE,
            session,
            host_runtime::STEER_SUPPRESSION_KEY,
            suppressed.then_some(Value::Bool(true)),
        );
    }

    /// Stage an extension event with the tool result `during` is committing
    /// ([`hya_runtime_abi::HostSessionStore::stage_extension_event`]).
    ///
    /// # Errors
    /// Returns `InvalidInput` when `during` has no tool result in its after-hooks.
    pub fn stage_extension_event(
        &self,
        during: SessionId,
        target: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        on_commit: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), hya_runtime_abi::HostError> {
        host_runtime::stage_event(
            &self.staged_events,
            during,
            target,
            bundle,
            kind,
            payload,
            on_commit,
        )
    }

    /// Accept staged events for `session`'s tool result, dropping stale ones.
    pub(crate) fn open_staged_events(&self, session: SessionId) {
        self.staged_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session, Vec::new());
    }

    /// Stop accepting staged events for `session` and return them in order.
    pub(crate) fn take_staged_events(&self, session: SessionId) -> Vec<host_runtime::StagedEvent> {
        self.staged_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&session)
            .unwrap_or_default()
    }

    /// Build a lightweight [`hya_runtime_abi::HostRuntime`] backed by this
    /// engine's store, bus, and turn gate.
    #[must_use]
    pub fn host_runtime(&self) -> Arc<dyn hya_runtime_abi::HostRuntime> {
        Arc::new(host_runtime::EngineHostRuntime {
            store: self.store.clone(),
            bus: self.bus.clone(),
            runtime_owner: self.runtime_owner,
            transient_state: Arc::clone(&self.transient_state),
            staged_events: Arc::clone(&self.staged_events),
            turn_gate: Arc::clone(&self.turn_gate),
        })
    }

    /// Install the environment used to start Bundle sidecars for public packages.
    #[must_use]
    pub fn with_sidecar_environment(mut self, environment: Arc<dyn SidecarEnvironment>) -> Self {
        self.sidecar_environment = Some(environment);
        self
    }

    /// Environment used to resolve per-agent bound sidecar factories, mirroring
    /// the task-tool spawn path; `None` outside application-owned engines.
    #[must_use]
    pub fn sidecar_environment(&self) -> Option<Arc<dyn SidecarEnvironment>> {
        self.sidecar_environment.clone()
    }

    /// Install optional catalog refresh before root runtime binds.
    #[must_use]
    pub fn with_catalog_refresh(mut self, refresh: Arc<dyn RuntimeCatalogRefresh>) -> Self {
        self.catalog_refresh = Some(refresh);
        self
    }

    /// Set the scope overlay cache limits (default: 32 scopes, 30 minutes
    /// idle). Shared with every clone of this engine.
    #[must_use]
    pub fn with_catalog_scope_cache(self, config: scope_binding::CatalogScopeCacheConfig) -> Self {
        self.set_catalog_scope_cache_config(config);
        self
    }

    /// Replace the default disconnected interaction plane.
    #[must_use]
    pub fn with_interaction(mut self, interaction: InteractionPlane) -> Self {
        self.interaction = interaction;
        self
    }

    /// Register started ABI v2 [`NativeService`](hya_runtime_abi::NativeService) instances
    /// so session busy, cancellation, and delete-idle coordination include them.
    pub fn register_native_services(&self, services: Vec<Arc<dyn hya_runtime_abi::NativeService>>) {
        self.native_services
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(services);
    }

    /// Register ABI v2 [`ProjectionReducer`](hya_runtime_abi::ProjectionReducer)
    /// instances on the underlying event store.
    ///
    /// A reducer's [`observed_bundles`](hya_runtime_abi::ProjectionReducer::observed_bundles)
    /// also receive those bundles' events, after the owner folds them. Calls
    /// accumulate: a reducer and its observers may arrive in separate calls.
    pub fn register_native_projection_reducers(
        &self,
        reducers: Vec<Arc<dyn hya_runtime_abi::ProjectionReducer>>,
    ) {
        let mut all = self
            .native_reducers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        all.extend(reducers);
        let mut adapters: std::collections::BTreeMap<String, NativeReducerAdapter> =
            std::collections::BTreeMap::new();
        for reducer in all.iter() {
            let bundle = reducer.bundle_id().to_string();
            adapters
                .entry(bundle.clone())
                .or_insert_with(|| NativeReducerAdapter::observing(bundle))
                .inner = Some(Arc::clone(reducer));
        }
        for reducer in all.iter() {
            for observed in reducer.observed_bundles() {
                adapters
                    .entry((*observed).to_string())
                    .or_insert_with(|| NativeReducerAdapter::observing((*observed).into()))
                    .observers
                    .push(Arc::clone(reducer));
            }
        }
        for adapter in adapters.into_values() {
            self.store.register_projection_reducer(Arc::new(adapter));
        }
    }

    /// Return `true` if any registered native service owns active background work on `session`.
    #[must_use]
    pub fn has_active_service_work(&self, session: SessionId) -> bool {
        self.native_services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|service| service.is_session_busy(session))
    }

    /// Cancel active background work on `session` across all registered native services.
    #[must_use]
    pub fn cancel_service_work(&self, session: SessionId) -> bool {
        let services = self
            .native_services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut cancelled = false;
        for service in services {
            cancelled |= service.cancel_session(session);
        }
        cancelled
    }

    /// Wait until all registered native services finish any active work on `session`.
    ///
    /// # Errors
    /// Returns [`CoreError::Invalid`] if a native service reports a wait error.
    pub async fn wait_service_work_idle(&self, session: SessionId) -> Result<(), CoreError> {
        let services = self
            .native_services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for service in services {
            service
                .wait_session_idle(session)
                .await
                .map_err(|error| CoreError::Invalid(error.to_string()))?;
        }
        Ok(())
    }

    /// Choose how window occupancy is measured for compaction decisions.
    ///
    /// Defaults to [`crate::tokens::TokenAccountingMode::Auto`], which believes
    /// a route's reported usage only while it stays plausible and otherwise
    /// falls back to the local tokenizer.
    #[must_use]
    pub fn with_token_accounting(mut self, accounting: TokenAccounting) -> Self {
        self.token_accounting = accounting;
        self
    }

    /// Override the per-retry backoff schedule for provider round retries.
    ///
    /// Defaults to [`crate::kernel::ROUND_RETRY_WAITS`].
    #[must_use]
    pub fn with_round_retry_waits(mut self, waits: &'static [Duration]) -> Self {
        self.round_retry_waits = waits;
        self
    }

    /// Live event bus for this engine.
    #[must_use]
    pub fn bus(&self) -> &EventBus {
        &self.bus
    }

    /// Session event store.
    #[must_use]
    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// Process permission plane. Remembered grants installed on it are shared
    /// with every session plane derived from it.
    #[must_use]
    pub fn permission_plane(&self) -> &PermissionPlane {
        &self.permission
    }
}

/// Exact-lookup a fixed Harness system agent from a captured TurnBinding.
///
/// Accepts only [`FixedSystemAgent`] — callers cannot pass an arbitrary ID.
/// Not agent spawn and not a generic bypass surface.
fn fixed_system_agent(
    binding: &TurnBinding,
    agent: FixedSystemAgent,
) -> Result<AgentDefinition<'_>, CoreError> {
    let stable_id = agent.stable_id();
    binding
        .resolve_agent(stable_id)
        .ok_or_else(|| CoreError::AgentDefinitionMissing {
            agent_id: stable_id.to_string(),
        })
}

/// Bridges an ABI v2 native bundle [`hya_runtime_abi::ProjectionReducer`] onto
/// the host's [`hya_proto::ProjectionReducer`] pipeline for one bundle's
/// events: its owner (when loaded) folds them, then each observer folds them
/// into its own state.
struct NativeReducerAdapter {
    bundle: String,
    inner: Option<Arc<dyn hya_runtime_abi::ProjectionReducer>>,
    observers: Vec<Arc<dyn hya_runtime_abi::ProjectionReducer>>,
}

impl NativeReducerAdapter {
    fn observing(bundle: String) -> Self {
        Self {
            bundle,
            inner: None,
            observers: Vec::new(),
        }
    }

    fn fold_owned(
        inner: &dyn hya_runtime_abi::ProjectionReducer,
        projection: &mut hya_proto::Projection,
        ctx: &hya_runtime_abi::ExtensionEventContext,
    ) {
        let state = projection
            .extensions
            .entry(ctx.bundle.clone())
            .or_insert_with(|| inner.initial_state());
        if inner.apply(state, ctx).is_err() {
            return;
        }
        // A reducer's tool-output overrides become the parts' eviction notices,
        // which the kernel sends in place of the outputs.
        for replaced in inner.tool_output_overrides(ctx) {
            if let Some(hya_proto::PartProjection::Tool {
                eviction_notice, ..
            }) = projection
                .session
                .messages
                .iter_mut()
                .rev()
                .flat_map(|row| row.parts.iter_mut())
                .find(|part| part.id() == replaced.part)
            {
                *eviction_notice = Some(replaced.output);
            }
        }
    }
}

impl hya_proto::ProjectionReducer for NativeReducerAdapter {
    fn bundle_id(&self) -> &str {
        &self.bundle
    }

    fn version(&self) -> u32 {
        // Observers change the fold, so they are part of the snapshot signature.
        self.observers.iter().fold(1u32, |hash, observer| {
            observer.bundle_id().bytes().fold(hash, |hash, byte| {
                hash.wrapping_mul(31).wrapping_add(u32::from(byte))
            })
        })
    }

    fn fold_extension(
        &self,
        projection: &mut hya_proto::Projection,
        session: SessionId,
        kind: &str,
        payload: &Value,
    ) {
        let ctx = hya_runtime_abi::ExtensionEventContext {
            session,
            seq: hya_proto::EventSeq(projection.last_seq),
            ts_millis: 0,
            bundle: self.bundle.clone(),
            kind: kind.to_string(),
            payload: payload.clone(),
        };
        if let Some(inner) = &self.inner {
            Self::fold_owned(inner.as_ref(), projection, &ctx);
        }
        for observer in &self.observers {
            let state = projection
                .extensions
                .entry(observer.bundle_id().to_string())
                .or_insert_with(|| observer.initial_state());
            if let Err(error) = observer.apply(state, &ctx) {
                tracing::warn!(observer = observer.bundle_id(), %error, "observed event fold failed");
            }
        }
    }
}

/// Side-call options from a fixed system definition and bound preference.
///
/// Prepared prompt, configured direct/category policy, and explicit reasoning
/// apply when present. An eligible remembered model replaces the caller's
/// fallback only when the definition has no configured route.
pub(crate) fn side_call_options_from_definition(
    definition: &AgentDefinition<'_>,
    categories: &CategoryRegistry,
    preference: Option<&ModelRef>,
    is_servable: &dyn Fn(&ModelRef) -> bool,
) -> SideCallOptions {
    SideCallOptions {
        system: definition.prompt.map(str::to_string),
        model: crate::category::resolve_configured_agent_model(
            &definition.model_policy,
            categories,
            is_servable,
        )
        .or_else(|| {
            crate::category::eligible_agent_model_preference(definition, preference, is_servable)
                .cloned()
        }),
        reasoning: definition
            .model_policy
            .reasoning
            .as_deref()
            .and_then(ReasoningEffort::parse),
    }
}
