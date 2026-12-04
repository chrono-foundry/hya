//! App-layer [`hya_tool::host_runtime::HostRuntime`] implementation injected into
//! ABI v2 native bundles (`hya/coding-extras`, `hya/hashline`, `hya/goal`, `hya/loop`, etc.).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use futures::StreamExt as _;
use hya_bundle::{Bundle, PreparedAgent};
use hya_engine::{
    AgentSpec, BundleApiCall, BundleApiError, CategoryRegistry, CoreError, CreateSession,
    DrivenTurn, DrivenTurnAdmission, DrivenTurnEnd, ExplicitModelRoute,
    ExplicitModelRouteCandidate, ExplicitTurnRoute, FencedSidecars, HookChain, SessionEngine,
    SidecarEnvironment as _, StoreHostAdapter, TurnBinding, apply_agent_model_preference,
    resolve_configured_agent_model,
};
use hya_proto::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishReason, Message, MessageId, ModelRef,
    OwnerRunId, PartProjection, ProjectChanges, ProjectId, Projection, Role, SessionId,
    SessionKind, TokenUsage,
};
use hya_provider::{CompletionRequest, ProviderRouter, ReasoningEffort};
use hya_store::SessionStore;
use hya_tool::host_runtime::{
    AgentCallOptions, AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult,
    BundleCatalogSummary, BundleClaimLease, BundleClaimRequest, BundleStateEntry, ExtensionEntry,
    ExtensionKind, HostBundleStorage, HostCatalogReader, HostError, HostEventBus,
    HostExtensionRegistry, HostModelCaller, HostRuntime, HostSessionStore, HostTurnRunner,
    ModelCallRequest, ModelCallResponse, ModelCatalogEntry, ModelCatalogSnapshot, ModelRouteEntry,
    ModelStreamChunk, ModelToolCall, ModelWindowInfo, NativeDriver, ResolvedModelRoute,
    ResolvedModelRouteCandidate, ScopeCatalogSnapshot, SessionListFilter, SessionSummaryMeta,
    TurnAdmission, TurnOutcome, TurnSpawnRequest, TurnStart, TurnStartRequest, TurnStatus,
};
use hya_tool::{AgentDef, SkillCatalogEntry};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::bundle_runtime::sidecar::environment::BundleSidecarEnvironment;

/// [`HostRuntime`] backed by `hya-app`'s [`SessionStore`], [`ProviderRouter`],
/// active `config.toml` path, and late-attached [`SessionEngine`] + native drivers.
pub(crate) struct AppHostRuntime {
    storage: StoreHostAdapter,
    config_file: PathBuf,
    router: Arc<ProviderRouter>,
    default_agent: AgentSpec,
    categories: Arc<CategoryRegistry>,
    tokio_handle: tokio::runtime::Handle,
    engine: OnceLock<Weak<SessionEngine>>,
    sidecar_environment: OnceLock<Arc<BundleSidecarEnvironment>>,
    #[cfg(unix)]
    governor: crate::native_v3::governor::Control,
    /// Runtime generations already started by the installed bundle tier.
    #[cfg(unix)]
    native_generations: std::sync::RwLock<
        std::collections::BTreeMap<String, (String, Weak<hya_tool_loader::LoadedV3>)>,
    >,
    /// Drivers of the loaded bundles, by `<bundle-id>:<name>`.
    drivers: std::sync::RwLock<std::collections::BTreeMap<String, Arc<dyn NativeDriver>>>,
    /// Bundle-declared hook points (`<bundle-id>:<point>`) of the loaded bundles.
    declared_hooks: std::sync::RwLock<BTreeSet<String>>,
    /// Sidecars kept across the fenced turns of each session.
    pub(crate) fenced_sidecars: Arc<FencedSidecars>,
}

impl AppHostRuntime {
    /// Construct a host runtime for native bundles before [`SessionEngine`] is built.
    pub(crate) fn new(
        store: SessionStore,
        owner_run_id: OwnerRunId,
        config_file: PathBuf,
        router: Arc<ProviderRouter>,
        default_agent: AgentSpec,
        categories: Arc<CategoryRegistry>,
    ) -> Self {
        Self {
            storage: StoreHostAdapter::new(store, owner_run_id),
            config_file,
            router,
            default_agent,
            categories,
            tokio_handle: tokio::runtime::Handle::current(),
            engine: OnceLock::new(),
            sidecar_environment: OnceLock::new(),
            #[cfg(unix)]
            native_generations: Default::default(),
            #[cfg(unix)]
            governor: crate::native_v3::governor::Control::new(Default::default(), false),
            drivers: std::sync::RwLock::new(std::collections::BTreeMap::new()),
            declared_hooks: std::sync::RwLock::new(BTreeSet::new()),
            fenced_sidecars: Arc::default(),
        }
    }

    #[cfg(unix)]
    pub(crate) fn with_governor(
        mut self,
        policy: hya_engine::StreamGovernorPolicy,
        override_: bool,
    ) -> Self {
        self.governor = crate::native_v3::governor::Control::new(policy, override_);
        self
    }

    #[cfg(unix)]
    pub(crate) fn governor(&self) -> &crate::native_v3::governor::Control {
        &self.governor
    }

    async fn close_archived_sidecars(&self, appended: &[Envelope]) {
        for envelope in appended {
            if let Event::SessionArchived { session, .. } = &envelope.event {
                self.fenced_sidecars.close_session(*session).await;
            }
        }
    }

    #[cfg(unix)]
    pub(crate) fn declare_native_v3_hook_points(&self, points: &[String]) {
        self.declared_hooks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(points.iter().cloned());
    }

    fn is_declared_hook(&self, point: &str) -> bool {
        self.declared_hooks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(point)
    }

    /// The chain that answers the declared point `point` for `session`.
    async fn declared_hook_chain(
        &self,
        session: Option<SessionId>,
        point: &str,
    ) -> Result<HookChain, HostError> {
        self.on_host(async move {
            let engine = self.engine()?;
            let (workdir, agent) = self.resolve_session_scope(session).await?;
            let binding = match session {
                Some(session) => engine.bind_session_runtime(session, &workdir).await,
                None => engine.bind_root_runtime(&workdir).await,
            }
            .map_err(map_core_error)?;
            let hooks = declared_hook_chain(&engine, &binding, &agent, point);
            if !hooks.declares(point) && !self.is_declared_hook(point) {
                return Err(HostError::InvalidInput(format!(
                    "no loaded bundle declares hook point `{point}`"
                )));
            }
            Ok(hooks)
        })
        .await
    }

    /// Poll `future` (and drop it on cancellation) with the host's Tokio runtime
    /// context entered, so ABI v2 native bundle tasks running on a `cdylib`'s
    /// internal Tokio pool can safely invoke host `sqlx`/engine futures.
    /// Keep the host-owned observer runtime for callbacks so spawned engine work
    /// detects its own FIFO and can make progress without waiting for it.
    fn on_host<F: std::future::Future>(&self, future: F) -> HostContextFuture<F> {
        let handle = if self
            .engine
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|engine| engine.in_event_observer_context())
        {
            tokio::runtime::Handle::current()
        } else {
            self.tokio_handle.clone()
        };
        HostContextFuture {
            handle,
            future: std::mem::ManuallyDrop::new(future),
        }
    }

    fn pin_service_projection(&self, session: SessionId) -> Option<hya_store::ProjectionPinGuard> {
        self.engine()
            .ok()
            .filter(|engine| engine.has_active_service_work(session))
            .map(|engine| engine.store().pin_projection(session))
    }

    #[cfg(unix)]
    pub(crate) fn subscribe_native_events(
        &self,
        interest: Arc<dyn Fn(&Envelope) -> bool + Send + Sync>,
    ) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.engine()?.bus().subscribe_filtered(interest))
    }

    /// Attach the constructed [`SessionEngine`] via a weak reference (avoiding
    /// an `Arc` cycle while enabling turn execution, hooks, catalog, and bus).
    pub(crate) fn attach_engine(&self, engine: &Arc<SessionEngine>) {
        let _ = self.engine.set(Arc::downgrade(engine));
    }

    /// Attach the sidecar environment used when spawning bundle-owned agents.
    pub(crate) fn attach_sidecar_environment(&self, sidecar: Arc<BundleSidecarEnvironment>) {
        let _ = self.sidecar_environment.set(sidecar);
    }

    #[cfg(unix)]
    pub(crate) fn register_native_generation(
        &self,
        bundle: &hya_bundle::Bundle,
        generation: &Arc<hya_tool_loader::LoadedV3>,
    ) {
        self.native_generations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                bundle.identity().id.clone(),
                (bundle.digest().to_owned(), Arc::downgrade(generation)),
            );
    }

    #[cfg(unix)]
    pub(crate) fn native_generation(
        &self,
        bundle: &hya_bundle::Bundle,
    ) -> Option<Arc<hya_tool_loader::LoadedV3>> {
        let generations = self
            .native_generations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (digest, generation) = generations.get(&bundle.identity().id)?;
        if digest != bundle.digest() {
            return None;
        }
        generation.upgrade()
    }

    /// Register the drivers `bundle_id` exports as `<bundle-id>:<name>`.
    pub(crate) fn register_drivers(&self, bundle_id: &str, drivers: Vec<Arc<dyn NativeDriver>>) {
        let mut registered = self
            .drivers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for driver in drivers {
            registered.insert(format!("{bundle_id}:{}", driver.name()), driver);
        }
    }

    /// The driver registered as `name` (`<bundle-id>:<name>`).
    pub(crate) fn driver(&self, name: &str) -> Option<Arc<dyn NativeDriver>> {
        self.drivers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    pub(crate) fn engine(&self) -> Result<Arc<SessionEngine>, HostError> {
        self.engine
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| HostError::Unavailable("session engine is not attached".into()))
    }

    async fn bind_or_active(
        &self,
        engine: &SessionEngine,
        session: SessionId,
        workdir: &Path,
    ) -> Result<TurnBinding, HostError> {
        if let Some(pinned) = engine.active_turn_binding(session) {
            return Ok(pinned);
        }
        engine
            .bind_session_runtime(session, workdir)
            .await
            .map_err(map_core_error)
    }

    async fn run_turn_inner(
        &self,
        request: TurnStartRequest,
        admission: Option<Arc<dyn TurnAdmission>>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        // Bundles call from their own runtime; the turn runs on the host's.
        self.on_host(async move {
            if cancel.is_cancelled() {
                return Err(HostError::Cancelled);
            }
            let engine = self.engine()?;
            let session = request.session;
            let meta = self.session_metadata(session).await?;
            let workdir = meta
                .as_ref()
                .and_then(|m| m.workdir.as_deref())
                .filter(|w| !w.is_empty())
                .map_or_else(|| self.default_agent.workdir.clone(), PathBuf::from);
            let agent_name = request
                .agent
                .or_else(|| meta.as_ref().and_then(|m| m.agent.clone()))
                .unwrap_or_else(|| self.default_agent.name.clone());
            let (binding, spec, resolved) = match request.actor_claim {
                // A fenced turn runs as a child of its parent's binding.
                Some(_) => {
                    let parent = meta.as_ref().and_then(|m| m.parent).ok_or_else(|| {
                        HostError::InvalidInput(format!(
                            "fenced turn on `{session}`, which has no parent session"
                        ))
                    })?;
                    let parent_binding = self.bind_or_active(&engine, parent, &workdir).await?;
                    let (mut spec, roster, resources) = self.resolve_managed_member_runtime(
                        &engine,
                        &parent_binding,
                        &workdir,
                        None,
                        &agent_name,
                        request.route.as_ref(),
                    )?;
                    if let Some(system) = request.system_override {
                        spec.system_prompt = system;
                    }
                    if let Some(model) = request.model {
                        spec.model = model;
                    }
                    (parent_binding, spec, Some((roster, resources)))
                }
                None => {
                    let binding = engine
                        .bind_session_runtime(session, &workdir)
                        .await
                        .map_err(map_core_error)?;
                    let model = request
                        .model
                        .or_else(|| meta.as_ref().and_then(|m| m.model.clone()))
                        .unwrap_or_else(|| self.default_agent.model.clone());
                    let spec = AgentSpec {
                        name: agent_name.clone(),
                        model,
                        system_prompt: request
                            .system_override
                            .unwrap_or_else(|| self.default_agent.system_prompt.clone()),
                        workdir,
                        reasoning: self.default_agent.reasoning,
                    };
                    (binding, spec, None)
                }
            };
            let fenced = request.actor_claim.is_some();
            let active = || HostError::Conflict(format!("session `{session}` has an active turn"));
            let has_admission = admission.is_some();
            // A fenced turn answers the prompt admitted here however it ends;
            // an unfenced one (a lead wake) answers the prompt admitted under
            // its turn lease (or appended by its caller when `admission` is `None`).
            let (lease, admitted_prompt) = match request.prompt {
                Some(prompt) => {
                    let admitted = engine
                        .admit_turn(session, request.start, &cancel, async {
                            engine
                                .admit_user_prompt_with_binding(
                                    request.actor_claim.as_ref(),
                                    session,
                                    prompt,
                                    &binding,
                                    agent_name.as_str(),
                                )
                                .await
                                .map(Some)
                        })
                        .await
                        .map_err(|error| match error {
                            CoreError::TurnAlreadyActive { .. } => active(),
                            other => map_turn_error(other),
                        })?;
                    let (lease, prompt) = admitted.ok_or(HostError::Cancelled)?.into_parts();
                    (Some(lease), fenced.then_some(prompt))
                }
                None => {
                    let lease = match request.start {
                        TurnStart::Always => None,
                        TurnStart::IfIdle => match engine.try_begin_turn(session) {
                            Ok(lease) => Some(lease),
                            // Draining: queue the turn so the drain ends it and
                            // answers the wake prompt.
                            Err(CoreError::Cancelled) if !fenced => None,
                            Err(CoreError::Cancelled) => return Err(HostError::Cancelled),
                            Err(_) => return Err(active()),
                        },
                    };
                    let admitted_prompt = if fenced || has_admission {
                        None
                    } else {
                        engine
                            .read_projection_shared(session)
                            .await
                            .map_err(map_core_error)?
                            .session
                            .messages
                            .last()
                            .filter(|message| message.role == hya_proto::Role::User)
                            .map(|message| message.id)
                    };
                    (lease, admitted_prompt)
                }
            };
            let admission_error: Arc<std::sync::Mutex<Option<HostError>>> = Arc::default();
            let driven_admission = admission.map(|admission| {
                let slot = Arc::clone(&admission_error);
                let callback: DrivenTurnAdmission = Box::new(move || {
                    Box::pin(async move {
                        match admission.admit().await {
                            Ok(prompt) => Ok(prompt),
                            Err(error) => {
                                let message = error.to_string();
                                *slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(error);
                                Err(CoreError::Invalid(message))
                            }
                        }
                    })
                });
                callback
            });
            let route = request.route.as_ref().map(explicit_route_from_resolved);
            let end = match engine
                .run_driven_turn_with_admission(
                    session,
                    DrivenTurn {
                        agent: spec,
                        binding,
                        resolved,
                        claim: request.actor_claim,
                        guidance: request.guidance.map(Arc::from),
                        route: route.clone(),
                        lease,
                        admitted_prompt,
                    },
                    &self.fenced_sidecars,
                    driven_admission,
                    cancel,
                )
                .await
            {
                Ok(end) => end,
                Err(error) => {
                    if let Some(host_error) = admission_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        return Err(host_error);
                    }
                    return Err(map_turn_error(error));
                }
            };
            match end {
                DrivenTurnEnd::Skipped => {
                    return Ok(TurnOutcome {
                        session,
                        message_id: None,
                        finish_reason: None,
                        output_text: String::new(),
                        error: None,
                        route_outcomes: Vec::new(),
                    });
                }
                DrivenTurnEnd::SidecarLost => {
                    return Err(HostError::Unavailable(
                        hya_tool::host_runtime::SIDECAR_LOST.into(),
                    ));
                }
                DrivenTurnEnd::SidecarLostStopFailed(stop_error) => {
                    return Err(HostError::Unavailable(format!(
                        "{}; sidecar did not stop: {stop_error}",
                        hya_tool::host_runtime::SIDECAR_LOST
                    )));
                }
                DrivenTurnEnd::Finished(_) => {}
            }
            let projection = engine
                .read_projection_shared(session)
                .await
                .map_err(map_core_error)?;
            let mut outcome = extract_turn_outcome(session, &projection);
            outcome.route_outcomes = route
                .as_ref()
                .map_or_else(Vec::new, ExplicitTurnRoute::outcomes);
            Ok(outcome)
        })
        .await
    }

    async fn session_workdir_strict(&self, session: SessionId) -> Result<PathBuf, HostError> {
        let projection = self.read_projection(session).await?;
        match (projection.session.id, projection.session.workdir.as_deref()) {
            (Some(_), Some(workdir)) => Ok(PathBuf::from(workdir)),
            _ => Err(HostError::NotFound(format!(
                "Session `{session}` was not found"
            ))),
        }
    }

    /// The spec, roster, and resource policy of `agent` under `binding`, as a
    /// child of the binding's session runs it.
    fn resolve_managed_member_runtime(
        &self,
        engine: &SessionEngine,
        binding: &TurnBinding,
        workdir: &Path,
        caller: Option<&AgentName>,
        agent: &AgentName,
        route: Option<&ResolvedModelRoute>,
    ) -> Result<(AgentSpec, Arc<[AgentDef]>, hya_engine::AgentResourcePolicy), HostError> {
        let definition = match caller {
            Some(caller) => binding
                .resolve_agent_run(caller.as_str(), agent.as_str())
                .map_err(|error| HostError::PermissionDenied(error.to_string()))?,
            None => binding.resolve_agent(agent.as_str()).ok_or_else(|| {
                HostError::PermissionDenied(format!("unknown agent `{}`", agent.as_str()))
            })?,
        };
        let mut base = self.default_agent.clone();
        base.workdir = workdir.to_path_buf();
        let mut spec = engine
            .agent_spec_for_binding(binding, &base, definition.stable_id)
            .map_err(map_core_error)?;
        let providers = engine.provider_snapshot();
        let is_servable = |model: &ModelRef| providers.router().resolve(model).is_some();
        spec = apply_agent_model_preference(
            spec,
            &definition,
            binding.agent_model_preference(definition.stable_id),
            &is_servable,
        );
        if let Some(model) =
            resolve_configured_agent_model(&definition.model_policy, &self.categories, &is_servable)
        {
            // An inherited effort belongs to the replaced model.
            if model != spec.model && definition.model_policy.reasoning.is_none() {
                spec.reasoning = None;
            }
            spec.model = model;
        }
        if let Some(selected) = route.and_then(ResolvedModelRoute::selected) {
            spec.model = selected.model.clone();
            spec.reasoning = ReasoningEffort::parse(&selected.reasoning);
        }
        let roster = engine
            .agent_roster_for_binding(binding, definition.stable_id)
            .map_err(map_core_error)?;
        let resources = engine
            .agent_resource_policy_for_binding(binding, definition.stable_id)
            .map_err(map_core_error)?;
        // The agent's sidecar must resolve before it runs.
        if let Some(env) = self.sidecar_environment.get() {
            env.factory_for(binding, definition.stable_id)
                .map_err(map_core_error)?;
        }
        Ok((spec, roster, resources))
    }

    async fn resolve_session_scope(
        &self,
        session: Option<SessionId>,
    ) -> Result<(PathBuf, String), HostError> {
        if let Some(session_id) = session {
            let projection = self.read_projection(session_id).await?;
            let workdir = projection
                .session
                .workdir
                .as_deref()
                .filter(|w| !w.is_empty())
                .map_or_else(|| self.default_agent.workdir.clone(), PathBuf::from);
            let agent = projection.session.agent.as_ref().map_or_else(
                || self.default_agent.name.as_str().to_string(),
                |a| a.as_str().to_string(),
            );
            return Ok((workdir, agent));
        }
        Ok((
            self.default_agent.workdir.clone(),
            self.default_agent.name.as_str().to_string(),
        ))
    }

    async fn bind_for_workdir(&self, workdir: &Path) -> Result<TurnBinding, HostError> {
        self.on_host(async move {
            self.engine()?
                .bind_root_runtime(workdir)
                .await
                .map_err(map_core_error)
        })
        .await
    }
}

struct HostContextFuture<F> {
    handle: tokio::runtime::Handle,
    future: std::mem::ManuallyDrop<F>,
}

impl<F: std::future::Future> std::future::Future for HostContextFuture<F> {
    type Output = F::Output;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // SAFETY: `future` is never moved after pinning and is dropped in-place inside `Drop`.
        let this = unsafe { self.get_unchecked_mut() };
        let _guard = this.handle.enter();
        // SAFETY: `this.future` is structurally pinned while `HostContextFuture` is pinned.
        let pinned = unsafe { std::pin::Pin::new_unchecked(&mut *this.future) };
        pinned.poll(cx)
    }
}

impl<F> Drop for HostContextFuture<F> {
    fn drop(&mut self) {
        let _guard = self.handle.enter();
        // SAFETY: `future` is only dropped here once.
        unsafe { std::mem::ManuallyDrop::drop(&mut self.future) };
    }
}

fn map_core_error(error: CoreError) -> HostError {
    match error {
        CoreError::Cancelled => HostError::Cancelled,
        CoreError::Invalid(msg) => HostError::InvalidInput(msg),
        CoreError::Store(err) => HostError::Storage(err.to_string()),
        CoreError::TurnAlreadyActive { .. } => HostError::Unavailable(error.to_string()),
        CoreError::Tool(error) if matches!(&*error, hya_tool::ToolError::Overloaded(_)) => {
            HostError::Unavailable(error.to_string())
        }
        other => HostError::Internal(other.to_string()),
    }
}

/// [`map_core_error`] for `run_turn`, which reports a superseded fence as
/// [`HostError::StaleClaim`].
fn map_turn_error(error: CoreError) -> HostError {
    match error {
        CoreError::Store(hya_store::StoreError::StaleBundleClaim { .. }) => {
            HostError::StaleClaim(error.to_string())
        }
        other => map_core_error(other),
    }
}

fn explicit_route_from_resolved(route: &ResolvedModelRoute) -> ExplicitTurnRoute {
    let candidates = route
        .candidates
        .iter()
        .map(|candidate| ExplicitModelRouteCandidate {
            model: candidate.model.clone(),
            reasoning: ReasoningEffort::parse(&candidate.reasoning).unwrap_or(ReasoningEffort::Off),
        })
        .collect();
    ExplicitTurnRoute::new(ExplicitModelRoute {
        candidates,
        selected_index: route.selected_index,
    })
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The entries that may answer the declared point `point`: the process-wide
/// chain, user-global plugins, agent-less bundles, the bound agent's hooks,
/// then the declaring bundle's own hooks. When the bound agent belongs to the
/// declaring bundle, the main agent's hooks stand in for its own.
fn declared_hook_chain(
    engine: &SessionEngine,
    binding: &TurnBinding,
    stable_agent_id: &str,
    point: &str,
) -> HookChain {
    let owner = point.split_once(':').map(|(bundle, _)| bundle);
    let active_is_owner = binding
        .resolve_agent(stable_agent_id)
        .is_some_and(|agent| agent.origin.bundle_id() == owner);
    let selected = binding.bundle_hooks_for_agent(if active_is_owner {
        hya_engine::MAIN_AGENT_ID
    } else {
        stable_agent_id
    });
    let agentless = binding
        .bundle_catalog()
        .bundles()
        .iter()
        .filter(|bundle| bundle.agents().is_empty() && Some(bundle.identity().id.as_str()) != owner)
        .flat_map(|bundle| {
            binding
                .bundle_hook_entries(&bundle.identity().id)
                .iter()
                .cloned()
        })
        .collect::<Vec<_>>();
    let mut entries = engine.process_hooks().entries().to_vec();
    for entry in binding
        .global_plugin_hooks()
        .into_iter()
        .chain(agentless)
        .chain(selected)
        .chain(
            owner
                .into_iter()
                .flat_map(|owner| binding.bundle_hook_entries(owner).iter().cloned()),
        )
    {
        if !entries
            .iter()
            .any(|existing| Arc::ptr_eq(existing.hook(), entry.hook()))
        {
            entries.push(entry);
        }
    }
    HookChain::new(entries)
}

fn extract_turn_outcome(session: SessionId, projection: &Projection) -> TurnOutcome {
    let last_assistant = projection
        .session
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant);
    match last_assistant {
        Some(message) => {
            let mut output_text = String::new();
            for part in &message.parts {
                if let PartProjection::Text { text, .. } = part {
                    output_text.push_str(text);
                }
            }
            TurnOutcome {
                session,
                message_id: Some(message.id),
                finish_reason: message.finish,
                output_text,
                error: None,
                route_outcomes: Vec::new(),
            }
        }
        None => TurnOutcome {
            session,
            message_id: None,
            finish_reason: None,
            output_text: String::new(),
            error: None,
            route_outcomes: Vec::new(),
        },
    }
}

async fn reserve_model_call(
    engine: Option<&SessionEngine>,
    cancel: &CancellationToken,
) -> Result<Option<impl Drop + Send + use<>>, HostError> {
    match engine {
        Some(engine) => engine
            .admit_unbound_stream(cancel)
            .await
            .map(Some)
            .map_err(HostError::from),
        None => Ok(None),
    }
}

async fn complete_with_router(
    engine: Option<&SessionEngine>,
    router: &ProviderRouter,
    default_model: &ModelRef,
    request: ModelCallRequest,
    cancel: CancellationToken,
) -> Result<ModelCallResponse, HostError> {
    if cancel.is_cancelled() {
        return Err(HostError::Cancelled);
    }
    let _permit = reserve_model_call(engine, &cancel).await?;
    let model = request.model.unwrap_or_else(|| default_model.clone());
    let completion = CompletionRequest {
        model: model.clone(),
        system: request.system,
        messages: request.messages,
        tools: request.tools,
        temperature: request.temperature,
        max_output_tokens: request.max_tokens,
        reasoning: request
            .reasoning_effort
            .as_deref()
            .and_then(ReasoningEffort::parse),
        headers: Default::default(),
    };
    let mut stream = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(HostError::Cancelled),
        res = router.stream(completion, SessionId::new(), MessageId::new()) => {
            res.map_err(|error| HostError::Unavailable(error.to_string()))?
        }
    };
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    let mut finish_reason = FinishReason::Stop;
    let mut usage: Option<TokenUsage> = None;
    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(HostError::Cancelled),
            item = stream.next() => item,
        };
        let Some(item) = next else {
            break;
        };
        match item.map_err(|error| HostError::Unavailable(error.to_string()))? {
            Event::TextDelta { delta, .. } => text.push_str(&delta),
            Event::ReasoningDelta { delta, .. } => reasoning.push_str(&delta),
            Event::ToolCallRequested {
                call, name, input, ..
            } => tool_calls.push(ModelToolCall {
                id: call,
                name,
                arguments: input,
            }),
            Event::UsageRecorded { tokens, .. } => usage = Some(tokens),
            Event::MessageFinished { finish, tokens, .. } => {
                finish_reason = finish;
                if let Some(t) = tokens {
                    usage = Some(t);
                }
            }
            _ => {}
        }
    }
    Ok(ModelCallResponse {
        model,
        text,
        reasoning: (!reasoning.is_empty()).then_some(reasoning),
        tool_calls,
        finish_reason,
        usage,
    })
}

async fn stream_with_router(
    engine: Option<&SessionEngine>,
    router: &ProviderRouter,
    default_model: &ModelRef,
    request: ModelCallRequest,
    cancel: CancellationToken,
) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
    if cancel.is_cancelled() {
        return Err(HostError::Cancelled);
    }
    let permit = reserve_model_call(engine, &cancel).await?;
    let model = request.model.unwrap_or_else(|| default_model.clone());
    let completion = CompletionRequest {
        model,
        system: request.system,
        messages: request.messages,
        tools: request.tools,
        temperature: request.temperature,
        max_output_tokens: request.max_tokens,
        reasoning: request
            .reasoning_effort
            .as_deref()
            .and_then(ReasoningEffort::parse),
        headers: Default::default(),
    };
    let mut stream = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(HostError::Cancelled),
        res = router.stream(completion, SessionId::new(), MessageId::new()) => {
            res.map_err(|error| HostError::Unavailable(error.to_string()))?
        }
    };
    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(async move {
        let pump = async {
            while let Some(item) = stream.next().await {
                match item {
                    Ok(Event::TextDelta { delta, .. }) => {
                        if tx
                            .send(Ok(ModelStreamChunk::TextDelta(delta)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(Event::ReasoningDelta { delta, .. }) => {
                        if tx
                            .send(Ok(ModelStreamChunk::ReasoningDelta(delta)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(Event::ToolCallRequested {
                        call, name, input, ..
                    }) => {
                        if tx
                            .send(Ok(ModelStreamChunk::ToolCall(ModelToolCall {
                                id: call,
                                name,
                                arguments: input,
                            })))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(Event::UsageRecorded { tokens, .. }) => {
                        if tx.send(Ok(ModelStreamChunk::Usage(tokens))).await.is_err() {
                            break;
                        }
                    }
                    Ok(Event::MessageFinished { finish, tokens, .. }) => {
                        if let Some(tokens) = tokens
                            && tx.send(Ok(ModelStreamChunk::Usage(tokens))).await.is_err()
                        {
                            break;
                        }
                        let _ = tx.send(Ok(ModelStreamChunk::Finished(finish))).await;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let _ = tx
                            .send(Err(HostError::Unavailable(error.to_string())))
                            .await;
                        break;
                    }
                }
            }
        };
        let cancelled = tokio::select! {
            biased;
            () = tx.closed() => false,
            () = cancel.cancelled() => true,
            () = pump => false,
        };
        drop(stream);
        drop(permit);
        if cancelled {
            let _ = tx.send(Err(HostError::Cancelled)).await;
        }
    });
    Ok(rx)
}

#[async_trait]
impl HostSessionStore for AppHostRuntime {
    async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
        self.on_host(async move { self.storage.session_exists(session).await })
            .await
    }

    async fn read_events(
        &self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        self.on_host(async move { self.storage.read_events(session, after_seq, limit).await })
            .await
    }

    async fn append_events(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        self.on_host(async move {
            let _pin = self.pin_service_projection(session);
            let appended = self.storage.append_events(session, claim, events).await?;
            if let Ok(engine) = self.engine() {
                engine.publish_envelopes(appended.clone());
            }
            self.close_archived_sidecars(&appended).await;
            Ok(appended)
        })
        .await
    }

    async fn append_extension_event(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        let event = Event::Extension {
            session,
            bundle: bundle.to_string(),
            kind: kind.to_string(),
            payload,
        };
        let mut appended = self.append_events(session, claim, vec![event]).await?;
        appended.pop().ok_or_else(|| {
            HostError::Internal("append_extension_event produced no envelope".into())
        })
    }

    fn stage_extension_event(
        &self,
        during: SessionId,
        target: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        on_commit: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), HostError> {
        self.engine()?
            .stage_extension_event(during, target, bundle, kind, payload, on_commit)
    }

    async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        self.on_host(async move {
            let _pin = self.pin_service_projection(session);
            self.storage.read_projection(session).await
        })
        .await
    }

    async fn read_extension_state(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        let bundle = bundle.to_owned();
        self.on_host(async move {
            let _pin = self.pin_service_projection(session);
            self.storage.read_extension_state(session, &bundle).await
        })
        .await
    }

    async fn session_metadata(
        &self,
        session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        self.on_host(async move { self.storage.session_metadata(session).await })
            .await
    }

    async fn project_changes(
        &self,
        project: ProjectId,
        since_ms: i64,
        limit: usize,
        exclude: Option<SessionId>,
    ) -> Result<ProjectChanges, HostError> {
        self.on_host(async move {
            self.storage
                .project_changes(project, since_ms, limit, exclude)
                .await
        })
        .await
    }

    async fn list_sessions(
        &self,
        _filter: SessionListFilter,
    ) -> Result<Vec<SessionSummaryMeta>, HostError> {
        Err(HostError::Unavailable(
            "list_sessions not implemented on AppHostRuntime".into(),
        ))
    }

    fn runtime_owner_id(&self) -> Option<OwnerRunId> {
        Some(self.storage.runtime_owner())
    }

    async fn append_batch(&self, batch: AppendBatch) -> Result<AppendedBatch, HostError> {
        self.on_host(async move {
            let fences: Vec<ActorClaim> = batch.release.iter().filter_map(lease_fence).collect();
            let appended = self.storage.append_batch(batch).await?;
            if let Ok(engine) = self.engine() {
                engine.publish_envelopes(appended.envelopes.clone());
            }
            self.close_archived_sidecars(&appended.envelopes).await;
            // A released session fence ends the sidecar its fenced turns kept.
            for fence in &fences {
                self.fenced_sidecars.release(fence).await;
            }
            Ok(appended)
        })
        .await
    }

    async fn find_sessions_with_extension(
        &self,
        bundle: &str,
        kind: &str,
    ) -> Result<Vec<SessionId>, HostError> {
        let bundle = bundle.to_owned();
        let kind = kind.to_owned();
        self.on_host(async move {
            self.storage
                .find_sessions_with_extension(&bundle, &kind)
                .await
        })
        .await
    }

    async fn allowed_workspace_roots(&self) -> Result<Vec<PathBuf>, HostError> {
        self.on_host(async move { self.storage.allowed_workspace_roots().await })
            .await
    }
}

/// The session fence `lease` holds, when it is a claim on a session id in
/// [`hya_proto::SESSION_FENCE_CLAIMS`].
fn lease_fence(lease: &BundleClaimLease) -> Option<ActorClaim> {
    if lease.bundle != hya_proto::SESSION_FENCE_CLAIMS {
        return None;
    }
    Some(ActorClaim {
        actor_id: lease.resource_key.parse().ok()?,
        epoch: hya_proto::ActorEpoch::from_storage(lease.epoch),
        owner_run_id: serde_json::from_value(Value::String(lease.owner_id.clone())).ok()?,
    })
}

#[async_trait]
impl HostBundleStorage for AppHostRuntime {
    fn get_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<Option<Value>, HostError> {
        Ok(self.engine()?.get_transient_state(bundle, session, key))
    }

    fn set_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
        value: Option<Value>,
    ) -> Result<(), HostError> {
        self.engine()?
            .set_transient_state(bundle, session, key, value);
        Ok(())
    }

    fn subscribe_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<watch::Receiver<Option<Value>>, HostError> {
        Ok(self
            .engine()?
            .subscribe_transient_state(bundle, session, key))
    }

    async fn get_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        let bundle = bundle.to_owned();
        let scope = scope.to_owned();
        let key = key.to_owned();
        self.on_host(async move { self.storage.get_state(&bundle, &scope, &key).await })
            .await
    }

    async fn put_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: Value,
        expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        let bundle = bundle.to_owned();
        let scope = scope.to_owned();
        let key = key.to_owned();
        self.on_host(async move {
            self.storage
                .put_state(&bundle, &scope, &key, value, expected_version)
                .await
        })
        .await
    }

    async fn delete_state(&self, bundle: &str, scope: &str, key: &str) -> Result<bool, HostError> {
        let bundle = bundle.to_owned();
        let scope = scope.to_owned();
        let key = key.to_owned();
        self.on_host(async move { self.storage.delete_state(&bundle, &scope, &key).await })
            .await
    }

    async fn list_state(
        &self,
        bundle: &str,
        scope: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<BundleStateEntry>, HostError> {
        let bundle = bundle.to_owned();
        let scope = scope.to_owned();
        let prefix = prefix.map(str::to_owned);
        self.on_host(async move {
            self.storage
                .list_state(&bundle, &scope, prefix.as_deref())
                .await
        })
        .await
    }

    async fn acquire_claim(
        &self,
        request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        self.on_host(async move { self.storage.acquire_claim(request).await })
            .await
    }

    async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        let lease = lease.clone();
        self.on_host(async move { self.storage.renew_claim(&lease, ttl_millis).await })
            .await
    }

    async fn release_claim(&self, lease: &BundleClaimLease) -> Result<(), HostError> {
        let lease = lease.clone();
        self.on_host(async move {
            self.storage.release_claim(&lease).await?;
            // A released session fence ends the sidecar its fenced turns kept.
            if let Some(fence) = lease_fence(&lease) {
                self.fenced_sidecars.release(&fence).await;
            }
            Ok(())
        })
        .await
    }

    async fn read_claim(
        &self,
        bundle: &str,
        resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        let bundle = bundle.to_owned();
        let resource_key = resource_key.to_owned();
        self.on_host(async move { self.storage.read_claim(&bundle, &resource_key).await })
            .await
    }

    async fn list_claims(&self, bundle: &str) -> Result<Vec<BundleClaimLease>, HostError> {
        let bundle = bundle.to_owned();
        self.on_host(async move { self.storage.list_claims(&bundle).await })
            .await
    }
}

#[async_trait]
impl HostTurnRunner for AppHostRuntime {
    async fn spawn_session(&self, request: TurnSpawnRequest) -> Result<SessionId, HostError> {
        self.on_host(async move {
            let engine = self.engine()?;
            let parent_meta = match request.parent {
                Some(parent) => self.session_metadata(parent).await.ok().flatten(),
                None => None,
            };
            let workdir = request
                .workdir
                .or_else(|| {
                    parent_meta
                        .as_ref()
                        .and_then(|meta| meta.workdir.as_ref())
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| self.default_agent.workdir.clone());
            let model = request
                .model
                .or_else(|| parent_meta.as_ref().and_then(|meta| meta.model.clone()))
                .unwrap_or_else(|| self.default_agent.model.clone());
            engine
                .create(CreateSession {
                    parent: request.parent,
                    agent: request.agent,
                    model,
                    workdir: workdir.to_string_lossy().into_owned(),
                    project: None,
                    kind: SessionKind::Project,
                })
                .await
                .map_err(map_core_error)
        })
        .await
    }

    async fn list_child_sessions(&self, parent: SessionId) -> Result<Vec<SessionId>, HostError> {
        self.on_host(async move { self.storage.list_child_sessions(parent).await })
            .await
    }

    async fn run_turn(
        &self,
        request: TurnStartRequest,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        self.run_turn_inner(request, None, cancel).await
    }

    async fn run_turn_with_admission(
        &self,
        request: TurnStartRequest,
        admission: Arc<dyn TurnAdmission>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        self.run_turn_inner(request, Some(admission), cancel).await
    }

    async fn stop_fenced_sidecar(&self, claim: ActorClaim) -> Result<(), HostError> {
        self.on_host(async move {
            self.fenced_sidecars
                .release_checked(&claim)
                .await
                .map_err(map_core_error)
        })
        .await
    }

    async fn spawn_session_and_run(
        &self,
        request: TurnSpawnRequest,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        self.on_host(async move {
            if cancel.is_cancelled() {
                return Err(HostError::Cancelled);
            }
            let engine = self.engine()?;
            let parent_meta = match request.parent {
                Some(parent) => self.session_metadata(parent).await.ok().flatten(),
                None => None,
            };
            let workdir = request
                .workdir
                .or_else(|| {
                    parent_meta
                        .as_ref()
                        .and_then(|meta| meta.workdir.as_ref())
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| self.default_agent.workdir.clone());
            let model = request
                .model
                .or_else(|| parent_meta.as_ref().and_then(|meta| meta.model.clone()))
                .unwrap_or_else(|| self.default_agent.model.clone());
            let bind_target = request.parent;
            let child = engine
                .create(CreateSession {
                    parent: request.parent,
                    agent: request.agent.clone(),
                    model: model.clone(),
                    workdir: workdir.to_string_lossy().into_owned(),
                    project: None,
                    kind: SessionKind::Project,
                })
                .await
                .map_err(map_core_error)?;
            let binding = engine
                .bind_session_runtime(bind_target.unwrap_or(child), &workdir)
                .await
                .map_err(map_core_error)?;
            engine
                .capture_session_bundle_hooks(child, &binding, request.agent.as_str())
                .await;
            engine
                .admit_user_prompt_with_binding(
                    None,
                    child,
                    request.prompt,
                    &binding,
                    request.agent.as_str(),
                )
                .await
                .map_err(map_core_error)?;
            let spec = AgentSpec {
                name: request.agent,
                model,
                system_prompt: self.default_agent.system_prompt.clone(),
                workdir,
                reasoning: self.default_agent.reasoning,
            };
            engine
                .run_bound_turn(child, &spec, binding, cancel, None)
                .await
                .map_err(map_core_error)?;
            let projection = engine
                .read_projection_shared(child)
                .await
                .map_err(map_core_error)?;
            Ok(extract_turn_outcome(child, &projection))
        })
        .await
    }

    async fn steer_turn(&self, _session: SessionId, _message: String) -> Result<(), HostError> {
        Err(HostError::Unavailable(
            "steer_turn not wired on AppHostRuntime".into(),
        ))
    }

    async fn cancel_turn(
        &self,
        session: SessionId,
        reason: Option<String>,
    ) -> Result<bool, HostError> {
        self.on_host(async move {
            self.engine()?
                .host_runtime()
                .turn_runner()
                .cancel_turn(session, reason)
                .await
        })
        .await
    }

    async fn turn_status(&self, session: SessionId) -> Result<TurnStatus, HostError> {
        self.on_host(async move {
            self.engine()?
                .host_runtime()
                .turn_runner()
                .turn_status(session)
                .await
        })
        .await
    }

    async fn user_text(&self, session: SessionId, text: String) -> Result<String, HostError> {
        self.on_host(async move {
            self.engine()?
                .user_text_for(session, text)
                .await
                .map_err(map_core_error)
        })
        .await
    }

    fn drain_cause(&self) -> Option<hya_proto::FinishCause> {
        self.engine().ok()?.drain_cause()
    }
}

#[async_trait]
impl HostModelCaller for AppHostRuntime {
    async fn complete(
        &self,
        request: ModelCallRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError> {
        self.on_host(async move {
            let engine = self.engine().ok();
            let router = engine
                .as_ref()
                .map(|engine| engine.provider_snapshot().router().clone())
                .unwrap_or_else(|| (*self.router).clone());
            complete_with_router(
                engine.as_deref(),
                &router,
                &self.default_agent.model,
                request,
                cancel,
            )
            .await
        })
        .await
    }

    async fn stream(
        &self,
        request: ModelCallRequest,
        cancel: CancellationToken,
    ) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
        self.on_host(async move {
            let engine = self.engine().ok();
            let router = engine
                .as_ref()
                .map(|engine| engine.provider_snapshot().router().clone())
                .unwrap_or_else(|| (*self.router).clone());
            stream_with_router(
                engine.as_deref(),
                &router,
                &self.default_agent.model,
                request,
                cancel,
            )
            .await
        })
        .await
    }

    async fn compact_window(
        &self,
        _model: &ModelRef,
        _messages: &[Message],
    ) -> Result<Option<String>, HostError> {
        Ok(None)
    }

    async fn model_window(&self, _model: &ModelRef) -> Result<Option<ModelWindowInfo>, HostError> {
        Ok(None)
    }

    async fn resolve_model_route(
        &self,
        entries: &[ModelRouteEntry],
    ) -> Result<ResolvedModelRoute, HostError> {
        if entries.is_empty() {
            return Err(HostError::InvalidInput(
                "explicit model route must declare at least one candidate".into(),
            ));
        }
        let router = self
            .engine()
            .map(|engine| engine.provider_snapshot().router().clone())
            .unwrap_or_else(|_| (*self.router).clone());
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        let mut candidates = Vec::with_capacity(entries.len());
        let mut selected_index = None;
        for entry in entries {
            let model_str = entry.model.as_str().trim();
            if model_str.is_empty() {
                return Err(HostError::InvalidInput(
                    "model candidate id must not be empty".into(),
                ));
            }
            let requested = match entry.reasoning.as_deref() {
                Some(raw) => Some(ReasoningEffort::parse(raw).ok_or_else(|| {
                    HostError::InvalidInput(format!("invalid reasoning effort `{raw}`"))
                })?),
                None => None,
            };
            let resolved_provider = router.resolve(&entry.model);
            if let Some(effort) = requested
                && effort != ReasoningEffort::Off
                && let Some(ref provider) = resolved_provider
                && provider
                    .capabilities(&entry.model)
                    .is_some_and(|caps| !caps.reasoning_request)
            {
                return Err(HostError::InvalidInput(format!(
                    "model `{}` does not support explicit reasoning effort `{}`",
                    entry.model,
                    effort.as_str()
                )));
            }
            let effective = requested
                .or_else(|| router.reasoning_default(&entry.model))
                .unwrap_or(ReasoningEffort::Off);
            let reasoning = effective.as_str().to_string();
            if !seen.insert((model_str.to_string(), reasoning.clone())) {
                return Err(HostError::InvalidInput(format!(
                    "duplicate model route candidate `{model_str}` with reasoning `{reasoning}`"
                )));
            }
            if selected_index.is_none() && resolved_provider.is_some() {
                selected_index = Some(candidates.len());
            }
            candidates.push(ResolvedModelRouteCandidate {
                model: entry.model.clone(),
                reasoning,
            });
        }
        let Some(selected_index) = selected_index else {
            return Err(HostError::InvalidInput(
                "no candidate in explicit model route is currently servable".into(),
            ));
        };
        Ok(ResolvedModelRoute {
            candidates,
            selected_index,
        })
    }

    async fn model_catalog(&self) -> Result<ModelCatalogSnapshot, HostError> {
        self.on_host(async move {
            let engine = self.engine()?;
            let providers = engine.provider_snapshot();
            let catalog = providers.catalog();
            let router = providers.router();
            let models = catalog
                .models()
                .iter()
                .map(|row| {
                    let full_ref = ModelRef::new(format!("{}/{}", row.provider_id, row.model_id));
                    ModelCatalogEntry {
                        provider_id: row.provider_id.clone(),
                        model_id: row.model_id.clone(),
                        servable: router.resolve(&full_ref).is_some(),
                        reasoning_variants: row.reasoning_variants.clone(),
                    }
                })
                .collect();
            let provider_ids = catalog
                .providers()
                .iter()
                .map(|state| state.provider_id.clone())
                .collect();
            let categories = self
                .categories
                .resolution_candidates()
                .into_iter()
                .collect();
            Ok(ModelCatalogSnapshot {
                default_model: self.default_agent.model.clone(),
                providers: provider_ids,
                models,
                categories,
            })
        })
        .await
    }
}

#[async_trait]
impl HostEventBus for AppHostRuntime {
    fn publish(&self, envelope: Envelope) -> Result<(), HostError> {
        self.engine()?.bus().publish(envelope);
        Ok(())
    }

    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.engine()?.bus().subscribe())
    }

    async fn publish_extension(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
    ) -> Result<(), HostError> {
        let _ = self
            .append_extension_event(session, bundle, kind, payload, None)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl HostCatalogReader for AppHostRuntime {
    async fn list_agents(&self, _session: Option<SessionId>) -> Result<Vec<AgentDef>, HostError> {
        Ok(Vec::new())
    }

    async fn get_agent(
        &self,
        name: &AgentName,
        session: Option<SessionId>,
    ) -> Result<Option<PreparedAgent>, HostError> {
        self.on_host(async move {
            let binding = match session {
                Some(session) => {
                    let workdir = self.session_workdir_strict(session).await?;
                    self.engine()?
                        .bind_session_runtime(session, &workdir)
                        .await
                        .map_err(map_core_error)?
                }
                None => self.bind_for_workdir(&self.default_agent.workdir).await?,
            };
            Ok(binding
                .bundle_catalog()
                .resolve_agent(name.as_str())
                .cloned())
        })
        .await
    }

    async fn list_skills(
        &self,
        _session: Option<SessionId>,
    ) -> Result<Vec<SkillCatalogEntry>, HostError> {
        Ok(Vec::new())
    }

    async fn list_bundles(&self) -> Result<Vec<BundleCatalogSummary>, HostError> {
        let Ok(binding) = self.bind_for_workdir(&self.default_agent.workdir).await else {
            return Ok(Vec::new());
        };
        Ok(binding
            .bundle_catalog()
            .bundles()
            .iter()
            .map(|bundle| BundleCatalogSummary {
                identity: bundle.identity().clone(),
                enabled: true,
                description: None,
            })
            .collect())
    }

    async fn get_bundle(&self, id: &str) -> Result<Option<Bundle>, HostError> {
        let Ok(binding) = self.bind_for_workdir(&self.default_agent.workdir).await else {
            return Ok(None);
        };
        Ok(binding
            .bundle_catalog()
            .bundles()
            .iter()
            .find(|bundle| bundle.identity().id == id)
            .map(|bundle| hya_bundle::without_binary_payloads(bundle)))
    }

    async fn bundle_config(&self, bundle_id: &str) -> Result<Value, HostError> {
        self.on_host(async move {
            let project = if let Some(engine) = self.engine.get().and_then(Weak::upgrade) {
                let workdir = &self.default_agent.workdir;
                let scope = engine
                    .catalog_scope_for_directory(Some(workdir))
                    .await
                    .map_err(map_core_error)?;
                engine
                    .validate_scope_trust(workdir, scope.roots())
                    .map_err(map_core_error)?;
                engine
                    .runtime_registry()
                    .scope_overlay(&scope.key())
                    .map_or_else(Default::default, |overlay| {
                        overlay.project_bundle_dirs.clone()
                    })
            } else {
                Default::default()
            };
            crate::bundle_config::BundleConfigResolver::new(self.config_file.clone(), project)
                .read(bundle_id)
                .map_err(|error| HostError::InvalidInput(format!("{error:#}")))
        })
        .await
    }

    async fn global_config(&self) -> Result<Value, HostError> {
        if self
            .engine()
            .ok()
            .is_some_and(|engine| engine.is_pure_context())
        {
            return Ok(Value::Null);
        }
        self.on_host(async move {
            let Ok(yaml) = tokio::fs::read_to_string(&self.config_file).await else {
                return Ok(Value::Null);
            };
            if yaml.trim().is_empty() {
                return Ok(Value::Null);
            }
            Ok(toml::from_str::<toml::Table>(&yaml)
                .ok()
                .and_then(|value| serde_json::to_value(value).ok())
                .unwrap_or(Value::Null))
        })
        .await
    }

    async fn resolve_scope_catalog(
        &self,
        session: Option<SessionId>,
        directory: Option<&Path>,
    ) -> Result<ScopeCatalogSnapshot, HostError> {
        let directory = directory.map(Path::to_path_buf);
        self.on_host(async move {
            let engine = self.engine()?;
            let (workdir, binding) = match (session, directory.as_deref()) {
                (Some(session_id), _) => {
                    let workdir = self.session_workdir_strict(session_id).await?;
                    let binding = engine
                        .bind_session_runtime(session_id, &workdir)
                        .await
                        .map_err(map_core_error)?;
                    (workdir, binding)
                }
                (None, Some(dir)) => {
                    let binding = engine
                        .bind_root_runtime(dir)
                        .await
                        .map_err(map_core_error)?;
                    (dir.to_path_buf(), binding)
                }
                (None, None) => {
                    let binding = engine.bind_global_runtime().await.map_err(map_core_error)?;
                    (PathBuf::new(), binding)
                }
            };
            // Only these directories can contribute repository catalog assets.
            let roots = binding.trusted_skill_roots().unwrap_or_default();
            let trusted_workdir = hya_engine::catalog_scope::trusted_workdir(
                &workdir,
                binding.scope().roots(),
                roots,
            )
            .then_some(workdir.as_path());
            let project_roots =
                hya_engine::catalog_scope::inert_catalog_dirs(trusted_workdir, roots)
                    .into_iter()
                    .map(Path::to_path_buf)
                    .collect();
            let bundles = binding
                .bundle_catalog()
                .bundles()
                .iter()
                .filter(|bundle| !bundle.agents().is_empty() || !bundle.extensions().is_empty())
                .map(|bundle| hya_bundle::without_binary_payloads(bundle))
                .collect();
            let base_fingerprint = engine
                .runtime_semantic_fingerprint_v1(&binding)
                .ok_or_else(|| {
                    HostError::Unavailable("runtime semantic fingerprint is unavailable".into())
                })?;
            let providers = engine.provider_snapshot();
            let mut hasher = Sha256::new();
            hasher.update(base_fingerprint);
            let mut agent_ids: BTreeSet<String> = binding
                .agent_catalog()
                .spawnable(binding.agent_catalog().default_agent_id())
                .unwrap_or_default()
                .into_iter()
                .map(|def| def.stable_id.to_string())
                .collect();
            for bundle in binding.bundle_catalog().bundles() {
                for agent in bundle.agents() {
                    agent_ids.insert(agent.id.as_str().to_string());
                }
            }
            for agent_id in &agent_ids {
                let Some(def) = binding.resolve_agent(agent_id) else {
                    continue;
                };
                if def.model_policy.model.is_none()
                    && def.model_policy.category.is_none()
                    && let Some(model) = binding
                        .agent_model_preference(def.stable_id)
                        .filter(|model| providers.router().resolve(model).is_some())
                {
                    hasher.update(def.stable_id.as_bytes());
                    hasher.update(b"=");
                    hasher.update(model.as_str().as_bytes());
                    hasher.update(b"\0");
                }
            }
            let runtime_fingerprint = hex_digest(&hasher.finalize());
            let diagnostics = engine.catalog_diagnostics(binding.scope()).await;
            Ok(ScopeCatalogSnapshot {
                workdir,
                project_roots,
                bundles,
                runtime_fingerprint,
                diagnostics,
            })
        })
        .await
    }

    async fn agent_call_options(
        &self,
        session: SessionId,
        agent: &AgentName,
    ) -> Result<Option<AgentCallOptions>, HostError> {
        let agent = agent.clone();
        self.on_host(async move {
            let options = self
                .engine()?
                .agent_call_options(session, agent.as_str())
                .await
                .map_err(map_core_error)?;
            Ok(options.map(|options| AgentCallOptions {
                system: options.system,
                model: options.model,
                reasoning: options.reasoning.map(|effort| effort.as_str().to_string()),
            }))
        })
        .await
    }

    async fn authorize_agent_run(
        &self,
        session: SessionId,
        caller: &AgentName,
        agent: &AgentName,
    ) -> Result<(), HostError> {
        let caller = caller.clone();
        let agent = agent.clone();
        self.on_host(async move {
            let engine = self.engine()?;
            if let Some(meta) = self.session_metadata(session).await?
                && let Some(bound) = meta.agent
                && bound != caller
            {
                return Err(HostError::PermissionDenied(format!(
                    "caller `{caller}` does not match session `{session}` agent `{bound}`"
                )));
            }
            let workdir = self.session_workdir_strict(session).await?;
            let binding = self.bind_or_active(&engine, session, &workdir).await?;
            let _ = self.resolve_managed_member_runtime(
                &engine,
                &binding,
                &workdir,
                Some(&caller),
                &agent,
                None,
            )?;
            Ok(())
        })
        .await
    }

    async fn authorize_permission(
        &self,
        action: hya_tool::Action,
        resource: hya_tool::Resource,
        tool: Option<&str>,
        read_only: bool,
    ) -> Result<(), HostError> {
        let tool = tool.map(str::to_owned);
        self.on_host(async move {
            let engine = self.engine()?;
            let fallback = if read_only {
                hya_tool::Mode::Allow
            } else {
                hya_tool::Mode::Ask
            };
            let invocation = tool.map(|name| hya_tool::Invocation::tool(name, fallback));
            let binding = match &resource {
                hya_tool::Resource::Path(path) => Some(
                    engine
                        .bind_root_runtime(Path::new(path))
                        .await
                        .map_err(|error| HostError::PermissionDenied(error.to_string()))?,
                ),
                _ => None,
            };
            let plane = binding
                .as_ref()
                .and_then(|binding| binding.scoped_permission())
                .unwrap_or_else(|| engine.permission_plane());
            let plane = match &binding {
                Some(binding) => plane.with_permission_workdir(binding.workdir().to_path_buf()),
                None => plane.clone(),
            };
            plane
                .check_non_interactive(action, &resource, invocation.as_ref())
                .await
                .map_err(|error| HostError::PermissionDenied(error.to_string()))
        })
        .await
    }
}

impl AppHostRuntime {
    async fn invoke_api_with_offers(
        &self,
        call: BundleApiInvocation,
    ) -> Result<(BundleApiResult, Vec<Event>), HostError> {
        self.on_host(async move {
            let engine = self.engine()?;
            let outcome = engine
                .invoke_bundle_api(BundleApiCall {
                    bundle: call.bundle,
                    method: call.method,
                    session: call.session,
                    path: call.path,
                    query: call.query,
                    body: call.body,
                })
                .await
                .map_err(|error| match error {
                    BundleApiError::NotFound { .. } | BundleApiError::SessionNotFound(_) => {
                        HostError::NotFound(error.to_string())
                    }
                    BundleApiError::BadRequest(msg) => HostError::InvalidInput(msg),
                    BundleApiError::MethodNotAllowed { .. } => {
                        HostError::InvalidInput(error.to_string())
                    }
                    BundleApiError::Failed { .. } | BundleApiError::Core(_) => {
                        HostError::Internal(error.to_string())
                    }
                })?;
            Ok((
                BundleApiResult {
                    status: outcome.status,
                    body: outcome.body,
                },
                outcome.prepared_events,
            ))
        })
        .await
    }
}

#[cfg(unix)]
#[async_trait]
impl hya_tool_loader::PreparedApi for AppHostRuntime {
    async fn invoke(
        &self,
        call: BundleApiInvocation,
    ) -> Result<hya_tool_loader::PreparedApiReply, HostError> {
        self.invoke_api_with_offers(call).await
    }
}

#[async_trait]
impl HostExtensionRegistry for AppHostRuntime {
    async fn list_extensions(
        &self,
        kind: Option<ExtensionKind>,
    ) -> Result<Vec<ExtensionEntry>, HostError> {
        let mut entries = Vec::new();
        if kind.is_none() || kind == Some(ExtensionKind::Driver) {
            let drivers = self
                .drivers
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for name in drivers.keys() {
                let (bundle_id, local) = name.split_once(':').unwrap_or((name.as_str(), ""));
                entries.push(ExtensionEntry {
                    bundle_id: bundle_id.to_string(),
                    kind: ExtensionKind::Driver,
                    name: local.to_string(),
                    metadata: Value::Null,
                });
            }
        }
        Ok(entries)
    }

    async fn has_bundle(&self, bundle_id: &str) -> Result<bool, HostError> {
        Ok(self.get_bundle(bundle_id).await?.is_some())
    }

    async fn invoke_bundle_api(
        &self,
        call: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        self.invoke_api_with_offers(call)
            .await
            .map(|(reply, _)| reply)
    }

    async fn invoke_tool(
        &self,
        _session: Option<SessionId>,
        _tool_name: &str,
        _input: Value,
        _cancel: CancellationToken,
    ) -> Result<Value, HostError> {
        Err(HostError::Unavailable(
            "extension_registry.invoke_tool not wired on AppHostRuntime".into(),
        ))
    }

    async fn has_hook(&self, session: Option<SessionId>, point: &str) -> Result<bool, HostError> {
        Ok(self
            .declared_hook_chain(session, point)
            .await?
            .declares(point))
    }

    async fn invoke_hook(
        &self,
        session: Option<SessionId>,
        point: &str,
        input: Value,
    ) -> Result<Option<Value>, HostError> {
        self.on_host(async move {
            Ok(self
                .declared_hook_chain(session, point)
                .await?
                .invoke_declared_in(session, point, input)
                .await)
        })
        .await
    }
}

impl HostRuntime for AppHostRuntime {
    fn session_store(&self) -> &dyn HostSessionStore {
        self
    }

    fn bundle_storage(&self) -> &dyn HostBundleStorage {
        self
    }

    fn turn_runner(&self) -> &dyn HostTurnRunner {
        self
    }

    fn model_caller(&self) -> &dyn HostModelCaller {
        self
    }

    fn event_bus(&self) -> &dyn HostEventBus {
        self
    }

    fn catalog_reader(&self) -> &dyn HostCatalogReader {
        self
    }

    fn extension_registry(&self) -> &dyn HostExtensionRegistry {
        self
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use hya_engine::{AgentCatalog, EventBus, RuntimeRegistry};
    use hya_tool::{PermissionPlane, PermissionRules, ToolRegistry};

    #[tokio::test]
    async fn global_config_reads_toml_and_suppresses_ambient_config_in_pure_mode() {
        let dir = std::env::temp_dir().join(format!("hya-app-host-runtime-{}", SessionId::new()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let config_file = dir.join("config.toml");
        tokio::fs::write(
            &config_file,
            "schema_version = 3\n[references.docs]\npath = \"./docs\"\n",
        )
        .await
        .unwrap();

        let store = SessionStore::connect_memory().await.unwrap();
        let router = Arc::new(ProviderRouter::new());
        let categories = Arc::new(CategoryRegistry::default());
        let agent = AgentSpec {
            name: AgentName::new("build"),
            model: ModelRef::new("offline/echo"),
            system_prompt: String::new(),
            workdir: dir.clone(),
            reasoning: None,
        };

        let build_host = |pure: bool| {
            let host = Arc::new(AppHostRuntime::new(
                store.clone(),
                OwnerRunId::new(),
                config_file.clone(),
                Arc::clone(&router),
                agent.clone(),
                Arc::clone(&categories),
            ));
            let (permission, _asks) = PermissionPlane::new(PermissionRules::default());
            let engine = Arc::new(
                SessionEngine::new(
                    store.clone(),
                    Arc::clone(&router),
                    Arc::new(RuntimeRegistry::from_snapshot(
                        ToolRegistry::default().snapshot(),
                        Arc::new(
                            AgentCatalog::new(Arc::new(
                                hya_bundle::BundleCatalog::from_prepared(&[]).unwrap(),
                            ))
                            .unwrap(),
                        ),
                    )),
                    permission,
                    EventBus::default(),
                )
                .with_pure_context(pure),
            );
            host.attach_engine(&engine);
            (host, engine)
        };

        let (normal_host, _normal_engine) = build_host(false);
        let loaded = normal_host.catalog_reader().global_config().await.unwrap();
        assert_eq!(loaded["references"]["docs"]["path"], "./docs");

        let (pure_host, _pure_engine) = build_host(true);
        let suppressed = pure_host.catalog_reader().global_config().await.unwrap();
        assert_eq!(suppressed, Value::Null);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
    #[tokio::test]
    async fn catalog_reads_omit_native_payloads() {
        let prepared = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
            "native",
            vec![
                hya_bundle::SourceFile::new(
                    "bundle.yaml",
                    "kind: Bundle\nschema_version: 2\nidentity: { id: test/native, version: 1.0.0, publisher: test }\nruntime: { kind: native, abi_version: 3, library: native/library.so }\n",
                ),
                hya_bundle::SourceFile::new("native/library.so", vec![0x7f, b'E', b'L', b'F']),
            ],
        ))
        .unwrap();
        let bundle = &prepared.bundles()[0];
        let mut expected = bundle.clone();
        for resource in &mut expected.extensions {
            resource.binary_base64 = None;
        }
        assert_ne!(&expected, bundle);
        let store = SessionStore::connect_memory().await.unwrap();
        let router = Arc::new(ProviderRouter::new());
        let workdir = std::env::temp_dir();
        let host = Arc::new(AppHostRuntime::new(
            store.clone(),
            OwnerRunId::new(),
            PathBuf::new(),
            Arc::clone(&router),
            AgentSpec {
                name: AgentName::new(hya_engine::BARE_AGENT_ID),
                model: ModelRef::new("offline/echo"),
                workdir: workdir.clone(),
                system_prompt: String::new(),
                reasoning: None,
            },
            Arc::new(CategoryRegistry::default()),
        ));
        let catalog = hya_bundle::BundleCatalog::from_verified_catalogs(&[&prepared]).unwrap();
        let engine = Arc::new(SessionEngine::new(
            store,
            router,
            Arc::new(RuntimeRegistry::from_snapshot(
                ToolRegistry::default().snapshot(),
                Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
            )),
            PermissionPlane::new(PermissionRules::default()).0,
            EventBus::default(),
        ));
        host.attach_engine(&engine);

        let reader = host.catalog_reader();
        assert_eq!(
            reader.get_bundle("test/native").await.unwrap(),
            Some(expected.clone())
        );
        let scope = reader
            .resolve_scope_catalog(None, Some(&workdir))
            .await
            .unwrap();
        assert_eq!(scope.bundles, [expected]);
    }

    #[tokio::test]
    async fn detached_model_handoffs_use_background_stream_capacity() {
        use hya_provider_test_support::{FakeProvider, FakeStep};

        let store = SessionStore::connect_memory().await.unwrap();
        let router = Arc::new(
            ProviderRouter::new().with(Arc::new(FakeProvider::scripted(vec![FakeStep::Text(
                "handoff".into(),
            )]))),
        );
        let agent = AgentSpec {
            name: AgentName::new(hya_engine::BARE_AGENT_ID),
            model: ModelRef::new("fake"),
            workdir: ".".into(),
            system_prompt: String::new(),
            reasoning: None,
        };
        let host = AppHostRuntime::new(
            store.clone(),
            OwnerRunId::new(),
            PathBuf::new(),
            router.clone(),
            agent,
            Arc::new(CategoryRegistry::default()),
        );
        let catalog = hya_bundle::BundleCatalog::from_prepared(&[]).unwrap();
        let engine = Arc::new(SessionEngine::new(
            store,
            router,
            Arc::new(RuntimeRegistry::from_snapshot(
                ToolRegistry::default().snapshot(),
                Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
            )),
            PermissionPlane::new(PermissionRules::default()).0,
            EventBus::default(),
        ));
        host.attach_engine(&engine);
        let request = ModelCallRequest {
            model: None,
            system: None,
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            json_schema: None,
            purpose: None,
        };
        let response = host
            .model_caller()
            .complete(request.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(response.text, "handoff");
        let mut stream = host
            .model_caller()
            .stream(request, CancellationToken::new())
            .await
            .unwrap();
        while let Some(chunk) = stream.recv().await {
            chunk.unwrap();
        }
        let metrics = engine.stream_governor_metrics();
        assert_eq!(metrics.map(|tier| tier.streams.admitted), [0, 2, 0]);
    }
}
