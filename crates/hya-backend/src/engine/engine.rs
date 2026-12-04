use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use hya_native_v3_wire::domain::{MessageId, ModelRef, SessionId, ToolCallId};
use hya_provider::{ProviderRouter, ReasoningEffort};
use hya_store::SessionStore;
use hya_tool::handle::{ArtifactPlane, UriSchemaPlane};
use hya_tool::{InteractionPlane, PermissionPlane, ResolvedTool, ToolError};
use serde_json::Value;

use crate::core::error::CoreError;
use crate::engine::agent_catalog::AgentDefinition;
use crate::engine::bus::EventBus;
use crate::engine::sidecar::SidecarEnvironment;
use crate::engine::tokens::TokenAccounting;
use crate::engine::{CategoryRegistry, RuntimeRegistry};

mod admission;
mod agent_binding;
mod events;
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
mod scoped_grants;
pub(crate) use scoped_grants::{SessionGrantChange, SessionGrantChangeKind};
mod session_hooks;
mod session_state;
mod shell;
mod side_call;
mod stream_governor;
mod stream_round;
mod summary;
mod text_complete;
mod tool_completion;
mod tool_error;
mod tool_reservation;
mod turn;
mod turn_end;
mod turn_gate;

pub use agent_binding::AgentSpec;
use agent_binding::{agent_roster, agent_with_bound_skills};
pub(crate) use agent_binding::{
    agent_with_guidance_layer, effective_agent_for_binding_with_sidecar_tools,
};
pub(crate) use host_runtime::StoreHostAdapter;
pub use model_probe::{MODEL_PROBE_PROMPT, ModelProbeReply};
pub use models::ProviderSnapshot;
use models::{ProviderSnapshots, TurnEffortFallback};
pub(crate) use permissions::StepApprovalBatch;
pub use scope_binding::RuntimeCatalogRefresh;
pub use session_state::CreateSession;
pub(crate) use session_state::projection_workdir;
use session_state::session_workdir;
pub use shell::ClaimedUserTool;
pub use shell::ShellTurnOutcome;
pub use side_call::SideCallOptions;
pub use turn::DrivenTurn;
pub(crate) use turn::DrivenTurnAdmission;
pub use turn::DrivenTurnEnd;
pub use turn::ExplicitModelRoute;
pub use turn::ExplicitModelRouteCandidate;
pub use turn::ExplicitTurnRoute;
pub use turn::FencedSidecars;

async fn authorize_tool_call(
    resolved: &ResolvedTool,
    input: &Value,
    permission: &permissions::ToolPermission,
    message: MessageId,
    call: ToolCallId,
    own_call: bool,
) -> Result<(PermissionPlane, u64), ToolError> {
    let invocation = resolved.invocation(input)?;
    authorize_invocation(&invocation, permission, message, call, own_call).await
}

async fn authorize_invocation(
    invocation: &hya_tool::Invocation,
    permission: &permissions::ToolPermission,
    message: MessageId,
    call: ToolCallId,
    own_call: bool,
) -> Result<(PermissionPlane, u64), ToolError> {
    loop {
        let (generation, plane) = permission.view();
        let mut plane = plane.for_tool_call(message, call);
        if own_call {
            plane = plane.approving_own_call();
        }
        let authorized = plane.authorize(invocation).await?;
        if permission.generation() == generation {
            return Ok((
                permission.follow_approval(authorized, generation),
                generation,
            ));
        }
    }
}

pub(crate) use fork::{ForkAt, ForkError, fork_cut};
pub use revert::RevertError;
pub use revert::RevertOutcome;
pub use revert::RevertTarget;
pub use scope_binding::BundleRefresh;
pub use scope_binding::CatalogScopeCacheConfig;
pub(crate) use stream_governor::{DepthAdmissionMetrics, StreamGovernorPolicy};
pub use turn_end::{DRAIN_DEADLINE, TurnDrainReport};
pub use turn_gate::{AdmittedTurn, TurnLease, TurnOutcome, TurnOutcomeWatch};

/// See [`SessionEngine::with_code_tool`].
#[derive(Clone)]
pub(crate) struct CodeTool {
    pub(crate) name: Arc<str>,
    pub(crate) exclusive: bool,
}

/// Central session runtime: persistence, providers, tools, and turn execution.
///
/// Construct with [`SessionEngine::new`], then chain `with_*` builders for
/// interaction, hooks, and compaction. Turns append
/// events to the store and publish on the bus; observers never write the log.
///
/// Clones share execution handles and live provider publications.
pub struct SessionEngine {
    workspace_watches: crate::core::kernel::WorkspaceWatches,
    store: SessionStore,
    pure_context: bool,
    providers: ProviderSnapshots,
    /// Cross-model failover plane: preferred [`ModelRef`] → its ordered
    /// candidate chain (the preferred model itself first). Empty by default,
    /// which keeps turn streaming byte-identical to a direct router call.
    model_fallbacks: HashMap<ModelRef, Vec<ModelRef>>,
    /// Process-wide reasoning fallback applied after model defaults.
    global_reasoning: Option<ReasoningEffort>,
    /// The Code Mode tool, for the agents whose view holds it.
    code_tool: Option<CodeTool>,
    /// Configured Agent model categories used by fixed system-Agent calls.
    model_categories: Arc<CategoryRegistry>,
    runtime: Arc<RuntimeRegistry>,
    catalog_refresh: Option<Arc<dyn RuntimeCatalogRefresh>>,
    scope_invalidations: Arc<scope_binding::ScopeInvalidations>,
    permission: PermissionPlane,
    session_permissions: Arc<permissions::SessionPermissions>,
    interaction: InteractionPlane,
    push_services: Vec<Arc<dyn crate::engine::PushService>>,
    service_leases: Arc<crate::engine::service_activity::ServiceActivity>,
    native_services: Arc<RwLock<Vec<Arc<dyn hya_tool::host_runtime::NativeService>>>>,
    /// Spilled tool-output artifact store carried to every tool call.
    artifacts: ArtifactPlane,
    /// Dynamic URI scheme handlers carried to every tool call.
    schemas: UriSchemaPlane,
    /// Generic in-lock post-write normalizers carried to every tool call via
    /// [`hya_tool::ToolCtx::extensions`].
    post_write: hya_tool::PostWritePlane,
    bus: EventBus,
    token_accounting: TokenAccounting,
    /// Context-reduction extensions the kernel runs before its own Rewrite,
    /// before each round and on `/summarize`.
    rewriters: Arc<[Arc<dyn hya_tool::rewrite::Rewriter>]>,
    /// Process-wide hook chain: entries from every enabled source, in
    /// registration order. Per-binding bundle and plugin entries follow it.
    hooks: Arc<crate::engine::hooks::HookChain>,
    /// Captured per-session lifecycle/event hooks ([`session_hooks`]).
    session_bundle_hooks: Arc<session_hooks::SessionHookMap>,
    transient_state: host_runtime::TransientState,
    /// Extension events staged by each tool call in flight.
    staged_events: host_runtime::StagedEvents,
    tool_completion: Arc<std::sync::Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>>,
    sidecar_environment: Option<Arc<dyn SidecarEnvironment>>,
    fenced_sidecars: Arc<crate::engine::FencedSidecars>,
    /// Runtime-owner claim used for durable stop/start records.
    runtime_owner: hya_native_v3_wire::domain::OwnerRunId,
    /// Single-active-turn registry shared by every clone of this engine.
    turn_gate: Arc<turn_gate::TurnGate>,
    stream_governor: Arc<stream_governor::StreamGovernor>,
    permission_mode_revisions: permissions::ModeRevisions,
    /// Per-retry backoff schedule for transient/interrupted provider rounds.
    round_retry_waits: &'static [Duration],
    /// Off-thread FIFO dispatcher for `HookPoint::EventObserve` hooks.
    event_observers: Arc<events::EventObserverDispatcher>,
}

impl Clone for SessionEngine {
    fn clone(&self) -> Self {
        Self {
            workspace_watches: self.workspace_watches.clone(),
            store: self.store.clone(),
            pure_context: self.pure_context,
            providers: self.providers.clone(),
            global_reasoning: self.global_reasoning,
            code_tool: self.code_tool.clone(),
            model_fallbacks: self.model_fallbacks.clone(),
            model_categories: self.model_categories.clone(),
            runtime: self.runtime.clone(),
            catalog_refresh: self.catalog_refresh.clone(),
            scope_invalidations: Arc::clone(&self.scope_invalidations),
            permission: self.permission.clone(),
            session_permissions: Arc::clone(&self.session_permissions),
            interaction: self.interaction.clone(),
            push_services: self.push_services.clone(),
            service_leases: self.service_leases.clone(),
            native_services: Arc::clone(&self.native_services),
            artifacts: self.artifacts,
            schemas: self.schemas.clone(),
            post_write: self.post_write.clone(),
            bus: self.bus.clone(),
            token_accounting: self.token_accounting.clone(),
            rewriters: Arc::clone(&self.rewriters),
            hooks: Arc::clone(&self.hooks),
            session_bundle_hooks: Arc::clone(&self.session_bundle_hooks),
            transient_state: Arc::clone(&self.transient_state),
            staged_events: Arc::clone(&self.staged_events),
            tool_completion: Arc::clone(&self.tool_completion),
            sidecar_environment: self.sidecar_environment.clone(),
            fenced_sidecars: self.fenced_sidecars.clone(),
            runtime_owner: self.runtime_owner,
            turn_gate: Arc::clone(&self.turn_gate),
            stream_governor: Arc::clone(&self.stream_governor),
            permission_mode_revisions: self.permission_mode_revisions.clone(),
            round_retry_waits: self.round_retry_waits,
            event_observers: Arc::clone(&self.event_observers),
        }
    }
}

impl SessionEngine {
    /// Set transient MCP sources for this session alone. Pass an empty list
    /// when the owning transport closes.
    pub(crate) fn set_session_mcp_sources(
        &self,
        session: SessionId,
        sources: Vec<crate::engine::RuntimeSource>,
    ) {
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
        let (interaction, _rx) = InteractionPlane::new();
        let runtime_owner = hya_native_v3_wire::domain::OwnerRunId::new();
        let session_permissions = Arc::<permissions::SessionPermissions>::default();
        let turn_gate = Arc::new(turn_gate::TurnGate::new(
            store.clone(),
            Arc::clone(&session_permissions.grants),
            bus.clone(),
        ));
        let artifacts = ArtifactPlane;
        let event_observers = Arc::new(events::EventObserverDispatcher::new(bus.clone()));
        Self {
            workspace_watches: Default::default(),
            store,
            providers: ProviderSnapshots::new(providers),
            pure_context: false,

            global_reasoning: None,
            code_tool: None,
            model_fallbacks: HashMap::new(),
            model_categories: Arc::new(CategoryRegistry::default()),
            runtime,
            catalog_refresh: None,
            scope_invalidations: Arc::new(scope_binding::ScopeInvalidations::new()),
            permission,
            session_permissions,
            interaction,
            push_services: Vec::new(),
            service_leases: Arc::default(),
            native_services: Arc::new(RwLock::new(Vec::new())),
            artifacts,
            schemas: UriSchemaPlane::default(),
            post_write: hya_tool::PostWritePlane::default(),
            bus,
            token_accounting: TokenAccounting::default(),
            rewriters: Arc::from([]),
            hooks: Arc::new(crate::engine::hooks::HookChain::default()),
            session_bundle_hooks: Arc::default(),
            transient_state: Arc::default(),
            staged_events: Arc::default(),
            tool_completion: Arc::default(),
            sidecar_environment: None,
            fenced_sidecars: Arc::default(),
            runtime_owner,
            turn_gate,
            stream_governor: Arc::default(),
            permission_mode_revisions: Default::default(),
            round_retry_waits: &crate::core::kernel::ROUND_RETRY_WAITS,
            event_observers,
        }
    }

    /// Install native context rewriters in registration order.
    #[must_use]
    pub fn with_rewriters(mut self, rewriters: Vec<Arc<dyn hya_tool::rewrite::Rewriter>>) -> Self {
        self.rewriters = rewriters.into();
        self
    }

    /// Install generic in-lock post-write file normalizers in registration order.
    #[must_use]
    pub(crate) fn with_post_write_normalizers(
        mut self,
        normalizers: Vec<Arc<dyn hya_tool::PostWriteNormalizer>>,
    ) -> Self {
        self.post_write = hya_tool::PostWritePlane::new(normalizers);
        self
    }

    /// Record the id claimed with `SessionStore::claim_runtime_owner`.
    #[must_use]
    pub fn with_runtime_owner(mut self, owner: hya_native_v3_wire::domain::OwnerRunId) -> Self {
        self.runtime_owner = owner;
        self
    }
    /// The owner identity associated with this engine's store claim.
    #[must_use]
    pub fn runtime_owner(&self) -> hya_native_v3_wire::domain::OwnerRunId {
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
    pub(crate) fn with_model_categories(mut self, categories: Arc<CategoryRegistry>) -> Self {
        self.model_categories = categories;
        self
    }

    /// Skip external project instructions when recording a new session's context.
    #[must_use]
    pub fn with_pure_context(mut self, pure: bool) -> Self {
        self.pure_context = pure;
        self
    }

    /// Whether this engine suppresses ambient project/user context (`--pure`).
    #[must_use]
    pub(crate) fn is_pure_context(&self) -> bool {
        self.pure_context
    }

    /// Install the process-wide reasoning fallback.
    #[must_use]
    pub fn with_global_reasoning(mut self, reasoning: Option<ReasoningEffort>) -> Self {
        self.global_reasoning = reasoning;
        self
    }

    /// Name `tool` the Code Mode tool: for every agent offered it, the
    /// agent's code-only tools ([`hya_tool::ResolvedTool::is_code_only`]),
    /// or with `exclusive` all its other tools, are not offered to the model.
    ///
    /// They stay executable (a tool reaches them through
    /// [`hya_tool::ToolCtx::nested`]) and are described inside `tool`'s
    /// description. A subagent's `report` stays offered. An agent not offered
    /// `tool` is offered its code-only tools.
    #[must_use]
    pub fn with_code_tool(mut self, tool: Option<String>, exclusive: bool) -> Self {
        self.code_tool = tool.map(|name| CodeTool {
            name: Arc::from(name),
            exclusive,
        });
        self
    }

    /// Append a hook to the process-wide chain.
    #[must_use]
    pub fn with_hooks(mut self, hook: Arc<dyn hya_tool::host_runtime::NativeHook>) -> Self {
        Arc::make_mut(&mut self.hooks).push(crate::engine::hooks::HookEntry::new(hook));
        self
    }

    /// Replace the process-wide chain with the hooks of the enabled sources.
    #[must_use]
    pub fn with_hook_list(self, hooks: Vec<Arc<dyn hya_tool::host_runtime::NativeHook>>) -> Self {
        self.with_hook_chain(crate::engine::hooks::HookChain::of_hooks(hooks))
    }

    /// Replace the process-wide chain with prepared hook entries.
    #[must_use]
    pub fn with_hook_chain(mut self, hooks: crate::engine::hooks::HookChain) -> Self {
        self.hooks = Arc::new(hooks);
        self
    }

    /// The process-wide hook chain.
    #[must_use]
    pub(crate) fn process_hooks(&self) -> &Arc<crate::engine::hooks::HookChain> {
        &self.hooks
    }

    /// Replace dynamic URI scheme handlers on this engine's [`UriSchemaPlane`]
    /// with the given ABI v2 [`hya_tool::host_runtime::UriSchemaHandler`] list.
    ///
    /// Passing an empty list clears any default URI handlers.
    #[must_use]
    pub(crate) fn with_uri_schema_handlers(
        mut self,
        handlers: Vec<Arc<dyn hya_tool::host_runtime::UriSchemaHandler>>,
        runtime: Arc<dyn hya_tool::host_runtime::HostRuntime>,
    ) -> Self {
        let mut schemas = self.schemas.clear_uri_handlers();
        let mut described = BTreeMap::new();
        for handler in handlers {
            let scheme = (
                handler.scheme().to_owned(),
                handler.description().to_owned(),
            );
            let adapted = hya_tool::host_runtime::adapt_uri_schema_handler(
                handler,
                Some(Arc::clone(&runtime)),
            );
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
    pub(crate) fn get_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Option<Value> {
        host_runtime::get_transient(&self.transient_state, bundle, session, key)
    }

    /// Set a process-local bundle value or remove it with `None`.
    pub(crate) fn set_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
        value: Option<Value>,
    ) {
        host_runtime::set_transient(&self.transient_state, bundle, session, key, value);
    }

    /// Subscribe to changes of a process-local bundle value.
    pub(crate) fn subscribe_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> tokio::sync::watch::Receiver<Option<Value>> {
        host_runtime::subscribe_transient(&self.transient_state, bundle, session, key)
    }

    /// Stage an extension event with the tool result `during` is committing
    /// ([`hya_tool::host_runtime::HostSessionStore::stage_extension_event`]).
    ///
    /// # Errors
    /// Returns `InvalidInput` when the current future has no active call in `during`.
    pub(crate) fn stage_extension_event(
        &self,
        during: SessionId,
        target: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        on_commit: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), hya_tool::host_runtime::HostError> {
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

    /// Capture the current tool-result staging authority for a reverse RPC.
    /// It accepts events until that tool result leaves the staging phase.
    pub(crate) fn capture_event_stager(
        &self,
        session: SessionId,
    ) -> Option<
        impl Fn(
            hya_native_v3_wire::domain::Event,
            hya_tool::tool_host::OnCommit,
        ) -> Result<(), hya_tool::host_runtime::HostError>
        + Send
        + Sync
        + use<>,
    > {
        let key = host_runtime::ACTIVE_STAGED_CALL_KEY
            .try_with(|&key| key)
            .ok()?;
        if key.0 != session {
            return None;
        }
        let staged = Arc::clone(&self.staged_events);
        Some(move |event, on_commit| host_runtime::stage_for_call(&staged, key, event, on_commit))
    }

    /// Build a lightweight [`hya_tool::host_runtime::HostRuntime`] backed by this
    /// engine's store, bus, permission plane, and turn gate.
    #[must_use]
    pub fn host_runtime(&self) -> Arc<dyn hya_tool::host_runtime::HostRuntime> {
        Arc::new(host_runtime::EngineHostRuntime {
            engine: self.clone(),
            adapter: StoreHostAdapter::new(self.store.clone(), self.runtime_owner),
            bus: self.bus.clone(),
            transient_state: Arc::clone(&self.transient_state),
            staged_events: Arc::clone(&self.staged_events),
            turn_gate: Arc::clone(&self.turn_gate),
            permission: self.permission.clone(),
        })
    }

    /// Install the environment used to start Bundle sidecars for public packages.
    #[must_use]
    pub fn with_sidecar_environment(mut self, environment: Arc<dyn SidecarEnvironment>) -> Self {
        self.sidecar_environment = Some(environment);
        self
    }

    /// Share the bundle-driven sidecar table with the host runtime so session
    /// lifecycle operations can close its entries.
    pub(crate) fn with_fenced_sidecars(
        mut self,
        sidecars: Arc<crate::engine::FencedSidecars>,
    ) -> Self {
        self.fenced_sidecars = sidecars;
        self
    }

    /// Environment used to resolve per-agent bound sidecar factories, mirroring
    /// the task-tool spawn path; `None` outside application-owned engines.
    #[must_use]
    pub(crate) fn sidecar_environment(&self) -> Option<Arc<dyn SidecarEnvironment>> {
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

    /// Register started ABI v2 [`NativeService`](hya_tool::host_runtime::NativeService) instances
    /// so session busy, cancellation, and delete-idle coordination include them.
    pub fn register_native_services(
        &self,
        services: Vec<Arc<dyn hya_tool::host_runtime::NativeService>>,
    ) {
        self.native_services
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(services);
    }

    /// Install async background service controls before the engine is published.
    pub(crate) fn with_push_services(
        mut self,
        services: Vec<Arc<dyn crate::engine::PushService>>,
    ) -> Self {
        self.push_services = services;
        self
    }

    /// Hold a busy reference from acquisition until the service releases it.
    pub(crate) fn acquire_service_lease(&self, session: SessionId) -> crate::engine::ServiceLease {
        self.service_leases.acquire(self.bus.clone(), session)
    }

    /// Query only services on the legacy pull interface.
    #[must_use]
    pub(crate) fn has_legacy_service_work(&self, session: SessionId) -> bool {
        self.native_services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|service| service.is_session_busy(session))
    }

    /// Probe activity reported by native services (push leases or legacy pull) without counting host leases.
    #[must_use]
    pub(crate) fn has_native_service_work(&self, session: SessionId) -> bool {
        self.service_leases.contains(session) || self.has_legacy_service_work(session)
    }

    /// Return `true` if a host lease or any registered native service owns active background work on `session`.
    #[must_use]
    pub(crate) fn has_active_service_work(&self, session: SessionId) -> bool {
        self.admitted_scope_work(session) || self.has_native_service_work(session)
    }

    /// Observe activity without the client ring's lag semantics. The caller
    /// retains the observer and must only enqueue updates in the callback:
    /// turn updates run under the gate lock to preserve lease order.
    pub(crate) fn observe_session_activity(
        &self,
        observer: &Arc<crate::engine::SessionActivityObserver>,
    ) {
        self.service_leases
            .observe(observer, || self.turn_gate.observe_activity(observer));
    }

    /// Snapshot sessions with an active engine turn or native service run.
    ///
    /// Native services expose per-session checks, so recovering after a
    /// missed notification checks both acknowledged and persisted sessions.
    /// The second result is false when the disk listing failed. The first
    /// still includes known active sessions and callers can retry the scan.
    pub async fn active_sessions(&self) -> (Vec<SessionId>, bool) {
        let has_services = !self
            .native_services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        let mut active = self.admitted_scope_sessions();
        let mut complete = true;
        if has_services {
            let mut candidates = self.store.in_memory_session_ids();
            match self.store.list_sessions().await {
                Ok(sessions) => candidates.extend(sessions.into_iter().map(|info| info.session)),
                Err(error) => {
                    tracing::warn!(%error, "could not list persisted sessions for busy resync");
                    complete = false;
                }
            }
            active.extend(
                candidates
                    .into_iter()
                    .filter(|&session| self.has_legacy_service_work(session)),
            );
        }
        active.extend(self.service_leases.sessions());
        active.extend(self.turn_gate.active_sessions());
        (active.into_iter().collect(), complete)
    }

    /// Cancel active background work on `session` across all registered native services.
    #[must_use]
    pub(crate) async fn cancel_service_work(&self, session: SessionId) -> bool {
        let services = self
            .native_services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut cancelled = self.cancel_admitted_scope_work(session);
        for service in services {
            cancelled |= service.cancel_session(session);
        }
        for result in futures::future::join_all(
            self.push_services
                .iter()
                .map(|service| service.cancel_session(session)),
        )
        .await
        {
            match result {
                Ok(signalled) => cancelled |= signalled,
                Err(error) => {
                    tracing::warn!(%session, %error, "native service cancellation failed")
                }
            }
        }
        cancelled
    }

    /// Wait for host-admitted and registered native service work on `session`.
    ///
    /// # Errors
    /// Returns [`CoreError::Invalid`] if a native service reports a wait error.
    pub(crate) async fn wait_service_work_idle(&self, session: SessionId) -> Result<(), CoreError> {
        self.wait_admitted_scope_work(session).await;
        for service in &self.push_services {
            service
                .wait_session_idle(session)
                .await
                .map_err(|error| CoreError::Invalid(error.to_string()))?;
        }
        self.wait_legacy_service_work_idle(session).await?;
        self.service_leases.wait_idle(session).await;
        Ok(())
    }

    /// Wait for services on the legacy pull interface only.
    pub(crate) async fn wait_legacy_service_work_idle(
        &self,
        session: SessionId,
    ) -> Result<(), CoreError> {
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
    /// Defaults to [`crate::engine::tokens::TokenAccountingMode::Auto`], which believes
    /// a route's reported usage only while it stays plausible and otherwise
    /// falls back to the local tokenizer.
    #[must_use]
    pub fn with_token_accounting(mut self, accounting: TokenAccounting) -> Self {
        self.token_accounting = accounting;
        self
    }

    /// Override the per-retry backoff schedule for provider round retries.
    ///
    /// Defaults to [`crate::core::kernel::ROUND_RETRY_WAITS`].
    #[must_use]
    pub fn with_round_retry_waits(mut self, waits: &'static [Duration]) -> Self {
        self.round_retry_waits = waits;
        self
    }

    /// The host event bus and ordered client feed for this engine.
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
    pub(crate) fn permission_plane(&self) -> &PermissionPlane {
        &self.permission
    }
}

/// One-off call options from an agent definition and bound preference.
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
        model: crate::engine::category::resolve_configured_agent_model(
            &definition.model_policy,
            categories,
            is_servable,
        )
        .or_else(|| {
            crate::engine::category::eligible_agent_model_preference(
                definition,
                preference,
                is_servable,
            )
            .cloned()
        }),
        reasoning: definition
            .model_policy
            .reasoning
            .as_deref()
            .and_then(ReasoningEffort::parse),
    }
}

#[cfg(test)]
pub(crate) mod read_in_code_tests;
