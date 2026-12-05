//! The engine state and round callbacks that drive the context kernel.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::provider::{
    CompletionRequest, ProviderRetryClass, http::RequestBodyCache, router::BatchEventStream,
};
use crate::tool::AgentDef;
use crate::tool::rewrite::RewriteCtx;
use hya_native_v3_wire::domain::{
    ActorClaim, AgentName, ConfigGeneration, Event, FinishReason, MessageId, ModelRef, PartId,
    PartProjection, Projection, SessionId, TokenUsage, ToolSchema,
};
use tokio_util::sync::CancellationToken;

use super::super::roots::SessionWorkspace;
use super::super::stream_governor::{Permit, Resource, StepReservation};
use super::super::stream_round::TurnEmit;
use super::super::{
    AgentSpec, SessionEngine, agent_roster, effective_agent_for_binding_with_sidecar_tools,
    session_workdir,
};
use super::hooks::{self as turn_hooks, OpenRequest, TurnHook};
use super::messages::{AttachmentData, prompt_digests, system_prompt};
use super::rewrite_host::{HostErrors, TurnLog, TurnModels, TurnTranscript, resolved_window};
use super::tool_gate::{GateCtx, ToolState, TurnToolGate};
use super::{RequestLineage, TurnExecution, TurnRebindInputs, TurnRoutes};
use crate::core_kernel::CoreError;
use crate::core_kernel::kernel::request::{RenderedTranscriptCache, RequestTokenEstimate};
use crate::core_kernel::kernel::{self, Failure, Harness, Round, ToolCall, ToolGate, View};
use crate::engine::TurnBinding;
use crate::engine::hooks::chat_params::ChatParamsEdits;
use crate::engine::hooks::{
    ChatParamsContext, HookChain, HookPoint, activation_hook_for, replace_activation_hooks,
};
use crate::engine::prompt::{
    PromptEnv, discover_context_files, render_environment_and_context, today,
};
use crate::engine::runtime_registry::CompiledResourceView;
use futures::future::BoxFuture;

impl SessionEngine {
    /// Admit a step, redeeming the reservation a client turn took before
    /// admitting its prompt.
    async fn admit_step(
        &self,
        reserved: Option<StepReservation>,
        depth: u32,
        cancel: &CancellationToken,
    ) -> Result<Permit, CoreError> {
        match reserved {
            Some(step) => self.stream_governor.redeem_step(step, cancel).await,
            None => {
                self.stream_governor
                    .admit_turn_resource(Resource::Step, depth, cancel)
                    .await
            }
        }
    }

    /// Admit a model stream through the stream governor. Used by both normal
    /// turn rounds and bare-mode compaction summarization.
    pub(in crate::engine::engine) async fn admit_model_stream(
        &self,
        depth: u32,
        cancel: &CancellationToken,
    ) -> Result<Permit, CoreError> {
        self.stream_governor
            .admit_turn_resource(Resource::Stream, depth, cancel)
            .await
    }

    /// Drive the streaming rounds of one turn activation on the kernel loop,
    /// then finish the assistant message, unless the turn was cancelled (the
    /// turn end closes it then).
    ///
    /// Round-boundary dynamic rebinding (Root turns only): after the first
    /// round, a Root activation checks the input and publication generations
    /// and rebinds when either changes. When the binding carries a different
    /// runtime generation, the round swaps in the fresh binding, a freshly
    /// compiled resource view (retaining the activation's sidecar tools), a
    /// refreshed agent roster, and a re-materialized agent prompt — so tools,
    /// hooks, skills, and agent definitions published mid-turn take effect at
    /// the next model call. The directory skill index stays in the initial
    /// context. Any rebind or
    /// recompilation failure is logged and ignored: the turn keeps the current
    /// generation and never dies from a rebind failure (fail-open). Bound and
    /// Resolved activations (subagents, Workflow members) pin their
    /// activation-time binding for the whole turn and never rebind.
    pub(super) async fn run_turn_rounds(
        &self,
        session: SessionId,
        message: MessageId,
        agent: &AgentSpec,
        execution: TurnExecution<'_>,
    ) -> Result<FinishReason, CoreError> {
        let TurnExecution {
            router,
            binding,
            resources,
            agents,
            cancel,
            apply_default_overlays,
            external_dirs,
            workspace,
            actor_claim,
            guidance,
            explicit_route,
            ran_known_tool,
            explicit_model,
            rebind,
            effort_fallback,
            user_call,
            step,
        } = execution;
        let projection = self.store.read_projection_shared(session).await?;
        let parent_session = projection.session.parent;
        let depth = match parent_session {
            Some(parent) => self.session_lineage(parent).await?.1 + 1,
            None => 0,
        };
        // Bind the policy before the first tool check, where lineage folds
        // would otherwise be charged to authorization on a cold session.
        self.tool_call_permission(
            &binding,
            session,
            &agent.name,
            external_dirs,
            &workspace,
            activation_hook_for(session).as_ref(),
        )
        .await?
        .generation();
        if let Some(user_call) = user_call {
            drop(projection);
            let _step = match self.admit_step(step, depth, cancel).await {
                Ok(permit) => permit,
                Err(CoreError::Cancelled) => return Ok(FinishReason::Cancelled),
                Err(error) => return Err(error),
            };
            let part = PartId::new();
            self.emit_batch_for_actor(
                actor_claim,
                session,
                vec![
                    Event::TurnBindingRecorded {
                        session,
                        message,
                        generation: binding.generation(),
                        system_sha256: String::new(),
                        tools_sha256: String::new(),
                    },
                    Event::StepStarted {
                        session,
                        message,
                        step: 0,
                        view: None,
                    },
                    Event::ToolInputStart {
                        session,
                        message,
                        part,
                        call: user_call.call,
                        name: user_call.name.clone(),
                    },
                ],
            )
            .await?;
            let mut tool_state = ToolState::default();
            let mut nested_engine = None;
            let mut gate = TurnToolGate {
                ctx: GateCtx {
                    engine: self,
                    session,
                    message,
                    binding: &binding,
                    resources: &resources,
                    agents: &agents,
                    agent,
                    external_dirs,
                    workspace: &workspace,
                    actor_claim,
                    guidance: &guidance,
                    cancel,
                    parent_session,
                    offered: &[],
                    depth,
                    own_call: true,
                },
                state: &mut tool_state,
                nested_engine: &mut nested_engine,
            };
            let result = gate
                .call(ToolCall {
                    part,
                    call: user_call.call,
                    name: user_call.name.as_str().to_string(),
                    input: user_call.input,
                    raw_input: None,
                })
                .await;
            if cancel.is_cancelled() {
                tool_state.shell_jobs.close();
                tool_state.shell_jobs.wait().await;
            }
            let (succeeded, error_text) = match result {
                Err(CoreError::Cancelled) if cancel.is_cancelled() => (false, None),
                other => other?,
            };
            let finish = if cancel.is_cancelled() {
                FinishReason::Cancelled
            } else if !succeeded {
                if let Some(err) = error_text {
                    *user_call
                        .error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(err);
                }
                FinishReason::Error
            } else {
                FinishReason::Stop
            };
            self.emit_for_actor(
                actor_claim,
                session,
                Event::StepFinished {
                    session,
                    message,
                    step: 0,
                    finish,
                    error: None,
                },
            )
            .await?;
            if finish != FinishReason::Cancelled {
                self.close_turn_message_with_tokens(
                    actor_claim,
                    session,
                    message,
                    finish,
                    None,
                    None,
                )
                .await?;
            }
            return Ok(finish);
        }
        let mut events = Vec::with_capacity(2);
        let workdir = session_workdir(agent, &projection);
        let initial_context = match &projection.session.initial_context {
            Some(text) => text.clone(),
            None => {
                let env = PromptEnv {
                    platform: std::env::consts::OS.to_string(),
                    date: today(),
                };
                let files = if self.pure_context {
                    Vec::new()
                } else {
                    discover_context_files(&workdir)
                };
                let mut text = render_environment_and_context(&env, &files);
                if let Some(skills) = resources.directory_skills_prompt_section() {
                    text.push('\n');
                    text.push_str(&skills);
                }
                events.push(Event::InitialContextRecorded {
                    session,
                    text: text.clone(),
                });
                text
            }
        };
        // The first round's model: the tool list depends on it.
        let initial_stable_id = projection
            .session
            .agent
            .as_ref()
            .unwrap_or(&agent.name)
            .as_str()
            .to_string();
        let model = self.requested_turn_model(
            &router,
            apply_default_overlays.then_some(&binding),
            &initial_stable_id,
            explicit_model,
            &projection,
            agent,
        );
        let projected_model = projection.session.model.clone();
        drop(projection);
        // Digests of the system prompt and tool list, recorded with the
        // binding at turn start and again whenever a round's differ.
        let tools = self
            .offered_tools(session, Some(&agent.name), &resources, depth, &model)
            .await;
        let system = system_prompt(
            agent,
            &workdir,
            Some(&initial_context),
            &tools,
            binding.tools(),
        );
        let prompt = RoundPrompt::new(
            binding.generation(),
            model.clone(),
            workdir,
            Some(initial_context),
            system,
            tools,
            &self.token_accounting,
        )?;
        let recorded_digests = prompt.digests.clone();
        events.push(Event::TurnBindingRecorded {
            session,
            message,
            generation: binding.generation(),
            system_sha256: recorded_digests.0.clone(),
            tools_sha256: recorded_digests.1.clone(),
        });
        self.emit_batch_for_actor(actor_claim, session, events)
            .await?;
        let emit = TurnEmit::new(self, actor_claim, session);
        let provider = Arc::clone(&router);
        let scope = kernel::Scope {
            watches: &self.workspace_watches,
            store: &self.store,
            emit: &emit,
            complete: Some(self),
            provider: &provider,
            session,
            message,
        };
        let mut harness = EngineHarness {
            engine: self,
            session,
            message,
            agent,
            binding,
            resources,
            agents,
            live_agent: agent.clone(),
            rebind,
            apply_default_overlays,
            explicit_model,
            entries: turn_hooks::entries(self, actor_claim, explicit_route, cancel),
            ran_known_tool,
            guidance,
            external_dirs,
            workspace,
            actor_claim,
            cancel,
            depth,
            recorded_digests,
            prompt,
            request_tokens: RequestTokenEstimate::default(),
            prompt_revision: 0,
            transcript: RenderedTranscriptCache::default(),
            request_bodies: RequestBodyCache::default(),
            transcript_changes: self.store.track_transcript(session),
            request_edits: ChatParamsEdits::default(),
            tool_state: ToolState::default(),
            nested_engine: None,
            root_session_cache: None,
            rounds: 0,
            reserved_step: step,
            step_permit: None,
            stream_permit: None,
            recovering_overload: false,
            routes: TurnRoutes::new(router),
            stable_id: initial_stable_id,
            projected_model,
            model,
            attachments: AttachmentData::new(),
            parent_session: None,
            offered: Vec::new(),
            retries: 0,
            serving_model: None,
            reasoning_tokens: None,
            empty_turns: 0,
            output_tokens: None,
            last_finish: None,
            total_tokens: None,
            effort_fallback,
        };
        let outcome = kernel::drive(&scope, &mut harness, cancel).await;
        if cancel.is_cancelled() {
            harness.tool_state.shell_jobs.close();
            harness.tool_state.shell_jobs.wait().await;
        }
        let finish = outcome?;
        if finish != FinishReason::Cancelled {
            self.close_turn_message_with_tokens(
                actor_claim,
                session,
                message,
                finish,
                None,
                harness.total_tokens,
            )
            .await?;
        }
        Ok(finish)
    }
}

/// One turn's state across the kernel's rounds.
struct EngineHarness<'a> {
    ran_known_tool: Option<&'a mut bool>,
    engine: &'a SessionEngine,
    session: SessionId,
    message: MessageId,
    /// The activation's agent spec; the round's model falls back to its model.
    agent: &'a AgentSpec,
    // The live runtime; a round-boundary rebind replaces these four.
    binding: TurnBinding,
    resources: Arc<CompiledResourceView>,
    agents: Arc<[AgentDef]>,
    live_agent: AgentSpec,
    /// Present for Root activations only.
    rebind: Option<TurnRebindInputs<'a>>,
    apply_default_overlays: bool,
    explicit_model: Option<&'a ModelRef>,
    entries: Vec<Box<dyn TurnHook + 'a>>,
    guidance: Option<Arc<str>>,
    external_dirs: &'a [PathBuf],
    workspace: Arc<SessionWorkspace>,
    actor_claim: Option<&'a ActorClaim>,
    cancel: &'a CancellationToken,
    depth: u32,
    /// Prompt digests last recorded in `TurnBindingRecorded`.
    recorded_digests: (String, String),
    prompt: RoundPrompt,
    request_tokens: RequestTokenEstimate,
    prompt_revision: u64,
    transcript: RenderedTranscriptCache,
    request_bodies: RequestBodyCache,
    transcript_changes: crate::store::TranscriptChanges,
    request_edits: ChatParamsEdits,
    tool_state: ToolState,
    /// Engine handle for nested tool calls, cloned once per turn on first use.
    nested_engine: Option<Arc<SessionEngine>>,
    /// Root of this session's spawn tree, resolved on first hook use.
    root_session_cache: Option<SessionId>,
    /// Rounds collected so far.
    rounds: u32,
    reserved_step: Option<StepReservation>,
    step_permit: Option<Permit>,
    stream_permit: Option<Permit>,
    recovering_overload: bool,
    // Retained from round preparation through retries and served-route accounting.
    routes: TurnRoutes,
    // Last session selection key for the retained router and binding.
    stable_id: String,
    projected_model: Option<ModelRef>,
    model: ModelRef,
    attachments: AttachmentData,
    parent_session: Option<SessionId>,
    /// Tool schemas the round's request offered.
    offered: Vec<ToolSchema>,
    /// Retries of the current round.
    retries: usize,
    serving_model: Option<ModelRef>,
    reasoning_tokens: Option<u64>,
    empty_turns: usize,
    output_tokens: Option<u64>,
    last_finish: Option<FinishReason>,
    total_tokens: Option<TokenUsage>,
    effort_fallback: super::super::TurnEffortFallback,
}

struct RoundPrompt {
    generation: ConfigGeneration,
    model: ModelRef,
    workdir: PathBuf,
    initial_context: Option<String>,
    system: String,
    // Empty when the unchanged schemas are already in the last round's offered set.
    tools: Option<Vec<ToolSchema>>,
    digests: (String, String),
    overhead_tokens: usize,
}

impl RoundPrompt {
    fn new(
        generation: ConfigGeneration,
        model: ModelRef,
        workdir: PathBuf,
        initial_context: Option<String>,
        system: String,
        tools: Vec<ToolSchema>,
        accounting: &hya_native_v3_wire::domain::context_tokens::TokenAccounting,
    ) -> Result<Self, CoreError> {
        let digests = prompt_digests(&system, &tools)?;
        let overhead_tokens = accounting.estimate_request(
            &[],
            Some(&system),
            &tools,
            hya_native_v3_wire::domain::context::ReasoningReplayPolicy::None,
        );
        Ok(Self {
            generation,
            model,
            workdir,
            initial_context,
            system,
            tools: Some(tools),
            digests,
            overhead_tokens,
        })
    }
}

impl EngineHarness<'_> {
    fn refresh_transcript(&mut self, projection: &Projection) {
        let changes = self
            .transcript
            .seq()
            .and_then(|seq| self.transcript_changes.take(seq, projection.last_seq));
        self.transcript.update(
            &self.live_agent.name,
            projection,
            &self.model,
            &self.attachments,
            changes.as_deref(),
        );
        self.request_bodies
            .invalidate_from(self.transcript.unchanged_prefix());
    }

    async fn prepare_prompt(&mut self, projection: &Projection) -> Result<(), CoreError> {
        let workdir = projection
            .session
            .workdir
            .as_deref()
            .map_or(self.live_agent.workdir.as_path(), Path::new);
        let initial_context = projection.session.initial_context.as_deref();
        let generation = self.binding.generation();
        let key_matches = self.prompt.generation == generation
            && self.prompt.model == self.model
            && self.prompt.workdir == workdir
            && self.prompt.initial_context.as_deref() == initial_context;
        // A hook can consult live session state independently of the binding.
        if key_matches
            && !self
                .engine
                .process_hooks()
                .handles(HookPoint::ToolVisibility)
            && !activation_hook_for(self.session)
                .is_some_and(|hooks| hooks.handles(HookPoint::ToolVisibility))
        {
            return Ok(());
        }
        let tools = self
            .engine
            .offered_tools(
                self.session,
                Some(&self.live_agent.name),
                &self.resources,
                self.depth,
                &self.model,
            )
            .await;
        if key_matches && tools == self.prompt.tools.as_deref().unwrap_or(&self.offered) {
            return Ok(());
        }
        let system = system_prompt(
            &self.live_agent,
            workdir,
            initial_context,
            &tools,
            self.binding.tools(),
        );
        self.prompt_revision += 1;
        self.prompt = RoundPrompt::new(
            generation,
            self.model.clone(),
            workdir.to_owned(),
            initial_context.map(str::to_owned),
            system,
            tools,
            &self.engine.token_accounting,
        )?;
        Ok(())
    }

    /// Swap in a new runtime generation when the registry has one.
    async fn rebind(
        &mut self,
        projection: &Projection,
        provider_changed: bool,
    ) -> Result<bool, CoreError> {
        let Some(inputs) = &mut self.rebind else {
            return Ok(false);
        };
        let engine = self.engine;
        let session = self.session;
        let fresh = match engine
            .rebind_round_catalog(
                &self.binding,
                &mut inputs.catalog_input_generation,
                projection,
                &self.routes.router,
                provider_changed,
            )
            .await
        {
            Ok(None) => return Ok(false),
            Ok(Some(fresh)) if fresh.generation() != self.binding.generation() => fresh,
            Ok(Some(fresh)) => {
                self.binding = fresh;
                return Ok(true);
            }
            Err(error) => {
                tracing::warn!(
                    session = %session,
                    %error,
                    "round rebind failed; keeping the current runtime generation"
                );
                return Ok(false);
            }
        };
        // Mirror the Root activation compile path: agent_base resolution,
        // guidance layer, skills prompt, sidecar tools retained, plus a fresh
        // spawn roster.
        let stable_id = self.stable_id.as_str();
        let rematerialized = effective_agent_for_binding_with_sidecar_tools(
            inputs.base_agent,
            stable_id,
            &fresh,
            self.guidance.as_deref(),
            &inputs.sidecar_tools,
        )
        .and_then(|(materialized, compiled)| {
            agent_roster(&fresh, stable_id).map(|roster| (materialized, compiled, roster))
        });
        let (materialized, compiled, roster) = match rematerialized {
            Ok(rematerialized) => rematerialized,
            Err(error) => {
                tracing::warn!(
                    session = %session,
                    %error,
                    "round rebind failed to recompile resources; keeping the current runtime generation"
                );
                return Ok(false);
            }
        };
        tracing::info!(
            session = %session,
            generation = ?fresh.generation(),
            "round rebind applied a new runtime generation"
        );
        let mut hooks = fresh.bundle_hooks_for_agent(stable_id);
        if let Some(sidecar_hooks) = &inputs.sidecar_hooks {
            hooks.extend(sidecar_hooks.entries().iter().cloned());
        }
        let hooks = (!hooks.is_empty()).then(|| Arc::new(HookChain::new(hooks)));
        self.agents = engine
            .annotate_agent_efforts_with(
                roster,
                Some(&fresh),
                Some((session, &mut self.effort_fallback)),
            )
            .await?;
        engine
            .tool_call_permission(
                &fresh,
                session,
                &materialized.name,
                self.external_dirs,
                &self.workspace,
                hooks.as_ref(),
            )
            .await?
            .generation();
        self.binding = fresh;
        self.live_agent = materialized;
        self.resources = compiled;
        replace_activation_hooks(session, hooks);
        Ok(true)
    }
}

impl ToolGate for EngineHarness<'_> {
    fn begin_step(
        &mut self,
        step: u32,
        mixed_order: Option<Vec<hya_native_v3_wire::domain::ToolCallId>>,
    ) {
        self.tool_gate().begin_step(step, mixed_order);
    }

    fn end_step<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move { self.tool_gate().end_step().await })
    }

    fn halt_step(&self) -> bool {
        self.done()
    }

    fn execute_step<'a>(
        &'a mut self,
        calls: Vec<ToolCall>,
        before: Vec<Event>,
        last_batch: bool,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.tool_gate()
                .execute_step(calls, before, last_batch)
                .await
        })
    }
}

impl EngineHarness<'_> {
    fn tool_gate(&mut self) -> TurnToolGate<'_> {
        TurnToolGate {
            ctx: GateCtx {
                engine: self.engine,
                session: self.session,
                message: self.message,
                binding: &self.binding,
                resources: &self.resources,
                agents: &self.agents,
                agent: &self.live_agent,
                external_dirs: self.external_dirs,
                workspace: &self.workspace,
                actor_claim: self.actor_claim,
                guidance: &self.guidance,
                cancel: self.cancel,
                parent_session: self.parent_session,
                offered: &self.offered,
                depth: self.depth,
                own_call: false,
            },
            state: &mut self.tool_state,
            nested_engine: &mut self.nested_engine,
        }
    }
}

impl Harness for EngineHarness<'_> {
    /// Prepare the runtime and reduce context before the next model call.
    fn before_round<'a>(
        &'a mut self,
        projection: &'a Projection,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async move {
            self.step_permit = None;
            let overloaded = std::mem::take(&mut self.tool_state.overloaded);
            if overloaded && self.recovering_overload {
                return Err(crate::tool::ToolError::Overloaded(
                    "leaf tool capacity remains exhausted".into(),
                )
                .into());
            }
            self.recovering_overload = overloaded;
            if overloaded {
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => return Err(CoreError::Cancelled),
                    () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                }
            }
            self.step_permit = Some(
                self.engine
                    .admit_step(self.reserved_step.take(), self.depth, self.cancel)
                    .await?,
            );
            self.tool_state.defer_notices = false;
            let engine = self.engine;
            for entry in &mut self.entries {
                entry.before_round().await?;
            }
            if activation_hook_for(self.session).is_some_and(|hooks| !hooks.is_healthy()) {
                return Err(CoreError::Cancelled);
            }
            let stable_id = projection
                .session
                .agent
                .as_ref()
                .unwrap_or(&self.agent.name)
                .as_str();
            let changed_agent = self.stable_id != stable_id;
            if changed_agent {
                self.stable_id = stable_id.to_owned();
            }
            let mut refresh_model =
                changed_agent || self.projected_model != projection.session.model;
            if self.rounds > 0 {
                let provider_changed = self.routes.update(engine.provider_router());
                refresh_model |=
                    self.rebind(projection, provider_changed).await? || provider_changed;
            }
            if refresh_model {
                self.projected_model.clone_from(&projection.session.model);
                self.model = engine.requested_turn_model(
                    &self.routes.router,
                    self.apply_default_overlays.then_some(&self.binding),
                    &self.stable_id,
                    self.explicit_model,
                    projection,
                    self.agent,
                );
            }
            self.parent_session = projection.session.parent;
            engine
                .attachment_data(self.session, projection, &mut self.attachments)
                .await?;
            self.prepare_prompt(projection).await?;
            let route = self.routes.resolve(&self.model);
            let window = route
                .as_deref()
                .map(|r| resolved_window(r, engine.compact_max_context));
            self.refresh_transcript(projection);
            let errors = HostErrors::default();
            let log = TurnLog {
                engine,
                actor_claim: self.actor_claim,
                errors: &errors,
            };
            let transcript = TurnTranscript {
                agent: &self.live_agent,
                model: &self.model,
                attachments: &self.attachments,
            };
            let models = TurnModels {
                engine,
                depth: self.depth,
                router: &self.routes.router,
                resolved: Some((&self.model, route.as_deref())),
                cancel: Some(self.cancel),
                errors: &errors,
            };
            let todo_offered = todo_is_offered(self.prompt.tools.as_deref(), &self.offered);
            let cx = RewriteCtx {
                session: self.session,
                message: self.message,
                model: &self.model,
                projection,
                window,
                overhead_tokens: self.prompt.overhead_tokens,
                pressure: None,
                workdir: &self.prompt.workdir,
                token_accounting: engine.token_accounting.mode(),
                log: &log,
                transcript: &transcript,
                models: Some(&models),
                hooks: Some(engine),
                todo_offered,
            };
            kernel::before_round_cached(cx, self.binding.rewriters(), &self.transcript)
                .await
                .map_err(|error| errors.into_error(error))
        })
    }

    fn request<'a, 'b>(
        &'a mut self,
        view: &'a View<'b>,
    ) -> BoxFuture<'a, Result<CompletionRequest, CoreError>> {
        Box::pin(async move {
            let engine = self.engine;
            let session = self.session;
            // Resolved every round, so a preference saved mid-session applies to
            // the next request without a restart. `live_agent.reasoning` is the
            // Agent's authored effort; the user's per-Agent choices outrank it.
            let effort = engine
                .effective_effort_with(
                    self.routes
                        .resolve(&self.model)
                        .and_then(|route| route.reasoning_default()),
                    &self.model,
                    Some(&self.stable_id),
                    self.live_agent.reasoning,
                    Some(&self.binding),
                    Some((session, &mut self.effort_fallback)),
                )
                .await?
                .effort;
            // A compaction extension can change the projection after preparation.
            self.prepare_prompt(view.projection).await?;
            if self.prompt.digests != self.recorded_digests {
                engine
                    .emit_turn_binding(
                        self.actor_claim,
                        session,
                        self.message,
                        &self.binding,
                        &self.prompt.digests,
                    )
                    .await?;
                self.recorded_digests.clone_from(&self.prompt.digests);
            }
            if self.transcript.seq() != Some(view.projection.last_seq) {
                self.refresh_transcript(view.projection);
            }
            let mut request = kernel::request::request_with_messages(
                &self.prompt.system,
                self.prompt
                    .tools
                    .take()
                    .unwrap_or_else(|| std::mem::take(&mut self.offered)),
                &self.model,
                self.transcript.take_messages(),
                effort,
            );
            if let Some(hooks) = engine
                .active_hook_dispatcher(session)
                .filter(|hooks| hooks.handles(HookPoint::ChatParams))
            {
                let root_session = engine
                    .request_root_session(session, &mut self.root_session_cache)
                    .await;
                self.request_edits = hooks
                    .chat_params_with_edits(
                        ChatParamsContext {
                            session,
                            root_session,
                            agent: Some(AgentName::new(self.stable_id.as_str())),
                            message: self.message,
                        },
                        &mut request,
                    )
                    .await;
            }
            let same_prompt = !self.request_edits.untracked
                && self.request_edits.tools.is_none()
                && request.system.as_deref() == Some(self.prompt.system.as_str());
            self.request_tokens = self.transcript.request_tokens(
                &request,
                self.request_edits
                    .unchanged_messages(request.messages.len()),
                same_prompt.then_some(self.prompt.overhead_tokens),
            );
            self.request_bodies.begin_request(
                self.request_edits
                    .unchanged_messages(request.messages.len())
                    .unwrap_or(0),
                (!self.request_edits.untracked && self.request_edits.tools.is_none())
                    .then_some(self.prompt_revision),
            );
            Ok(request)
        })
    }

    fn request_sha256(&mut self, request: &CompletionRequest) -> Result<String, CoreError> {
        let edits = &self.request_edits;
        self.transcript.request_sha256(
            request,
            (!edits.untracked && edits.tools.is_none()).then_some(self.prompt_revision),
            edits
                .unchanged_messages(request.messages.len())
                .unwrap_or(0),
        )
    }

    fn reclaim_request(&mut self, request: CompletionRequest) {
        let mut edits = std::mem::take(&mut self.request_edits);
        self.request_bodies.invalidate_from(
            edits
                .unchanged_messages(request.messages.len())
                .unwrap_or(0),
        );
        self.prompt.tools = edits.tools.take();
        if edits.untracked {
            // A process hook may have edited the lent buffers in place.
            self.transcript = RenderedTranscriptCache::default();
            if self.prompt.tools.is_none() {
                self.prompt_revision += 1;
                self.prompt.overhead_tokens = self.engine.token_accounting.estimate_request(
                    &[],
                    Some(&self.prompt.system),
                    &request.tools,
                    hya_native_v3_wire::domain::context::ReasoningReplayPolicy::None,
                );
            }
        } else {
            self.transcript
                .reclaim_messages(edits.restore_messages(request.messages));
        }
        self.offered = request.tools;
    }

    fn open<'a>(
        &'a mut self,
        request: &'a mut CompletionRequest,
    ) -> BoxFuture<'a, Result<Option<(BatchEventStream, ModelRef)>, CoreError>> {
        Box::pin(async move {
            let engine = self.engine;
            let (session, message) = (self.session, self.message);
            let cancel = self.cancel;
            if self.step_permit.is_none() {
                self.step_permit = Some(
                    engine
                        .admit_step(self.reserved_step.take(), self.depth, cancel)
                        .await?,
                );
            }
            self.stream_permit = Some(engine.admit_model_stream(self.depth, cancel).await?);
            for entry in &mut self.entries {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Ok(None),
                    result = entry.before_open() => result?,
                }
            }
            let mut input = OpenRequest {
                routes: &mut self.routes,
                request,
                body_cache: &mut self.request_bodies,
                tokens: &mut self.request_tokens,
                session,
                message,
            };
            let open = async {
                for entry in &mut self.entries {
                    if let Some(opened) = entry.open(&mut input).await? {
                        return Ok(opened);
                    }
                }
                if let Some(model) = &self.serving_model {
                    return Ok((
                        engine.stream_model_candidate(&mut input, model).await?,
                        model.clone(),
                    ));
                }
                Ok(engine
                    .stream_with_model_fallback(
                        &mut input,
                        RequestLineage {
                            agent: self.stable_id.as_str(),
                            root_session_cache: &mut self.root_session_cache,
                        },
                    )
                    .await?)
            };
            let opened = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(None),
                opened = open => opened,
            };
            match opened {
                Ok((stream, model)) => {
                    self.serving_model = Some(model.clone());
                    Ok(Some((stream, model)))
                }
                Err(_) if cancel.is_cancelled() => Ok(None),
                Err(error) => Err(error),
            }
        })
    }

    fn failed<'a>(&'a mut self, failure: &'a Failure) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async move {
            self.stream_permit = None;
            self.step_permit = None;
            if self.cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let deadline = crate::tool::deadline::current();
            let mut retry = self
                .engine
                .round_retry_waits
                .get(self.retries)
                .copied()
                .filter(|&wait| {
                    !failure.saw_tool_call
                        && is_retryable_round_error(failure)
                        && !self.cancel.is_cancelled()
                        && deadline
                            .is_none_or(|d| d.remaining().saturating_sub(d.final_window()) > wait)
                });
            for entry in &mut self.entries {
                entry.failed(failure, &mut retry)?;
            }
            if self.cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if let Some(wait) = retry {
                if failure.step_started {
                    let session = self.session;
                    let message = self.message;
                    let discarded: Vec<_> = self
                        .engine
                        .store
                        .with_projection(session, |projection| {
                            projection
                                .session
                                .messages
                                .iter()
                                .find(|row| row.id == message)
                                .and_then(|row| row.parts.get(row.last_step_start?..))
                                .unwrap_or_default()
                                .iter()
                                .map(|part| Event::PartDeleted {
                                    session,
                                    message,
                                    part: part.id(),
                                })
                                .collect()
                        })
                        .await?;
                    if !discarded.is_empty() {
                        self.engine
                            .emit_batch_for_actor(self.actor_claim, session, discarded)
                            .await?;
                    }
                }
                self.retries += 1;
                tracing::warn!(name: "round_retry", session = %self.session, retry = self.retries, error = %failure.error,
                "provider round failed; waiting {wait:?} before retry");
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => {}
                    () = tokio::time::sleep(wait) => {}
                }
                if self.cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                if deadline.is_none_or(|d| d.stage() < crate::tool::deadline::Stage::Final) {
                    return Ok(true);
                }
                for entry in &mut self.entries {
                    entry.failed(failure, &mut None)?;
                }
            }
            Ok(false)
        })
    }

    fn collected<'a>(&'a mut self, round: &'a Round) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.stream_permit = None;
            if let Some(ran) = self.ran_known_tool.as_deref_mut()
                && !*ran
            {
                *ran = round.tool_calls.iter().any(|call| {
                    [kernel::tools::REWRITE, kernel::tools::TODO].contains(&call.name.as_str())
                        || self.resources.resolve_tool(&call.name).is_some()
                });
            }
            for entry in &mut self.entries {
                entry.collected()?;
            }
            self.serving_model = None;
            self.reasoning_tokens = round.tokens.map(|tokens| tokens.reasoning);
            self.last_finish = Some(round.finish);
            self.output_tokens = round.tokens.map(|tokens| tokens.output);
            if !round.tool_calls.is_empty() {
                self.empty_turns = 0;
            }
            if let Some(tokens) = round.tokens {
                self.total_tokens
                    .get_or_insert_with(TokenUsage::default)
                    .add(tokens);
            }
            self.retries = 0;
            self.rounds += 1;
            Ok(())
        })
    }

    fn before_end<'a>(&'a mut self) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async move {
            let projection = self
                .engine
                .store
                .read_projection_shared(self.session)
                .await?;
            let parts = projection
                .session
                .messages
                .iter()
                .find(|row| row.id == self.message)
                .and_then(|row| row.parts.get(row.last_step_start.unwrap_or(0)..))
                .unwrap_or_default();
            if parts.iter().any(
                |part| matches!(part, PartProjection::Text { text, .. } if !text.trim().is_empty()),
            ) {
                self.empty_turns = 0;
                return Ok(false);
            }
            let has_reasoning = parts
            .iter()
            .any(|part| matches!(part, PartProjection::Reasoning { text, .. } if !text.trim().is_empty()))
            || self.reasoning_tokens.is_some_and(|n| n > 0);
            if (!has_reasoning && self.last_finish != Some(FinishReason::Length))
                || self.empty_turns >= kernel::EMPTY_TURN_NOTICES
                || self.cancel.is_cancelled()
                || crate::tool::deadline::current()
                    .is_some_and(|d| d.stage() >= crate::tool::deadline::Stage::Final)
            {
                return Ok(false);
            }
            self.empty_turns += 1;
            let events = kernel::empty_turn_events(self.session, parts, self.output_tokens);
            self.engine
                .emit_batch_for_actor(self.actor_claim, self.session, events)
                .await?;
            Ok(true)
        })
    }

    fn done(&self) -> bool {
        self.tool_state.done
    }

    fn deadline_delivery_tool(&self) -> Result<Option<&str>, CoreError> {
        Ok(turn_hooks::delivery_tool(&self.resources, &self.offered))
    }

    fn compact_max_context(&self) -> u32 {
        self.engine.compact_max_context
    }

    fn served_route(
        &self,
        model: &ModelRef,
    ) -> Option<(
        hya_native_v3_wire::domain::context::ReasoningReplayPolicy,
        bool,
    )> {
        self.routes
            .resolved
            .get(model)?
            .as_ref()
            .map(|route| (route.reasoning_replay_policy(), route.sends_tool_images()))
    }
}

fn todo_is_offered(prepared: Option<&[ToolSchema]>, offered: &[ToolSchema]) -> bool {
    prepared
        .unwrap_or(offered)
        .iter()
        .any(|tool| tool.name.as_str() == crate::core_kernel::kernel::tools::TODO)
}

fn is_retryable_round_error(failure: &Failure) -> bool {
    let CoreError::Provider(error) = &failure.error else {
        return false;
    };
    match error.retry_class() {
        ProviderRetryClass::Transient => true,
        ProviderRetryClass::InterruptedBody | ProviderRetryClass::TruncatedBody => {
            !failure.saw_text
        }
        ProviderRetryClass::Terminal => false,
    }
}

#[cfg(test)]
mod todo_offered_tests {
    use super::todo_is_offered;

    #[test]
    fn todo_is_offered_prefers_prepared_tools_over_previous_request_tools() {
        let todo = vec![crate::core_kernel::kernel::tools::todo_schema()];
        let empty = Vec::new();
        // Round 0: prepared tools contain todo while previous request tools are empty.
        assert!(todo_is_offered(Some(&todo), &empty));
        // Visibility change: prepared tools dropped todo while previous request still had it.
        assert!(!todo_is_offered(Some(&empty), &todo));
        // Unchanged later round: prepared is None, fall back to previous request tools.
        assert!(todo_is_offered(None, &todo));
        assert!(!todo_is_offered(None, &empty));
    }
}
