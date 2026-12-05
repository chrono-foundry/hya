//! App-layer [`hya_tool::host_runtime::HostRuntime`] implementation injected into
//! ABI v2 native bundles (`hya/coding-extras`, `hya/hashline`, `hya/goal`, `hya/loop`, etc.).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use crate::core::CoreError;
use crate::engine::{
    AgentSpec, BundleApiCall, BundleApiError, CategoryRegistry, CreateSession, DrivenTurn,
    DrivenTurnAdmission, DrivenTurnEnd, ExplicitModelRoute, ExplicitModelRouteCandidate,
    ExplicitTurnRoute, FencedSidecars, HookChain, SessionEngine, SidecarEnvironment as _,
    StoreHostAdapter, TurnBinding, apply_agent_model_preference, resolve_configured_agent_model,
};
use futures::StreamExt as _;
use hya_bundle::{Bundle, PreparedAgent};
use hya_native_v3_wire::domain::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishCause, FinishReason, Message,
    MessageId, ModelRef, OwnerRunId, PartProjection, ProjectChanges, ProjectId, Projection, Role,
    SessionId, SessionKind, TokenUsage,
};
use hya_provider::{CompletionRequest, EventStream, ProviderRouter, ReasoningEffort};
use hya_store::SessionStore;
use hya_tool::AgentDef;
use hya_tool::host_runtime::{
    AgentCallOptions, AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult,
    BundleClaimLease, BundleClaimRequest, BundleStateEntry, HostError, HostRuntime,
    ModelCallRequest, ModelCallResponse, ModelCatalogEntry, ModelCatalogSnapshot, ModelRouteEntry,
    ModelStreamChunk, ModelToolCall, NativeDriver, ResolvedModelRoute, ResolvedModelRouteCandidate,
    ScopeCatalogSnapshot, SessionSummaryMeta, TurnAdmission, TurnOutcome, TurnSpawnRequest,
    TurnStart, TurnStartRequest, TurnStatus,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::app::bundle_runtime::sidecar::environment::BundleSidecarEnvironment;
use futures::future::BoxFuture;

/// [`HostRuntime`] backed by `crate::app`'s [`SessionStore`], [`ProviderRouter`],
/// active `config.toml` path, and late-attached [`SessionEngine`] + native drivers.
pub(crate) struct AppHostRuntime {
    storage: StoreHostAdapter,
    config_file: PathBuf,
    default_agent: AgentSpec,
    categories: Arc<CategoryRegistry>,
    tokio_handle: tokio::runtime::Handle,
    engine: OnceLock<Weak<SessionEngine>>,
    sidecar_environment: OnceLock<Arc<BundleSidecarEnvironment>>,
    #[cfg(unix)]
    governor: crate::app::native_v3::governor::Control,
    #[cfg(test)]
    /// Test drivers, by `<bundle-id>:<name>`.
    drivers: std::sync::RwLock<std::collections::BTreeMap<String, Arc<dyn NativeDriver>>>,
    #[cfg(test)]
    /// Bundle-declared hook points (`<bundle-id>:<point>`) of the loaded bundles.
    declared_hooks: std::sync::RwLock<BTreeSet<String>>,
    /// Sidecars kept across the fenced turns of each session.
    pub(crate) fenced_sidecars: Arc<FencedSidecars>,
}

impl AppHostRuntime {
    /// Construct a host runtime for native bundles before [`SessionEngine`] is built.
    pub fn new(
        store: SessionStore,
        owner_run_id: OwnerRunId,
        config_file: PathBuf,
        #[cfg(test)] _router: Arc<ProviderRouter>,
        default_agent: AgentSpec,
        categories: Arc<CategoryRegistry>,
    ) -> Self {
        Self {
            storage: StoreHostAdapter::new(store, owner_run_id),
            config_file,
            default_agent,
            categories,
            tokio_handle: tokio::runtime::Handle::current(),
            engine: OnceLock::new(),
            sidecar_environment: OnceLock::new(),
            #[cfg(unix)]
            governor: crate::app::native_v3::governor::Control::new(Default::default(), false),
            #[cfg(test)]
            drivers: std::sync::RwLock::new(std::collections::BTreeMap::new()),
            #[cfg(test)]
            declared_hooks: std::sync::RwLock::new(BTreeSet::new()),
            fenced_sidecars: Arc::default(),
        }
    }

    #[cfg(unix)]
    pub(crate) fn with_governor(
        mut self,
        policy: crate::engine::StreamGovernorPolicy,
        override_: bool,
    ) -> Self {
        self.governor = crate::app::native_v3::governor::Control::new(policy, override_);
        self
    }

    #[cfg(unix)]
    pub(crate) fn governor(&self) -> &crate::app::native_v3::governor::Control {
        &self.governor
    }

    async fn close_archived_sidecars(&self, appended: &[Envelope]) {
        for envelope in appended {
            if let Event::SessionArchived { session, .. } = &envelope.event {
                self.fenced_sidecars.close_session(*session).await;
            }
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn declare_native_v3_hook_points(&self, points: &[String]) {
        self.declared_hooks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(points.iter().cloned());
    }

    fn is_declared_hook(&self, engine: &SessionEngine, point: &str) -> bool {
        #[cfg(test)]
        if self
            .declared_hooks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(point)
        {
            return true;
        }
        engine.runtime_registry().declares_native_hook(point)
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
            if !hooks.declares(point) && !self.is_declared_hook(&engine, point) {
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

    #[cfg(test)]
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
        #[cfg(test)]
        if let Some(driver) = self
            .drivers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
        {
            return Some(Arc::clone(driver));
        }
        self.engine().ok()?.runtime_registry().native_driver(name)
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
            let fenced = request.actor_claim.is_some();
            let active = || HostError::Conflict(format!("session `{session}` has an active turn"));
            let has_admission = admission.is_some();
            let lease = match request.start {
                TurnStart::Always => engine
                    .begin_turn(session, &cancel)
                    .await
                    .map_err(map_turn_error)?,
                TurnStart::IfIdle => match engine.try_begin_session_turn(session).await {
                    Ok(lease) => Some(lease),
                    // A draining engine still closes an unfenced wake's prompt.
                    Err(CoreError::Cancelled) if !fenced && request.prompt.is_none() => None,
                    Err(CoreError::TurnAlreadyActive { .. }) => return Err(active()),
                    Err(error) => return Err(map_turn_error(error)),
                },
            };
            if lease.is_none() && (fenced || request.prompt.is_some() || cancel.is_cancelled()) {
                return Err(HostError::Cancelled);
            }
            let (binding, spec, resolved) = match request.actor_claim {
                // A fenced turn runs as a child of its parent's binding.
                Some(_) => {
                    let parent = meta.as_ref().and_then(|m| m.parent).ok_or_else(|| {
                        HostError::InvalidInput(format!(
                            "fenced turn on `{session}`, which has no parent session"
                        ))
                    })?;
                    let lease = lease.as_ref().ok_or(HostError::Cancelled)?;
                    let parent_binding = engine
                        .prepare_fenced_turn_runtime(lease, parent, &workdir)
                        .await
                        .map_err(map_core_error)?;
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
                    let binding = if let Some(lease) = &lease {
                        engine.prepare_turn_runtime(lease).await
                    } else {
                        engine.bind_session_runtime(session, &workdir).await
                    }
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
            let admitted_prompt = if let Some(prompt) = request.prompt {
                let prompt = engine
                    .admit_user_prompt_with_binding(
                        request.actor_claim.as_ref(),
                        session,
                        prompt,
                        &binding,
                        agent_name.as_str(),
                    )
                    .await
                    .map_err(map_turn_error)?;
                fenced.then_some(prompt)
            } else if fenced || has_admission {
                None
            } else {
                engine
                    .read_projection_shared(session)
                    .await
                    .map_err(map_core_error)?
                    .session
                    .messages
                    .last()
                    .filter(|message| message.role == hya_native_v3_wire::domain::Role::User)
                    .map(|message| message.id)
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
    ) -> Result<
        (
            AgentSpec,
            Arc<[AgentDef]>,
            crate::engine::AgentResourcePolicy,
        ),
        HostError,
    > {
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
        crate::engine::MAIN_AGENT_ID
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
        .native_hooks()
        .cloned()
        .chain(binding.global_plugin_hooks())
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

/// Open one unbound model stream on `router` for a bundle model call.
async fn open_model_stream(
    router: &ProviderRouter,
    default_model: &ModelRef,
    request: ModelCallRequest,
    cancel: &CancellationToken,
) -> Result<(ModelRef, EventStream), HostError> {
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
    let stream = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(HostError::Cancelled),
        res = router.stream(completion, SessionId::new(), MessageId::new()) => {
            res.map_err(|error| HostError::Unavailable(error.to_string()))?
        }
    };
    Ok((model, stream))
}

async fn complete_with_router(
    engine: &SessionEngine,
    router: &ProviderRouter,
    default_model: &ModelRef,
    request: ModelCallRequest,
    cancel: CancellationToken,
) -> Result<ModelCallResponse, HostError> {
    if cancel.is_cancelled() {
        return Err(HostError::Cancelled);
    }
    let _permit = engine
        .admit_unbound_stream(&cancel)
        .await
        .map_err(HostError::from)?;
    let (model, mut stream) = open_model_stream(router, default_model, request, &cancel).await?;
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
    engine: &SessionEngine,
    router: &ProviderRouter,
    default_model: &ModelRef,
    request: ModelCallRequest,
    cancel: CancellationToken,
) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
    if cancel.is_cancelled() {
        return Err(HostError::Cancelled);
    }
    let permit = engine
        .admit_unbound_stream(&cancel)
        .await
        .map_err(HostError::from)?;
    let (_, mut stream) = open_model_stream(router, default_model, request, &cancel).await?;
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

// `HostRuntime` is hya-tool's `#[async_trait]` trait. Each method spells out the
// expanded early-bound signature and returns a future boxed by an inherent fn,
// so rustc proves its `Send` once instead of under async_trait's where-clauses.
impl HostRuntime for AppHostRuntime {
    fn session_exists<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
    ) -> BoxFuture<'async_trait, Result<bool, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_session_exists(session)
    }

    fn read_events<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> BoxFuture<'async_trait, Result<Vec<Envelope>, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_read_events(session, after_seq, limit)
    }

    fn append_events<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> BoxFuture<'async_trait, Result<Vec<Envelope>, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_append_events(session, claim, events)
    }

    fn append_extension_event<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        session: SessionId,
        bundle: &'life1 str,
        kind: &'life2 str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> BoxFuture<'async_trait, Result<Envelope, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.host_append_extension_event(session, bundle, kind, payload, claim)
    }

    fn read_projection<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
    ) -> BoxFuture<'async_trait, Result<Arc<Projection>, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_read_projection(session)
    }

    fn session_metadata<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
    ) -> BoxFuture<'async_trait, Result<Option<SessionSummaryMeta>, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_session_metadata(session)
    }

    fn project_changes<'life0, 'async_trait>(
        &'life0 self,
        project: ProjectId,
        since_ms: i64,
        limit: usize,
        exclude: Option<SessionId>,
    ) -> BoxFuture<'async_trait, Result<ProjectChanges, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_project_changes(project, since_ms, limit, exclude)
    }

    fn runtime_owner_id(&self) -> Option<OwnerRunId> {
        Some(self.storage.runtime_owner())
    }

    fn append_batch<'life0, 'async_trait>(
        &'life0 self,
        batch: AppendBatch,
    ) -> BoxFuture<'async_trait, Result<AppendedBatch, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_append_batch(batch)
    }

    fn find_sessions_with_extension<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        bundle: &'life1 str,
        kind: &'life2 str,
    ) -> BoxFuture<'async_trait, Result<Vec<SessionId>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.host_find_sessions_with_extension(bundle, kind)
    }

    fn allowed_workspace_roots<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, Result<Vec<PathBuf>, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_allowed_workspace_roots()
    }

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

    fn get_state<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        bundle: &'life1 str,
        scope: &'life2 str,
        key: &'life3 str,
    ) -> BoxFuture<'async_trait, Result<Option<BundleStateEntry>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
    {
        self.host_get_state(bundle, scope, key)
    }

    fn put_state<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        bundle: &'life1 str,
        scope: &'life2 str,
        key: &'life3 str,
        value: Value,
        expected_version: Option<u64>,
    ) -> BoxFuture<'async_trait, Result<BundleStateEntry, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
    {
        self.host_put_state(bundle, scope, key, value, expected_version)
    }

    fn acquire_claim<'life0, 'async_trait>(
        &'life0 self,
        request: BundleClaimRequest,
    ) -> BoxFuture<'async_trait, Result<BundleClaimLease, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_acquire_claim(request)
    }

    fn renew_claim<'life0, 'life1, 'async_trait>(
        &'life0 self,
        lease: &'life1 BundleClaimLease,
        ttl_millis: u64,
    ) -> BoxFuture<'async_trait, Result<BundleClaimLease, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_renew_claim(lease, ttl_millis)
    }

    fn release_claim<'life0, 'life1, 'async_trait>(
        &'life0 self,
        lease: &'life1 BundleClaimLease,
    ) -> BoxFuture<'async_trait, Result<(), HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_release_claim(lease)
    }

    fn read_claim<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        bundle: &'life1 str,
        resource_key: &'life2 str,
    ) -> BoxFuture<'async_trait, Result<Option<BundleClaimLease>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.host_read_claim(bundle, resource_key)
    }

    fn list_claims<'life0, 'life1, 'async_trait>(
        &'life0 self,
        bundle: &'life1 str,
    ) -> BoxFuture<'async_trait, Result<Vec<BundleClaimLease>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_list_claims(bundle)
    }

    fn run_turn<'life0, 'async_trait>(
        &'life0 self,
        request: TurnStartRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'async_trait, Result<TurnOutcome, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_run_turn(request, cancel)
    }

    fn run_turn_with_admission<'life0, 'async_trait>(
        &'life0 self,
        request: TurnStartRequest,
        admission: Arc<dyn TurnAdmission>,
        cancel: CancellationToken,
    ) -> BoxFuture<'async_trait, Result<TurnOutcome, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_run_turn_with_admission(request, admission, cancel)
    }

    fn stop_fenced_sidecar<'life0, 'async_trait>(
        &'life0 self,
        claim: ActorClaim,
    ) -> BoxFuture<'async_trait, Result<(), HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_stop_fenced_sidecar(claim)
    }

    fn spawn_session_and_run<'life0, 'async_trait>(
        &'life0 self,
        request: TurnSpawnRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'async_trait, Result<TurnOutcome, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_spawn_session_and_run(request, cancel)
    }

    fn cancel_turn<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        reason: Option<String>,
    ) -> BoxFuture<'async_trait, Result<bool, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_cancel_turn(session, reason)
    }

    fn turn_status<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
    ) -> BoxFuture<'async_trait, Result<TurnStatus, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_turn_status(session)
    }

    fn user_text<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        text: String,
    ) -> BoxFuture<'async_trait, Result<String, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_user_text(session, text)
    }

    fn drain_cause(&self) -> Option<hya_native_v3_wire::domain::FinishCause> {
        self.engine().ok()?.drain_cause()
    }

    fn complete<'life0, 'async_trait>(
        &'life0 self,
        request: ModelCallRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'async_trait, Result<ModelCallResponse, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_complete(request, cancel)
    }

    fn stream<'life0, 'async_trait>(
        &'life0 self,
        request: ModelCallRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<
        'async_trait,
        Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError>,
    >
    where
        'life0: 'async_trait,
    {
        self.host_stream(request, cancel)
    }

    fn compact_window<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        _model: &'life1 ModelRef,
        _messages: &'life2 [Message],
    ) -> BoxFuture<'async_trait, Result<Option<String>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.host_compact_window(_model, _messages)
    }

    fn resolve_model_route<'life0, 'life1, 'async_trait>(
        &'life0 self,
        entries: &'life1 [ModelRouteEntry],
    ) -> BoxFuture<'async_trait, Result<ResolvedModelRoute, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_resolve_model_route(entries)
    }

    fn model_catalog<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, Result<ModelCatalogSnapshot, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_model_catalog()
    }

    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.engine()?.bus().subscribe())
    }

    fn publish_extension<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        session: SessionId,
        bundle: &'life1 str,
        kind: &'life2 str,
        payload: Value,
    ) -> BoxFuture<'async_trait, Result<(), HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.host_publish_extension(session, bundle, kind, payload)
    }

    fn get_agent<'life0, 'life1, 'async_trait>(
        &'life0 self,
        name: &'life1 AgentName,
        session: Option<SessionId>,
    ) -> BoxFuture<'async_trait, Result<Option<PreparedAgent>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_get_agent(name, session)
    }

    fn get_bundle<'life0, 'life1, 'async_trait>(
        &'life0 self,
        id: &'life1 str,
    ) -> BoxFuture<'async_trait, Result<Option<Bundle>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_get_bundle(id)
    }

    fn bundle_config<'life0, 'life1, 'async_trait>(
        &'life0 self,
        bundle_id: &'life1 str,
    ) -> BoxFuture<'async_trait, Result<Value, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_bundle_config(bundle_id)
    }

    fn global_config<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, Result<Value, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_global_config()
    }

    fn resolve_scope_catalog<'life0, 'life1, 'async_trait>(
        &'life0 self,
        session: Option<SessionId>,
        directory: Option<&'life1 Path>,
    ) -> BoxFuture<'async_trait, Result<ScopeCatalogSnapshot, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_resolve_scope_catalog(session, directory)
    }

    fn agent_call_options<'life0, 'life1, 'async_trait>(
        &'life0 self,
        session: SessionId,
        agent: &'life1 AgentName,
    ) -> BoxFuture<'async_trait, Result<Option<AgentCallOptions>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_agent_call_options(session, agent)
    }

    fn authorize_agent_run<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        session: SessionId,
        caller: &'life1 AgentName,
        agent: &'life2 AgentName,
    ) -> BoxFuture<'async_trait, Result<(), HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.host_authorize_agent_run(session, caller, agent)
    }

    fn authorize_permission<'life0, 'life1, 'async_trait>(
        &'life0 self,
        action: hya_tool::Action,
        resource: hya_tool::Resource,
        tool: Option<&'life1 str>,
        read_only: bool,
    ) -> BoxFuture<'async_trait, Result<(), HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_authorize_permission(action, resource, tool, read_only)
    }

    fn has_bundle<'life0, 'life1, 'async_trait>(
        &'life0 self,
        bundle_id: &'life1 str,
    ) -> BoxFuture<'async_trait, Result<bool, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_has_bundle(bundle_id)
    }

    fn invoke_bundle_api<'life0, 'async_trait>(
        &'life0 self,
        call: BundleApiInvocation,
    ) -> BoxFuture<'async_trait, Result<BundleApiResult, HostError>>
    where
        'life0: 'async_trait,
    {
        self.host_invoke_bundle_api(call)
    }

    fn has_hook<'life0, 'life1, 'async_trait>(
        &'life0 self,
        session: Option<SessionId>,
        point: &'life1 str,
    ) -> BoxFuture<'async_trait, Result<bool, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_has_hook(session, point)
    }

    fn invoke_hook<'life0, 'life1, 'async_trait>(
        &'life0 self,
        session: Option<SessionId>,
        point: &'life1 str,
        input: Value,
    ) -> BoxFuture<'async_trait, Result<Option<Value>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.host_invoke_hook(session, point, input)
    }
}

impl AppHostRuntime {
    fn host_session_exists<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            self.on_host(async move { self.storage.session_exists(session).await })
                .await
        })
    }

    fn host_read_events<'a>(
        &'a self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> BoxFuture<'a, Result<Vec<Envelope>, HostError>> {
        Box::pin(async move {
            self.on_host(async move { self.storage.read_events(session, after_seq, limit).await })
                .await
        })
    }

    fn host_append_events<'a>(
        &'a self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<Vec<Envelope>, HostError>> {
        Box::pin(async move {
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
        })
    }

    fn host_append_extension_event<'a>(
        &'a self,
        session: SessionId,
        bundle: &'a str,
        kind: &'a str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> BoxFuture<'a, Result<Envelope, HostError>> {
        Box::pin(async move {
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
        })
    }

    fn host_read_projection<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, HostError>> {
        Box::pin(async move {
            self.on_host(async move {
                let _pin = self.pin_service_projection(session);
                self.storage.read_projection(session).await
            })
            .await
        })
    }

    fn host_session_metadata<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Option<SessionSummaryMeta>, HostError>> {
        Box::pin(async move {
            self.on_host(async move { self.storage.session_metadata(session).await })
                .await
        })
    }

    fn host_project_changes<'a>(
        &'a self,
        project: ProjectId,
        since_ms: i64,
        limit: usize,
        exclude: Option<SessionId>,
    ) -> BoxFuture<'a, Result<ProjectChanges, HostError>> {
        Box::pin(async move {
            self.on_host(async move {
                self.storage
                    .project_changes(project, since_ms, limit, exclude)
                    .await
            })
            .await
        })
    }

    fn host_append_batch<'a>(
        &'a self,
        batch: AppendBatch,
    ) -> BoxFuture<'a, Result<AppendedBatch, HostError>> {
        Box::pin(async move {
            self.on_host(async move {
                let fences: Vec<ActorClaim> =
                    batch.release.iter().filter_map(lease_fence).collect();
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
        })
    }

    fn host_find_sessions_with_extension<'a>(
        &'a self,
        bundle: &'a str,
        kind: &'a str,
    ) -> BoxFuture<'a, Result<Vec<SessionId>, HostError>> {
        Box::pin(async move {
            let bundle = bundle.to_owned();
            let kind = kind.to_owned();
            self.on_host(async move {
                self.storage
                    .find_sessions_with_extension(&bundle, &kind)
                    .await
            })
            .await
        })
    }

    fn host_allowed_workspace_roots<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<Vec<PathBuf>, HostError>> {
        Box::pin(async move {
            self.on_host(async move { self.storage.allowed_workspace_roots().await })
                .await
        })
    }

    fn host_get_state<'a>(
        &'a self,
        bundle: &'a str,
        scope: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<BundleStateEntry>, HostError>> {
        Box::pin(async move {
            let bundle = bundle.to_owned();
            let scope = scope.to_owned();
            let key = key.to_owned();
            self.on_host(async move { self.storage.get_state(&bundle, &scope, &key).await })
                .await
        })
    }

    fn host_put_state<'a>(
        &'a self,
        bundle: &'a str,
        scope: &'a str,
        key: &'a str,
        value: Value,
        expected_version: Option<u64>,
    ) -> BoxFuture<'a, Result<BundleStateEntry, HostError>> {
        Box::pin(async move {
            let bundle = bundle.to_owned();
            let scope = scope.to_owned();
            let key = key.to_owned();
            self.on_host(async move {
                self.storage
                    .put_state(&bundle, &scope, &key, value, expected_version)
                    .await
            })
            .await
        })
    }

    fn host_acquire_claim<'a>(
        &'a self,
        request: BundleClaimRequest,
    ) -> BoxFuture<'a, Result<BundleClaimLease, HostError>> {
        Box::pin(async move {
            self.on_host(async move { self.storage.acquire_claim(request).await })
                .await
        })
    }

    fn host_renew_claim<'a>(
        &'a self,
        lease: &'a BundleClaimLease,
        ttl_millis: u64,
    ) -> BoxFuture<'a, Result<BundleClaimLease, HostError>> {
        Box::pin(async move {
            let lease = lease.clone();
            self.on_host(async move { self.storage.renew_claim(&lease, ttl_millis).await })
                .await
        })
    }

    fn host_release_claim<'a>(
        &'a self,
        lease: &'a BundleClaimLease,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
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
        })
    }

    fn host_read_claim<'a>(
        &'a self,
        bundle: &'a str,
        resource_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<BundleClaimLease>, HostError>> {
        Box::pin(async move {
            let bundle = bundle.to_owned();
            let resource_key = resource_key.to_owned();
            self.on_host(async move { self.storage.read_claim(&bundle, &resource_key).await })
                .await
        })
    }

    fn host_list_claims<'a>(
        &'a self,
        bundle: &'a str,
    ) -> BoxFuture<'a, Result<Vec<BundleClaimLease>, HostError>> {
        Box::pin(async move {
            let bundle = bundle.to_owned();
            self.on_host(async move { self.storage.list_claims(&bundle).await })
                .await
        })
    }

    fn host_run_turn<'a>(
        &'a self,
        request: TurnStartRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnOutcome, HostError>> {
        Box::pin(async move { self.run_turn_inner(request, None, cancel).await })
    }

    fn host_run_turn_with_admission<'a>(
        &'a self,
        request: TurnStartRequest,
        admission: Arc<dyn TurnAdmission>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnOutcome, HostError>> {
        Box::pin(async move { self.run_turn_inner(request, Some(admission), cancel).await })
    }

    fn host_stop_fenced_sidecar<'a>(
        &'a self,
        claim: ActorClaim,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            self.on_host(async move {
                self.fenced_sidecars
                    .release_checked(&claim)
                    .await
                    .map_err(map_core_error)
            })
            .await
        })
    }

    fn host_spawn_session_and_run<'a>(
        &'a self,
        request: TurnSpawnRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnOutcome, HostError>> {
        Box::pin(async move {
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
        })
    }

    fn host_cancel_turn<'a>(
        &'a self,
        session: SessionId,
        reason: Option<String>,
    ) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            // A wire `FinishCause` name (`archived`, `leader_failed`, …) records that
            // cause; other text records `other` and no reason `user_cancel`.
            let cause = reason.map_or(FinishCause::UserCancel, |reason| {
                serde_json::from_value(Value::String(reason)).unwrap_or(FinishCause::Other)
            });
            Ok(self.engine()?.cancel_turn(session, cause))
        })
    }

    fn host_turn_status<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<TurnStatus, HostError>> {
        Box::pin(async move {
            Ok(if self.engine()?.turn_active(session) {
                TurnStatus::Running
            } else {
                TurnStatus::Idle
            })
        })
    }

    fn host_user_text<'a>(
        &'a self,
        session: SessionId,
        text: String,
    ) -> BoxFuture<'a, Result<String, HostError>> {
        Box::pin(async move {
            self.on_host(async move {
                self.engine()?
                    .user_text_for(session, text)
                    .await
                    .map_err(map_core_error)
            })
            .await
        })
    }

    fn host_complete<'a>(
        &'a self,
        request: ModelCallRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<ModelCallResponse, HostError>> {
        Box::pin(async move {
            self.on_host(async move {
                let engine = self.engine()?;
                let router = engine.provider_router();
                complete_with_router(&engine, &router, &self.default_agent.model, request, cancel)
                    .await
            })
            .await
        })
    }

    fn host_stream<'a>(
        &'a self,
        request: ModelCallRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError>> {
        Box::pin(async move {
            self.on_host(async move {
                let engine = self.engine()?;
                let router = engine.provider_router();
                stream_with_router(&engine, &router, &self.default_agent.model, request, cancel)
                    .await
            })
            .await
        })
    }

    fn host_compact_window<'a>(
        &'a self,
        _model: &'a ModelRef,
        _messages: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, HostError>> {
        Box::pin(async move { Ok(None) })
    }

    fn host_resolve_model_route<'a>(
        &'a self,
        entries: &'a [ModelRouteEntry],
    ) -> BoxFuture<'a, Result<ResolvedModelRoute, HostError>> {
        Box::pin(async move {
            if entries.is_empty() {
                return Err(HostError::InvalidInput(
                    "explicit model route must declare at least one candidate".into(),
                ));
            }
            let router = self.engine()?.provider_router();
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
        })
    }

    fn host_model_catalog<'a>(&'a self) -> BoxFuture<'a, Result<ModelCatalogSnapshot, HostError>> {
        Box::pin(async move {
            self.on_host(async move {
                let engine = self.engine()?;
                let providers = engine.provider_snapshot();
                let catalog = providers.catalog();
                let router = providers.router();
                let models = catalog
                    .models()
                    .iter()
                    .map(|row| {
                        let full_ref =
                            ModelRef::new(format!("{}/{}", row.provider_id, row.model_id));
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
        })
    }

    fn host_publish_extension<'a>(
        &'a self,
        session: SessionId,
        bundle: &'a str,
        kind: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let _ = self
                .append_extension_event(session, bundle, kind, payload, None)
                .await?;
            Ok(())
        })
    }

    fn host_get_agent<'a>(
        &'a self,
        name: &'a AgentName,
        session: Option<SessionId>,
    ) -> BoxFuture<'a, Result<Option<PreparedAgent>, HostError>> {
        Box::pin(async move {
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
        })
    }

    fn host_get_bundle<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Bundle>, HostError>> {
        Box::pin(async move {
            let Ok(binding) = self.bind_for_workdir(&self.default_agent.workdir).await else {
                return Ok(None);
            };
            Ok(binding
                .bundle_catalog()
                .bundles()
                .iter()
                .find(|bundle| bundle.identity().id == id)
                .map(|bundle| hya_bundle::without_binary_payloads(bundle)))
        })
    }

    fn host_bundle_config<'a>(
        &'a self,
        bundle_id: &'a str,
    ) -> BoxFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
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
                crate::app::bundle_config::BundleConfigResolver::new(
                    self.config_file.clone(),
                    project,
                )
                .read(bundle_id)
                .map_err(|error| HostError::InvalidInput(format!("{error:#}")))
            })
            .await
        })
    }

    fn host_global_config<'a>(&'a self) -> BoxFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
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
        })
    }

    fn host_resolve_scope_catalog<'a>(
        &'a self,
        session: Option<SessionId>,
        directory: Option<&'a Path>,
    ) -> BoxFuture<'a, Result<ScopeCatalogSnapshot, HostError>> {
        Box::pin(async move {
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
                let trusted_workdir = crate::engine::catalog_scope::trusted_workdir(
                    &workdir,
                    binding.scope().roots(),
                    roots,
                )
                .then_some(workdir.as_path());
                let project_roots =
                    crate::engine::catalog_scope::inert_catalog_dirs(trusted_workdir, roots)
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
        })
    }

    fn host_agent_call_options<'a>(
        &'a self,
        session: SessionId,
        agent: &'a AgentName,
    ) -> BoxFuture<'a, Result<Option<AgentCallOptions>, HostError>> {
        Box::pin(async move {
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
        })
    }

    fn host_authorize_agent_run<'a>(
        &'a self,
        session: SessionId,
        caller: &'a AgentName,
        agent: &'a AgentName,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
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
        })
    }

    fn host_authorize_permission<'a>(
        &'a self,
        action: hya_tool::Action,
        resource: hya_tool::Resource,
        tool: Option<&'a str>,
        read_only: bool,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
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
        })
    }

    fn host_has_bundle<'a>(&'a self, bundle_id: &'a str) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move { Ok(self.get_bundle(bundle_id).await?.is_some()) })
    }

    fn host_invoke_bundle_api<'a>(
        &'a self,
        call: BundleApiInvocation,
    ) -> BoxFuture<'a, Result<BundleApiResult, HostError>> {
        Box::pin(async move {
            self.invoke_api_with_offers(call)
                .await
                .map(|(reply, _)| reply)
        })
    }

    fn host_has_hook<'a>(
        &'a self,
        session: Option<SessionId>,
        point: &'a str,
    ) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            Ok(self
                .declared_hook_chain(session, point)
                .await?
                .declares(point))
        })
    }

    fn host_invoke_hook<'a>(
        &'a self,
        session: Option<SessionId>,
        point: &'a str,
        input: Value,
    ) -> BoxFuture<'a, Result<Option<Value>, HostError>> {
        Box::pin(async move {
            self.on_host(async move {
                Ok(self
                    .declared_hook_chain(session, point)
                    .await?
                    .invoke_declared_in(session, point, input)
                    .await)
            })
            .await
        })
    }
}

/// The session fence `lease` holds, when it is a claim on a session id in
/// [`hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS`].
fn lease_fence(lease: &BundleClaimLease) -> Option<ActorClaim> {
    if lease.bundle != hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS {
        return None;
    }
    Some(ActorClaim {
        actor_id: lease.resource_key.parse().ok()?,
        epoch: hya_native_v3_wire::domain::ActorEpoch::from_storage(lease.epoch),
        owner_run_id: serde_json::from_value(Value::String(lease.owner_id.clone())).ok()?,
    })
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
// Like `HostRuntime` above: the boxed future is built by an inherent fn.
impl crate::tool_loader::PreparedApi for AppHostRuntime {
    fn invoke<'life0, 'async_trait>(
        &'life0 self,
        call: BundleApiInvocation,
    ) -> BoxFuture<'async_trait, Result<crate::tool_loader::PreparedApiReply, HostError>>
    where
        'life0: 'async_trait,
    {
        self.invoke_prepared_api(call)
    }
}

#[cfg(unix)]
impl AppHostRuntime {
    fn invoke_prepared_api(
        &self,
        call: BundleApiInvocation,
    ) -> BoxFuture<'_, Result<crate::tool_loader::PreparedApiReply, HostError>> {
        Box::pin(self.invoke_api_with_offers(call))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::engine::{AgentCatalog, EventBus, RuntimeRegistry};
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
        let loaded = normal_host.global_config().await.unwrap();
        assert_eq!(loaded["references"]["docs"]["path"], "./docs");

        let (pure_host, _pure_engine) = build_host(true);
        let suppressed = pure_host.global_config().await.unwrap();
        assert_eq!(suppressed, Value::Null);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
    #[tokio::test]
    async fn catalog_reads_omit_native_payloads() {
        let prepared = hya_bundle::prepare::prepare_package(hya_bundle::BundleSource::new(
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
                name: AgentName::new(crate::engine::BARE_AGENT_ID),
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

        let reader = &host;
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
            name: AgentName::new(crate::engine::BARE_AGENT_ID),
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
            .complete(request.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(response.text, "handoff");
        let mut stream = host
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
