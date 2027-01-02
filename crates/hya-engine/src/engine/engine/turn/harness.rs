//! Own the state of the kernel loop from the first prompt to the last provider round.
//! The caller owns admission, the sidecar lifetime and cancellation on sidecar loss.
use super::super::{
    AgentSpec, SessionEngine,
    agents::{agent_roster, effective_agent_for_binding_with_sidecar_tools},
    effort::{EffortIntent, TurnEffortFallback},
    lineage::session_workdir,
    stream_governor::{Permit, StepReservation},
    stream_round::TurnEmit,
};
use super::{
    exec::{GateCtx, ToolState, TurnToolGate},
    invocation::TurnContext,
    messages::{self, binding_recorded},
    model_selection::{ModelSource, TurnModel},
    reasoning::{self, Choice},
    rewrite_host,
    routes::{
        ExplicitTurnRoute, TurnRoutes, can_advance, can_failover_account, check_request,
        classify_attempt_error, core_route_failure_class, provider_route_failure_class,
    },
    tool_selection::SelectedTools,
};
use crate::core_kernel::CoreError;
use crate::core_kernel::kernel::effort_fallback::{
    EffortLimits, is_unsupported_effort_error, split_effort, with_effort,
};
use crate::core_kernel::kernel::request::{
    RenderedTranscriptCache, RequestTokenEstimate,
    context::{ContextEdits, ContextRequest},
};
use crate::core_kernel::kernel::{self, Failure, Harness, Round, ToolCall, ToolGate, View};
use crate::engine::RuntimeGeneration;
use crate::engine::hooks::chat_params::ChatParamsEdits;
use crate::engine::hooks::{
    ChatParamsContext, HookChain, HookPoint, NativeProviderAccountSelectInput,
    NativeProviderAttemptError, NativeProviderAttemptObservation, activation_hook_for,
    replace_activation_hooks,
};
use crate::engine::prompt::{
    PromptEnv, discover_context_files_async, render_environment_and_context, today,
};
use crate::modules::{
    BuiltinRetry, ModuleError, RetryDecision, RetryFailure, RetryInput, RetryPolicy as _,
};
use crate::provider::{
    CompletionRequest, ProviderError, ReasoningEffort, RequestBodyCache,
    router::{BatchEventStream, CompletionRequestView},
};
use crate::tool::deadline::{self, Stage};
use crate::tool::{ResolvedTool, ToolError, rewrite::RewriteCtx};
use futures::future::BoxFuture;
use hya_domain::domain::context::ReasoningReplayPolicy;
use hya_domain::domain::{
    AgentName, ConfigGeneration, Event, EventSeq, FinishReason, Message, MessageId, ModelRef,
    PartProjection, Projection, Role, SessionId, TokenUsage, ToolCallId, ToolSchema,
};
use std::{
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

mod routing;

const ACCOUNT_FAILOVER_MAX_ATTEMPTS: usize = 8;
const SELECTOR_WRITE_ATTEMPTS: usize = 8;

pub(super) struct RoundStart<'a> {
    pub(super) selection: TurnModel,
    pub(super) tc: Arc<TurnContext>,
    pub(super) base_agent: &'a AgentSpec,
    pub(super) rebind: Option<RebindState<'a>>,
    pub(super) explicit_model: Option<&'a ModelRef>,
    pub(super) explicit_route: Option<&'a ExplicitTurnRoute>,
    pub(super) ran_known_tool: Option<&'a mut bool>,
    pub(super) reserved_step: Option<StepReservation>,
    pub(super) effort_fb: TurnEffortFallback,
    pub(super) turn_gen: &'a RuntimeGeneration,
}

impl SessionEngine {
    pub(super) async fn drive_rounds(
        &self,
        start: RoundStart<'_>,
        proj: Arc<Projection>,
    ) -> Result<FinishReason, CoreError> {
        let RoundStart {
            selection,
            tc,
            base_agent,
            rebind,
            explicit_model,
            explicit_route,
            ran_known_tool,
            reserved_step,
            effort_fb,
            turn_gen,
        } = start;
        let (session, message) = (tc.session, tc.message);
        let actor = tc.actor_claim;
        let actor_claim = actor.as_ref();
        let cancel = tc.cancel.clone();
        let parent_session = proj.session.parent;
        let router = Arc::clone(turn_gen.provider_router());
        let (mut evs, workdir) = (Vec::with_capacity(2), session_workdir(&tc.agent, &proj));
        let init_ctx = match &proj.session.initial_context {
            Some(t) => t.clone(),
            None => {
                let env = PromptEnv {
                    platform: std::env::consts::OS.to_string(),
                    date: today(),
                };
                let files = if self.pure_context {
                    Vec::new()
                } else {
                    discover_context_files_async(workdir.clone()).await
                };
                let mut text = render_environment_and_context(&env, &files);
                // The actions profile cannot call the skill tool. Keep the
                // environment and project files, omit the unusable catalog.
                if self.action_mode.is_none()
                    && let Some(sk) = tc.resources.directory_skills_prompt_section()
                {
                    text.push('\n');
                    text.push_str(&sk);
                }
                evs.push(Event::InitialContextRecorded {
                    session,
                    text: text.clone(),
                });
                text
            }
        };
        let stable_id = proj
            .session
            .agent
            .as_ref()
            .unwrap_or(&tc.agent.name)
            .as_str()
            .to_string();
        let model = &selection.model;
        let projected_model = proj.session.model.clone();
        let projected_role = proj.session.model_role.clone();
        let prompt_context = PromptContext {
            initial: Some(init_ctx),
            instructions: proj.session.instructions.clone(),
        };
        drop(proj);
        let mut tool_view = None;
        let tools = tc
            .tools_for_prompt(model, &mut tool_view, 0)
            .await?
            .ok_or_else(|| CoreError::Invalid("missing initial tools".into()))?;
        let system = messages::system_prompt(
            &tc,
            &workdir,
            prompt_context.instructions.as_deref(),
            prompt_context.initial.as_deref(),
            &tools,
        );
        let prompt = RoundPrompt::new(
            &tc,
            model.clone(),
            workdir,
            prompt_context,
            system,
            tools,
            tool_view.as_deref(),
        )?;
        let recorded_digests = prompt.digests.clone();
        evs.push(binding_recorded(
            session,
            message,
            tc.binding.generation(),
            recorded_digests.clone(),
        ));
        tc.emit_batch(evs).await?;
        let (emit, provider) = (
            TurnEmit::new(self, actor_claim, session),
            Arc::clone(&router),
        );
        let mut scope = kernel::Scope {
            store: self.store(),
            emit: &emit,
            complete: Some(self),
            provider: provider.as_ref(),
            session,
            message,
        };
        let mut h = EngineHarness {
            tc,
            base_agent,
            rebind,
            explicit_model,
            explicit_route,
            ran_known_tool,
            recorded_digests,
            tool_view,
            prompt,
            transcript_changes: self.store.track_transcript(session),
            reserved_step,
            routes: TurnRoutes::new(router),
            compact_max_context: turn_gen.compact_max_context(),
            stable_id,
            projected_model,
            projected_role,
            selection,
            effort_fb,
            s: HarnessState {
                parent_session,
                ..HarnessState::default()
            },
        };
        let out = loop {
            let finish = match kernel::drive(&scope, &mut h, &cancel).await {
                Ok(finish) => finish,
                Err(e) => break Err(e),
            };
            let Some(inbox) = h.tc.steering.clone() else {
                break Ok(finish);
            };
            if matches!(
                finish,
                FinishReason::Cancelled | FinishReason::Error | FinishReason::Refusal
            ) {
                break Ok(finish);
            }
            // A detached operation must not reserve model capacity while we
            // wait for either its completion or another user correction.
            h.s.stream_permit = None;
            h.s.step_permit = None;
            let Some((writer, batch)) = inbox.next(&cancel).await else {
                break Ok(if cancel.is_cancelled() {
                    FinishReason::Cancelled
                } else {
                    finish
                });
            };
            // Steering can change eligibility before the next assistant is recorded.
            let refresh = async {
                let current = self.store.read_projection_core(session).await?;
                let needs_image = batch
                    .inputs
                    .iter()
                    .any(|input| !input.attachments.is_empty())
                    || messages::attachment_blobs(&current).next().is_some();
                h.refresh_model(&current, needs_image).await
            }
            .await;
            if let Err(e) = refresh {
                batch.acknowledge(inbox.turn, Err(e.clone()));
                break Err(e);
            }
            let next = MessageId::new();
            // Leave the message lock free during the driver call.
            let checkpoints = if self.visitor.is_some() {
                Ok(Vec::new())
            } else {
                super::super::workspace::segment_checkpoints(
                    &h.binding,
                    session,
                    scope.message,
                    next,
                    &cancel,
                )
                .await
            };
            let guard = self.turn_gate.message_guard(session).await;
            if cancel.is_cancelled() {
                batch.withdraw();
                break Ok(FinishReason::Cancelled);
            }
            let checkpoints = checkpoints.unwrap_or_else(|e| {
                // The segment must still switch. An unmatched start blocks restoration.
                tracing::warn!(%session, "workspace checkpoint failed: {e}");
                Vec::new()
            });
            // A single journal transaction closes the prior segment, links
            // the inputs and opens its successor. Never splice a user item
            // between an assistant tool call and the corresponding result.
            let mut events = vec![Event::MessageFinished {
                session,
                message: scope.message,
                role: Role::Assistant,
                finish: FinishReason::ToolCalls,
                cause: None,
                tokens: h.s.total_tokens,
            }];
            let blobs = batch.events(session, inbox.turn, Some(next), &mut events);
            events.push(Event::MessageStarted {
                session,
                message: next,
                role: Role::Assistant,
                agent: Some(h.agent.name.clone()),
                model: Some(h.selection.model.clone()),
            });
            events.extend(checkpoints);
            events.push(binding_recorded(
                session,
                next,
                h.binding.generation(),
                h.prompt.digests.clone(),
            ));
            let committed = if blobs.is_empty() {
                self.commit_events(actor_claim, session, events).await
            } else {
                self.store
                    .append_events_with_blobs(session, &blobs, events)
                    .await
                    .map_err(CoreError::from)
            };
            let envs = match committed {
                Ok(envs) => envs,
                Err(e) => {
                    batch.acknowledge(inbox.turn, Err(e.clone()));
                    break Err(e);
                }
            };
            {
                let mut state = super::super::locks::lock(&self.turn_gate.state);
                if let Some(turn) = state.active.get_mut(&session) {
                    turn.message = Some(next);
                }
            }
            drop(guard);
            drop(writer);
            batch.acknowledge(inbox.turn, Ok(()));
            self.emit_committed(envs).await;
            scope.message = next;
            Arc::make_mut(&mut h.tc).message = next;
            h.recorded_digests.clone_from(&h.prompt.digests);
            h.s.total_tokens = None;
            h.s.tool_state.done = false;
            h.s.empty_turns = 0;
            h.s.retries = 0;
            h.s.serving_model = None;
            h.s.active_account_attempt = None;
            h.s.transcript = RenderedTranscriptCache::default();
            h.s.request_bodies = RequestBodyCache::default();
        };
        if let Some(inbox) = &h.tc.steering {
            // No model round follows to receive their notices, so detached
            // executions stop with the turn instead of outliving it.
            if inbox.has_running() {
                self.executions().cancel_session(session);
            }
            inbox.settle().await;
        }
        if cancel.is_cancelled() {
            h.s.tool_state.shell_jobs.close();
            h.s.tool_state.shell_jobs.wait().await;
        }
        let finish = out?;
        if finish != FinishReason::Cancelled {
            return self
                .end_turn_message(
                    actor_claim,
                    session,
                    scope.message,
                    finish,
                    None,
                    h.s.total_tokens,
                    None,
                )
                .await;
        }
        Ok(finish)
    }
}

struct PromptContext {
    initial: Option<String>,
    // Client instruction changes apply on the next turn, even if this turn rebinds.
    instructions: Option<String>,
}

struct RoundPrompt {
    generation: ConfigGeneration,
    model: ModelRef,
    workdir: PathBuf,
    context: PromptContext,
    system: String,
    tools: Option<Vec<ToolSchema>>,
    digests: (String, String),
    overhead_tokens: usize,
}

impl RoundPrompt {
    fn new(
        tc: &TurnContext,
        model: ModelRef,
        workdir: PathBuf,
        context: PromptContext,
        system: String,
        tools: Vec<ToolSchema>,
        view: Option<&SelectedTools>,
    ) -> Result<Self, CoreError> {
        let generation = tc.binding.generation();
        let engine = &tc.engine;
        let acc = &engine.token_accounting;
        let (digests, overhead_tokens) = if let Some(view) = view {
            let overhead = acc.tokenizer().count_text(&system)
                + view.tokens
                + messages::guidance_estimate(tc, &tools);
            (messages::prompt_digests(&system, &tools)?, overhead)
        } else {
            engine.turn_caches.prompt(
                generation,
                acc.tokenizer().name(),
                &system,
                &tools,
                || {
                    let digests = messages::prompt_digests(&system, &tools)?;
                    let overhead_tokens = acc.estimate_request(
                        &[],
                        Some(&system),
                        &tools,
                        ReasoningReplayPolicy::None,
                    );
                    Ok((digests, overhead_tokens))
                },
            )?
        };
        Ok(Self {
            generation,
            model,
            workdir,
            context,
            system,
            tools: Some(tools),
            digests,
            overhead_tokens,
        })
    }
}

struct ActiveAccountAttempt {
    provider: String,
    model: String,
    account_id: String,
    attempt_id: String,
    started: std::time::Instant,
}

struct ProviderAttemptReport {
    provider: String,
    model: String,
    account_id: String,
    attempt_id: String,
    outcome: &'static str,
    http_status: Option<u32>,
    retry_after_secs: Option<u64>,
    latency_ms: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    error_class: Option<String>,
}

#[derive(Default)]
struct HarnessState {
    route_candidate: Option<usize>,
    request_tokens: RequestTokenEstimate,
    preview: Option<crate::core_kernel::output_cap::ModelResults>,
    prompt_rev: u64,
    transcript: RenderedTranscriptCache,
    request_bodies: RequestBodyCache,
    request_edits: ChatParamsEdits,
    context_edits: Option<ContextEdits>,
    feedback_tail: Option<(usize, Message)>,
    tool_state: ToolState,
    root_session: Option<SessionId>,
    rounds: u32,
    step_permit: Option<Permit>,
    stream_permit: Option<Permit>,
    recovering_overload: bool,
    attachments: messages::AttachmentData,
    parent_session: Option<SessionId>,
    offered: Vec<ToolSchema>,
    retries: usize,
    serving_model: Option<ModelRef>,
    used_fallback: bool,
    reasoning_tokens: Option<u64>,
    empty_turns: usize,
    output_tokens: Option<u64>,
    last_finish: Option<FinishReason>,
    total_tokens: Option<TokenUsage>,
    active_account_attempt: Option<ActiveAccountAttempt>,
    /// The session's effort limits plus what this round's rejections have taught.
    efforts: EffortLimits,
    intent: Option<EffortIntent>,
    decisions: Vec<(ModelRef, Option<ReasoningEffort>, Choice)>,
    active_choice: Option<Choice>,
    /// The attempt that opened the current stream.
    opened: Option<EffortAttempt>,
    /// The last unannounced effort rejection of this round: the model and its error.
    effort_rejection: Option<(ModelRef, String)>,
    /// Attempts that stepped down, then failed for another reason. The model
    /// still refused the effort, whichever model serves the round.
    failed_steps: Vec<(EffortAttempt, String)>,
    /// An accepted stream of this round rejected the effort later.
    rejected_in_stream: bool,
}

impl HarnessState {
    fn unchanged(&self, len: usize) -> Option<usize> {
        let mut prefix = self.request_edits.unchanged_messages(len)?;
        if let Some((idx, _)) = &self.feedback_tail {
            prefix = prefix.min(*idx);
        }
        if let Some(edits) = &self.context_edits {
            prefix = prefix.min(edits.unchanged);
        }
        Some(prefix)
    }
}

#[derive(Clone)]
struct EffortAttempt {
    model: ModelRef,
    requested: Option<ReasoningEffort>,
    sent: Option<ReasoningEffort>,
}

type RebindState<'a> = (
    Option<(u64, u64)>,
    &'a AgentSpec,
    Arc<[ResolvedTool]>,
    Option<Arc<HookChain>>,
);

struct EngineHarness<'a> {
    compact_max_context: u32,
    tc: Arc<TurnContext>,
    base_agent: &'a AgentSpec,
    rebind: Option<RebindState<'a>>,
    explicit_model: Option<&'a ModelRef>,
    explicit_route: Option<&'a ExplicitTurnRoute>,
    ran_known_tool: Option<&'a mut bool>,
    recorded_digests: (String, String),
    prompt: RoundPrompt,
    tool_view: Option<Box<SelectedTools>>,
    transcript_changes: Box<dyn crate::store::ports::TranscriptCursor>,
    reserved_step: Option<StepReservation>,
    routes: TurnRoutes,
    stable_id: String,
    projected_model: Option<ModelRef>,
    projected_role: Option<String>,
    selection: TurnModel,
    effort_fb: TurnEffortFallback,
    s: HarnessState,
}

impl Deref for EngineHarness<'_> {
    type Target = TurnContext;
    fn deref(&self) -> &TurnContext {
        &self.tc
    }
}

impl EngineHarness<'_> {
    async fn root_session(&mut self) -> SessionId {
        if let Some(r) = self.s.root_session {
            return r;
        }
        let r = self
            .engine
            .session_lineage(self.session)
            .await
            .map_or(self.session, |(r, _)| r);
        self.s.root_session = Some(r);
        r
    }

    async fn emit_provider_attempt(&mut self, hooks: &HookChain, report: ProviderAttemptReport) {
        if !hooks.handles(HookPoint::ProviderAttempt) {
            return;
        }
        let root_session = self.root_session().await;
        hooks
            .provider_attempt(NativeProviderAttemptObservation {
                session: self.session,
                root_session,
                agent: Some(AgentName::new(self.stable_id.as_str())),
                provider: report.provider,
                model: report.model,
                account_id: report.account_id,
                outcome: report.outcome.to_owned(),
                http_status: report.http_status,
                retry_after_secs: report.retry_after_secs,
                latency_ms: report.latency_ms,
                input_tokens: report.input_tokens,
                output_tokens: report.output_tokens,
                error_class: report.error_class,
                attempt_id: report.attempt_id,
            })
            .await;
    }

    async fn open_account_stream(
        &mut self,
        req: &mut CompletionRequest,
        model: &ModelRef,
        reasoning: Option<ReasoningEffort>,
        account_selector: Option<String>,
        skip_transient_retry: bool,
    ) -> Result<BatchEventStream, ProviderError> {
        if self
            .tc
            .modules
            .context
            .as_ref()
            .and_then(|b| b.binding())
            .is_some_and(|b| b.revoked.is_cancelled())
        {
            return Err(ProviderError::Encode(
                "context builder grant revoked".into(),
            ));
        }
        let routing = self.explicit_route.is_none()
            && (self.selection.role.is_some()
                || self.modules.model.is_some()
                || self.modules.fallback.is_some()
                || self.tool_view.is_some()
                || self.s.active_choice.is_some());
        if self.selection.revoked(&self.tc)
            || (self.s.used_fallback
                && self
                    .tc
                    .modules
                    .fallback
                    .as_ref()
                    .and_then(|p| p.binding())
                    .is_some_and(|b| b.revoked.is_cancelled()))
        {
            return Err(ProviderError::Encode("routing grant revoked".into()));
        }
        let route = if routing {
            self.routes.refresh(model)
        } else {
            self.routes.resolve(model)
        }
        .ok_or_else(|| ProviderError::UnknownModel(model.to_string()))?;
        check_request(
            &mut self.s.request_tokens,
            req,
            model,
            &route,
            self.selection.requires_image,
        )?;
        if let Some(choice) = self.s.active_choice {
            if self.child.is_some() || choice.used_policy {
                let current = self
                    .tc
                    .engine
                    .effort_intent(
                        route.reasoning_default(),
                        model,
                        Some(&self.stable_id),
                        self.tc.agent.reasoning,
                        Some(&self.tc.binding),
                        Some((self.tc.session, &mut self.effort_fb)),
                    )
                    .await
                    .map_err(|e| {
                        ProviderError::Encode(format!("rechecking reasoning preferences: {e}"))
                    })?;
                if current.user_agent != choice.intent.user_agent
                    || current.user_model != choice.intent.user_model
                {
                    return Err(ProviderError::Incompatible(
                        "reasoning preferences changed during selection".into(),
                    ));
                }
            }
            if choice.used_policy
                && self
                    .tc
                    .modules
                    .reasoning
                    .as_ref()
                    .and_then(|r| r.binding())
                    .is_some_and(|b| b.revoked.is_cancelled())
            {
                return Err(ProviderError::Encode("reasoning grant revoked".into()));
            }
            if let Some(level) = reasoning {
                let support = route.supports_reasoning_effort(model, level);
                if (choice.bounded && support != Some(true))
                    || (choice.used_policy && support == Some(false))
                    || self.s.efforts.is_refused(model, level)
                {
                    return Err(ProviderError::Incompatible(
                        "reasoning effort no longer available".into(),
                    ));
                }
            } else if choice.bounded {
                return Err(ProviderError::Incompatible(
                    "reasoning effort required".into(),
                ));
            }
        }
        if self.tool_view.is_some() {
            self.tc
                .check_tools()
                .map_err(|e| ProviderError::Encode(e.to_string()))?;
            self.tc.check_offered(model, &req.tools)?;
        }
        let mut view = CompletionRequestView::new(req, model, reasoning)
            .with_body_cache(&mut self.s.request_bodies);
        if account_selector.is_some() {
            view = view.with_account_selector(account_selector);
        }
        if skip_transient_retry {
            view = view.with_skip_transient_retry(true);
        }
        route
            .stream_view(view, self.tc.session, self.tc.message)
            .await
    }

    /// The effort in the session's own selector, which the user picked.
    fn picked_effort(&self) -> Option<(&str, ReasoningEffort)> {
        let own = match self.selection.source {
            ModelSource::Session => true,
            // A child reads this from its root, where it applies to every run.
            ModelSource::SessionAgent => self.s.parent_session.is_none(),
            ModelSource::Fixed => false,
        };
        let (base, effort) = split_effort(&self.selection.model);
        (own && self.child.is_none() && self.explicit_route.is_none()).then_some((base, effort?))
    }

    fn step_effort_down(
        &mut self,
        model: &ModelRef,
        sent: Option<ReasoningEffort>,
        err: &ProviderError,
    ) -> bool {
        let stepped = if self.s.active_choice.is_some_and(|c| c.bounded) {
            let Some(level) = sent.filter(|e| is_unsupported_effort_error(err, *e)) else {
                return false;
            };
            self.s.efforts.refuse_level(split_effort(model).0, level);
            self.routes.cached(model).is_some_and(|route| {
                reasoning::within(model, route, &self.s.efforts, level).is_some()
            })
        } else {
            self.s
                .efforts
                .rejected(self.routes.router(), model, sent, err)
        };
        if stepped {
            self.s.effort_rejection = Some((model.clone(), err.to_string()));
        }
        stepped
    }

    /// Record the opened stream's downgrade.
    async fn record_opened_effort(&mut self) -> Result<(), CoreError> {
        let Some(attempt) = self.s.opened.clone() else {
            return Ok(());
        };
        if let Some(adjustment) = self.s.active_choice.and_then(|c| c.adjusted)
            && let Some(sent) = attempt.sent
        {
            let payload = adjustment.payload(&attempt.model, sent);
            let projection = self
                .engine
                .store
                .read_projection_shared(self.session)
                .await?;
            let seen = projection
                .extensions
                .get("hya/engine")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|events| {
                    events
                        .iter()
                        .any(|x| x["kind"] == "effort_adjusted" && x["payload"] == payload)
                });
            drop(projection);
            if !seen {
                self.emit_batch(vec![Event::Extension {
                    session: self.session,
                    bundle: "hya/engine".into(),
                    kind: "effort_adjusted".into(),
                    payload,
                }])
                .await?;
            }
        }
        let base = split_effort(&attempt.model).0;
        let rejection = match &self.s.effort_rejection {
            Some((m, reason)) if split_effort(m).0 == base => Some(reason.clone()),
            _ => None,
        };
        if self
            .record_effort_downgrade(attempt, rejection.as_deref())
            .await?
        {
            self.s.effort_rejection = None;
        }
        Ok(())
    }

    /// Warn about the downgrade of `attempt` unless the session already knows
    /// of it, and keep it for later turns. Returns whether it was news.
    async fn record_effort_downgrade(
        &mut self,
        attempt: EffortAttempt,
        rejection: Option<&str>,
    ) -> Result<bool, CoreError> {
        let EffortAttempt {
            model,
            requested: Some(requested),
            sent,
        } = attempt
        else {
            return Ok(false);
        };
        let base = split_effort(&model).0;
        let efforts = &self.s.efforts;
        let Some(fallback) = efforts.downgrade(&model, requested, sent, rejection) else {
            return Ok(false);
        };
        let notice = fallback.event(self.session);
        // Only rewrite a selector the session owns and that asked for this
        // effort. The notice is enough to remember every other downgrade.
        // Without its suffix a selector would fall back to a default effort,
        // so one that no level fits stays as it is. An earlier step of this
        // round may already have rewritten it.
        let owned = self.picked_effort().is_some_and(|(b, picked)| {
            b == base && (picked == requested || efforts.replaces(base, requested, picked))
        });
        match sent.filter(|_| owned) {
            Some(e) => self.replace_selector(with_effort(base, e), notice).await?,
            None => self.emit_batch(vec![notice]).await?,
        }
        self.s.efforts.announce(&fallback);
        tracing::warn!(
            session = %self.session,
            model = base,
            requested = requested.as_str(),
            effective = sent.map_or("none", ReasoningEffort::as_str),
            "reasoning effort unsupported; downgraded along fallback chain"
        );
        Ok(true)
    }

    /// Record `notice` and point the selectors this turn's model came from at
    /// `model`, unless the user has changed them since.
    async fn replace_selector(&mut self, model: ModelRef, notice: Event) -> Result<(), CoreError> {
        let session = self.session;
        for _ in 0..SELECTOR_WRITE_ATTEMPTS {
            let proj = self.engine.store.read_projection_shared(session).await?;
            let (mut events, s) = (Vec::with_capacity(3), &proj.session);
            let switched = s.model.as_ref() == Some(&self.selection.model);
            if switched {
                events.push(Event::ModelSwitched {
                    session,
                    model: model.clone(),
                });
            }
            let overridden =
                s.agent_model_overrides.get(&self.stable_id) == Some(&self.selection.model);
            if overridden {
                events.push(Event::SessionAgentModelOverrideSet {
                    session,
                    agent: AgentName::new(self.stable_id.as_str()),
                    model: Some(model.clone()),
                });
            }
            events.push(notice.clone());
            let last = EventSeq(proj.last_seq);
            drop(proj);
            if !self
                .engine
                .emit_batch_at(self.claim(), session, last, events)
                .await?
            {
                continue;
            }
            if switched {
                self.projected_model = Some(model.clone());
                self.projected_role = None;
            }
            if overridden {
                self.engine.scope_invalidations.advance();
            }
            if switched || overridden {
                self.selection.model = model;
            }
            return Ok(());
        }
        // Other writers kept winning. The warning still holds on its own.
        self.emit_batch(vec![notice]).await
    }

    fn guard_reasoning(&self) -> bool {
        self.child.is_some()
            || self.modules.reasoning.is_some()
            || self.explicit_route.is_some()
            || self.s.intent.is_some_and(|i| {
                i.selected.effort == Some(ReasoningEffort::Off)
                    && (self.explicit_model.is_some()
                        || self.selection.source == ModelSource::SessionAgent
                        || i.user_agent.is_some()
                        || i.user_model.is_some())
            })
    }

    async fn reasoning_for_candidate(
        &mut self,
        req: &CompletionRequest,
        model: &ModelRef,
        fixed: Option<ReasoningEffort>,
    ) -> Result<Option<ReasoningEffort>, CoreError> {
        self.s.active_choice = None;
        if !self.guard_reasoning() {
            return Ok(messages::reasoning_for_model(model, req.reasoning));
        }
        if let Some((_, _, choice)) = self
            .s
            .decisions
            .iter()
            .find(|(m, f, _)| m == model && *f == fixed)
        {
            self.s.active_choice = Some(*choice);
            return Ok(choice.approved);
        }
        let Some(route) = self.routes.resolve(model) else {
            return Ok(fixed.or(req.reasoning));
        };
        if self.tc.check_offered(model, &req.tools).is_err()
            || check_request(
                &mut self.s.request_tokens,
                req,
                model,
                &route,
                self.selection.requires_image,
            )
            .is_err()
        {
            // Leave ineligible candidates to the ordinary routing error path.
            return Ok(fixed.or(req.reasoning));
        }
        let initial = self
            .s
            .intent
            .ok_or_else(|| CoreError::Invalid("missing reasoning intent".into()))?;
        let inherited = model != &self.selection.model;
        let intent = if inherited {
            self.tc
                .engine
                .effort_intent(
                    route.reasoning_default(),
                    model,
                    Some(&self.stable_id),
                    self.tc.agent.reasoning,
                    Some(&self.tc.binding),
                    Some((self.tc.session, &mut self.effort_fb)),
                )
                .await?
        } else {
            initial
        };
        let choice = reasoning::Candidate {
            model,
            route: &route,
            agent: &self.stable_id,
            initial,
            intent,
            limits: &self.s.efforts,
            inherited,
            fixed,
            explicit_off: self.explicit_model.is_some()
                || self.selection.source == ModelSource::SessionAgent,
        }
        .resolve(&self.tc)
        .await?;
        self.s.decisions.push((model.clone(), fixed, choice));
        self.s.active_choice = Some(choice);
        Ok(choice.approved)
    }

    fn effort_to_send(
        &self,
        model: &ModelRef,
        approved: Option<ReasoningEffort>,
    ) -> Result<Option<ReasoningEffort>, ProviderError> {
        if let Some(level) = approved
            && self.s.active_choice.is_some_and(|c| c.bounded)
        {
            let allowed = self
                .routes
                .cached(model)
                .and_then(|route| reasoning::within(model, route, &self.s.efforts, level));
            if allowed.is_none() {
                return Err(ProviderError::Incompatible(format!(
                    "no allowed reasoning effort for {model}"
                )));
            }
            return Ok(allowed);
        }
        Ok(self
            .s
            .efforts
            .to_send(self.routes.router(), model, approved))
    }

    async fn stream_model(
        &mut self,
        req: &mut CompletionRequest,
        model: &ModelRef,
        requested: Option<ReasoningEffort>,
    ) -> Result<BatchEventStream, ProviderError> {
        loop {
            let sent = self.effort_to_send(model, requested)?;
            match self.stream_model_once(req, model, sent).await {
                Ok(st) => {
                    self.s.opened = Some(EffortAttempt {
                        model: model.clone(),
                        requested,
                        sent,
                    });
                    return Ok(st);
                }
                Err(e) if !self.cancel.is_cancelled() && self.step_effort_down(model, sent, &e) => {
                }
                Err(e) => {
                    // An exhausted chain found no level to keep.
                    let exhausted = sent.is_some_and(|s| is_unsupported_effort_error(&e, s));
                    if !exhausted
                        && let Some((_, reason)) =
                            self.s.effort_rejection.take_if(|(m, _)| m == model)
                    {
                        let attempt = EffortAttempt {
                            model: model.clone(),
                            requested,
                            sent,
                        };
                        self.s.failed_steps.push((attempt, reason));
                    }
                    return Err(e);
                }
            }
        }
    }

    /// The configured cross-model fallbacks of `model`, starting with itself.
    fn fallback_candidates(&self, model: &ModelRef) -> Vec<ModelRef> {
        let gen_ = self.engine.generation_for_session(Some(self.session));
        let chains = gen_.model_fallbacks();
        // Chains are keyed by the configured reference. A downgrade may have
        // replaced its effort in the session's selector.
        let configured = chains.get(model).or_else(|| {
            let (base, effort) = split_effort(model);
            self.s
                .efforts
                .replaced_by(base, effort)
                .find_map(|e| chains.get(&with_effort(base, e)))
        });
        let rest = configured.into_iter().flatten().skip(1).cloned();
        std::iter::once(model.clone()).chain(rest).collect()
    }

    /// Drop the parts a failed step left behind, before sending it again.
    async fn discard_failed_step(&mut self, failure: &Failure) -> Result<(), CoreError> {
        if !failure.step_started {
            return Ok(());
        }
        let (s, m) = (self.session, self.message);
        let disc: Vec<_> = self
            .engine
            .store
            .read_projection_shared(s)
            .await?
            .session
            .messages
            .iter()
            .find(|r| r.id == m)
            .and_then(|r| r.parts.get(r.last_step_start?..))
            .unwrap_or_default()
            .iter()
            .map(|pt| Event::PartDeleted {
                session: s,
                message: m,
                part: pt.id(),
            })
            .collect();
        if !disc.is_empty() {
            self.emit_batch(disc).await?;
        }
        Ok(())
    }

    async fn stream_model_once(
        &mut self,
        req: &mut CompletionRequest,
        model: &ModelRef,
        reasoning: Option<ReasoningEffort>,
    ) -> Result<BatchEventStream, ProviderError> {
        self.s.active_account_attempt = None;
        let hooks = self.engine.active_hook_dispatcher(self.session);
        let Some((hooks, has_select)) = hooks.as_ref().and_then(|hooks| {
            let select = hooks.handles(HookPoint::ProviderSelectAccount);
            let observe = hooks.handles(HookPoint::ProviderAttempt);
            (select || observe).then_some((hooks, select))
        }) else {
            return self
                .open_account_stream(req, model, reasoning, None, false)
                .await;
        };
        let route = self
            .routes
            .resolve(model)
            .ok_or_else(|| ProviderError::UnknownModel(model.to_string()))?;
        let provider_id = route.provider_id();
        let candidates = route.account_candidates();
        let default_account_id = candidates
            .iter()
            .find(|c| c.active)
            .map_or("default", |c| c.account_id.as_str());

        let max_attempts = candidates.len().clamp(1, ACCOUNT_FAILOVER_MAX_ATTEMPTS);
        let mut tried_accounts: Vec<String> = Vec::new();
        let mut last_error: Option<NativeProviderAttemptError> = None;
        let mut last_provider_err: Option<ProviderError> = None;
        // Observation alone must not resolve lineage until it has a result to emit.
        let root_session = if has_select {
            Some(self.root_session().await)
        } else {
            None
        };

        for attempt in 0..max_attempts {
            let decision = if let Some(root_session) = root_session {
                hooks
                    .provider_select_account(NativeProviderAccountSelectInput {
                        session: self.session,
                        root_session,
                        agent: Some(AgentName::new(self.stable_id.as_str())),
                        provider: provider_id.to_owned(),
                        model: model.to_string(),
                        attempt: u32::try_from(attempt).unwrap_or(u32::MAX),
                        candidates: candidates.clone(),
                        tried_accounts: tried_accounts.clone(),
                        last_error: last_error.take(),
                    })
                    .await
            } else {
                None
            };

            let (selected_account, skip_retry) = match decision {
                Some(outcome) if outcome.pool_exhausted => {
                    return Err(
                        last_provider_err.unwrap_or_else(|| ProviderError::HttpStatus {
                            status: 503,
                            message: format!(
                                "no eligible accounts available for provider `{provider_id}`"
                            ),
                            retry_after: None,
                        }),
                    );
                }
                Some(outcome) => match outcome.select_account {
                    Some(raw_id) => {
                        let matched = candidates.iter().find(|c| {
                            c.account_id == raw_id || c.label.as_deref() == Some(raw_id.as_str())
                        });
                        if let Some(cand) = matched {
                            (
                                Some(cand.account_id.as_str()),
                                outcome.skip_same_account_retry,
                            )
                        } else {
                            tracing::warn!(
                                provider = %provider_id,
                                selected = %raw_id,
                                "provider.select_account chose an account outside host candidates; rejecting"
                            );
                            if attempt > 0 {
                                break;
                            }
                            (None, false)
                        }
                    }
                    None => {
                        if attempt > 0 {
                            break;
                        }
                        (None, outcome.skip_same_account_retry)
                    }
                },
                None => {
                    if attempt > 0 {
                        break;
                    }
                    (None, false)
                }
            };

            let account_id = selected_account.unwrap_or(default_account_id);
            if tried_accounts.iter().any(|id| id == account_id) {
                tracing::warn!(
                    provider = %provider_id,
                    account_id = %account_id,
                    "provider.select_account chose an account already tried this round; stopping Tier-1 failover"
                );
                break;
            }

            let selector = selected_account.map(str::to_owned);
            let attempt_id = uuid::Uuid::new_v4().to_string();
            let started = std::time::Instant::now();
            match self
                .open_account_stream(req, model, reasoning, selector, skip_retry)
                .await
            {
                Ok(st) => {
                    self.s.active_account_attempt = Some(ActiveAccountAttempt {
                        provider: provider_id.to_owned(),
                        model: model.to_string(),
                        account_id: account_id.to_owned(),
                        attempt_id,
                        started,
                    });
                    return Ok(st);
                }
                Err(e) => {
                    // Selection measures only the open call. Observers without a selector
                    // also include classification, as in the direct request path.
                    let latency_ms = has_select.then(|| started.elapsed().as_millis() as u64);
                    let info = classify_attempt_error(&e, attempt_id.clone());
                    self.emit_provider_attempt(
                        hooks,
                        ProviderAttemptReport {
                            provider: provider_id.to_owned(),
                            model: model.to_string(),
                            account_id: account_id.to_owned(),
                            attempt_id,
                            outcome: "error",
                            http_status: info.http_status,
                            retry_after_secs: info.retry_after_secs,
                            latency_ms: latency_ms
                                .unwrap_or_else(|| started.elapsed().as_millis() as u64),
                            input_tokens: None,
                            output_tokens: None,
                            error_class: Some(info.error_class.clone()),
                        },
                    )
                    .await;
                    if selected_account.is_none() || !can_failover_account(&e) {
                        return Err(e);
                    }
                    tried_accounts.push(account_id.to_owned());
                    last_error = Some(info);
                    last_provider_err = Some(e);
                }
            }
        }

        Err(last_provider_err.unwrap_or_else(|| {
            ProviderError::Http(format!("no account available for provider `{provider_id}`"))
        }))
    }

    fn refresh_transcript(&mut self, proj: &Projection) {
        let changes = self
            .s
            .transcript
            .seq()
            .and_then(|seq| self.transcript_changes.take(seq, proj.last_seq));
        self.s.transcript.update_profile(
            &self.tc.agent.name,
            proj,
            &self.selection.model,
            &self.s.attachments,
            changes.as_deref(),
            self.tc.engine.action_mode,
        );
        self.s
            .request_bodies
            .invalidate_from(self.s.transcript.unchanged_prefix());
    }

    async fn prepare_prompt(&mut self, proj: &Projection) -> Result<(), CoreError> {
        let wd = proj
            .session
            .workdir
            .as_deref()
            .map_or(self.tc.agent.workdir.as_path(), Path::new);
        let (init, gen_id) = (
            proj.session.initial_context.as_deref(),
            self.tc.binding.generation(),
        );
        let key_ok = self.prompt.generation == gen_id
            && self.prompt.model == self.selection.model
            && self.prompt.workdir == wd
            && self.prompt.context.initial.as_deref() == init;
        if key_ok
            && self.tc.modules.tools.is_none()
            && !self
                .tc
                .engine
                .process_hooks()
                .handles(HookPoint::ToolVisibility)
            && !activation_hook_for(self.tc.session)
                .is_some_and(|h| h.handles(HookPoint::ToolVisibility))
        {
            return Ok(());
        }
        let next = self
            .tc
            .tools_for_prompt(&self.selection.model, &mut self.tool_view, self.s.rounds)
            .await?;
        if key_ok
            && next.as_deref().is_none_or(|tools| {
                tools == self.prompt.tools.as_deref().unwrap_or(&self.s.offered)
            })
        {
            return Ok(());
        }
        let tools = next.unwrap_or_else(|| {
            self.prompt
                .tools
                .take()
                .unwrap_or_else(|| std::mem::take(&mut self.s.offered))
        });
        let context = PromptContext {
            initial: init.map(str::to_owned),
            instructions: self.prompt.context.instructions.clone(),
        };
        let sys =
            messages::system_prompt(&self.tc, wd, context.instructions.as_deref(), init, &tools);
        self.s.prompt_rev += 1;
        self.prompt = RoundPrompt::new(
            &self.tc,
            self.selection.model.clone(),
            wd.to_owned(),
            context,
            sys,
            tools,
            self.tool_view.as_deref(),
        )?;
        Ok(())
    }

    async fn refresh_model(
        &mut self,
        proj: &Projection,
        requires_image: bool,
    ) -> Result<(), CoreError> {
        let sid = proj
            .session
            .agent
            .as_ref()
            .unwrap_or(&self.base_agent.name)
            .as_str();
        let changed_agent = self.stable_id != sid;
        if changed_agent {
            self.stable_id = sid.to_owned();
        }
        let mut refresh = changed_agent
            || self.projected_model != proj.session.model
            || self.projected_role != proj.session.model_role;
        if self.s.rounds > 0 {
            refresh |= self.rebind(proj, false).await?;
        }
        if refresh || requires_image != self.selection.requires_image {
            self.projected_model.clone_from(&proj.session.model);
            self.projected_role.clone_from(&proj.session.model_role);
            let gen_ = self.engine.generation_for_session(Some(self.session));
            self.selection = self
                .tc
                .select_model(
                    &gen_,
                    self.explicit_model,
                    self.explicit_route,
                    proj,
                    requires_image,
                )
                .await?;
        }
        if self.selection.revoked(&self.tc) {
            return Err(CoreError::Invalid("model selector grant revoked".into()));
        }
        Ok(())
    }

    async fn rebind(&mut self, proj: &Projection, pc: bool) -> Result<bool, CoreError> {
        let Some((cat_gen, base_agent, sc_tools, sc_hooks)) = &mut self.rebind else {
            return Ok(false);
        };
        let session = self.tc.session;
        let fresh = match self
            .tc
            .engine
            .rebind_round_catalog(&self.tc.binding, cat_gen, proj, self.routes.router(), pc)
            .await
        {
            Ok(None) => return Ok(false),
            Ok(Some(f)) if f.generation() != self.tc.binding.generation() => f,
            Ok(Some(f)) => {
                let id = &self.stable_id;
                let old = &self.tc.binding;
                let changed = old.session_agent_model(id) != f.session_agent_model(id)
                    || old.configured_agent_model(id) != f.configured_agent_model(id)
                    || old.scope_defaults() != f.scope_defaults();
                Arc::make_mut(&mut self.tc).binding = f;
                return Ok(changed);
            }
            Err(error) => {
                tracing::warn!(%session, %error, "round rebind failed; keeping the current runtime generation");
                return Ok(false);
            }
        };
        let sid = self.stable_id.as_str();
        let inherited = match self
            .tc
            .engine
            .inherited_tool_denials(proj.session.parent, sid, &fresh)
            .await
        {
            Ok(denied) => denied,
            Err(error) => {
                tracing::warn!(%session, %error, "round rebind failed to read the spawning sessions; keeping the current runtime generation");
                return Ok(false);
            }
        };
        let (mat, comp, roster) = match effective_agent_for_binding_with_sidecar_tools(
            base_agent,
            sid,
            &fresh,
            self.tc.guidance.as_deref(),
            sc_tools,
            &inherited,
        )
        .and_then(|(m, c)| agent_roster(&fresh, sid).map(|r| (m, c, r)))
        {
            Ok(v) => v,
            Err(error) => {
                tracing::warn!(%session, %error, "round rebind failed to recompile resources; keeping the current runtime generation");
                return Ok(false);
            }
        };
        tracing::info!(%session, generation = ?fresh.generation(), "round rebind applied a new runtime generation");
        let mut hooks = fresh.bundle_hooks_for_agent(sid);
        if let Some(sh) = sc_hooks {
            hooks.extend(sh.entries().iter().cloned());
        }
        let hooks = (!hooks.is_empty())
            .then(|| Arc::new(HookChain::new(hooks).with_scope_pin(fresh.scope_pin())));
        let agents = self
            .tc
            .engine
            .annotate_agent_efforts_with(roster, Some(&fresh), Some((session, &mut self.effort_fb)))
            .await?;
        let mut next = (*self.tc).clone();
        (next.binding, next.agent, next.resources, next.agents) = (fresh, mat, comp, agents);
        next.perm(hooks.as_ref()).await?.generation();
        self.tc = Arc::new(next);
        replace_activation_hooks(session, hooks);
        Ok(true)
    }

    fn tool_gate(&mut self) -> TurnToolGate<'_> {
        TurnToolGate {
            ctx: GateCtx {
                tc: &self.tc,
                parent_session: self.s.parent_session,
                offered: &self.s.offered,
                own_call: false,
                preview: self.s.preview.as_ref(),
            },
            state: &mut self.s.tool_state,
        }
    }

    async fn retry_delay(&mut self, failure: &Failure) -> Option<std::time::Duration> {
        let CoreError::Provider(error) = &failure.error else {
            return None;
        };
        if failure.saw_text
            || failure.saw_tool_call
            || (self.explicit_route.is_some() && !failure.step_started)
        {
            return None;
        }
        let waits = self.engine.round_retry_waits;
        let suggested_delay = *waits.get(self.s.retries)?;
        let dl = deadline::current();
        let remaining = || {
            dl.as_ref()
                .map(|d| d.remaining().saturating_sub(d.final_window()))
        };
        let remaining_budget = remaining();
        if remaining_budget.is_some_and(|t| t.is_zero()) {
            return None;
        }
        let input = RetryInput {
            failure: RetryFailure::classify(error, failure.step_started)?,
            retries_used: u32::try_from(self.s.retries).ok()?,
            max_retries: u32::try_from(waits.len()).ok()?,
            suggested_delay,
            max_delay: waits
                .iter()
                .copied()
                .max()?
                .max(std::time::Duration::from_secs(60)),
            remaining_budget,
        };
        let policy = self.modules.retry.as_deref().unwrap_or(&BuiltinRetry);
        let preempt = self.sampling_preempt();
        let binding = policy.binding();
        let deadline = binding.map(|b| b.deadline(remaining_budget));
        let mut decision = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return None,
            () = kernel::wait_preempt(preempt.as_ref()) => return None,
            result = async {
                let decide = policy.decide(&input);
                match remaining_budget {
                    Some(budget) => tokio::time::timeout(budget, decide).await.map_err(|_| ModuleError::Timeout)?,
                    None => decide.await,
                }
            } => result,
        };
        if let (Err(error), Some(binding), Some(limit)) = (decision, binding, deadline)
            && binding.may_fallback(error, limit)
            && !self.cancel.is_cancelled()
            && remaining().is_none_or(|d| !d.is_zero())
        {
            decision = BuiltinRetry.decide(&input).await;
            if !binding.may_fallback(error, limit) {
                return None;
            }
            let notice = binding.notice(self.session, "retry", error, decision.is_ok());
            if self.emit_batch(vec![notice]).await.is_err() {
                return None;
            }
        }
        if binding.is_some_and(|b| b.revoked.is_cancelled()) {
            return None;
        }
        match decision {
            Ok(RetryDecision::Stop) => None,
            Ok(RetryDecision::RetryAfter { delay }) if delay <= input.max_delay => (remaining()
                .is_none_or(|time| delay < time)
                && !preempt.is_some_and(|token| token.is_cancelled()))
            .then_some(delay),
            result => {
                let error = result.err().unwrap_or(ModuleError::InvalidDecision);
                tracing::warn!(%error, "retry policy stopped the round");
                None
            }
        }
    }

    async fn open_explicit(
        &mut self,
        req: &mut CompletionRequest,
        route: &ExplicitTurnRoute,
    ) -> Result<(BatchEventStream, ModelRef), CoreError> {
        let cands = &route.plan().candidates;
        let mut pending = None;
        for idx in self
            .s
            .route_candidate
            .unwrap_or(route.plan().selected_index)..cands.len()
        {
            let cand = &cands[idx];
            route.begin_attempt(idx);
            let approved = self
                .reasoning_for_candidate(req, &cand.model, Some(cand.reasoning))
                .await?;
            match self.stream_model(req, &cand.model, approved).await {
                Ok(st) => {
                    if self.s.route_candidate.is_none() {
                        route.set_selected(idx, pending);
                    }
                    self.s.route_candidate = Some(idx);
                    return Ok((st, cand.model.clone()));
                }
                Err(e) => {
                    let fail = provider_route_failure_class(&e);
                    pending = Some(fail);
                    route.set_selected(idx, Some(fail));
                    if !(can_advance(&e)
                        && self.s.route_candidate.is_none()
                        && idx + 1 < cands.len())
                    {
                        if !self.cancel.is_cancelled() {
                            route.finalize(Some(fail))?;
                        }
                        return Err(CoreError::from(e));
                    }
                    tracing::warn!(from = %cand.model, to = %cands[idx + 1].model, error = %e, "pre-stream explicit route failure; advancing declared candidate");
                }
            }
        }
        let e = ProviderError::UnknownModel("explicit route has no candidate".into());
        if !self.cancel.is_cancelled() {
            route.finalize(Some(provider_route_failure_class(&e)))?;
        }
        Err(CoreError::from(e))
    }
}

impl ToolGate for EngineHarness<'_> {
    fn begin_step(&mut self, step: u32, mixed_order: Option<Vec<ToolCallId>>) {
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
        last: bool,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move { self.tool_gate().execute_step(calls, before, last).await })
    }
}

impl Harness for EngineHarness<'_> {
    fn sampling_preempt(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.steering.as_ref().map(|s| s.preempt())
    }

    fn observation_ready(&self) -> bool {
        self.steering
            .as_ref()
            .is_some_and(|s| s.observation_ready())
    }

    fn offered_tools(&self) -> &[ToolSchema] {
        self.prompt.tools.as_deref().unwrap_or(&self.s.offered)
    }
    fn direct_tools(&self) -> Result<Option<&[ToolSchema]>, CoreError> {
        self.tc.check_tools()?;
        Ok(self.tool_view.as_ref().map(|_| self.s.offered.as_slice()))
    }

    fn before_round<'a>(
        &'a mut self,
        proj: &'a Projection,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async move {
            self.s.step_permit = None;
            let ov = std::mem::take(&mut self.s.tool_state.overloaded);
            if ov && self.s.recovering_overload {
                return Err(
                    ToolError::Overloaded("leaf tool capacity remains exhausted".into()).into(),
                );
            }
            self.s.recovering_overload = ov;
            if ov {
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => return Err(CoreError::Cancelled),
                    () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                }
            }
            self.s.step_permit = Some(
                self.tc
                    .engine
                    .admit_step(self.reserved_step.take(), self.tc.depth, &self.tc.cancel)
                    .await?,
            );
            self.s.tool_state.defer_notices = false;
            self.validate().await?;
            if activation_hook_for(self.session).is_some_and(|h| !h.is_healthy()) {
                return Err(CoreError::Cancelled);
            }
            let mut requires_image = false;
            for (blob, mime) in messages::attachment_blobs(proj) {
                requires_image = true;
                if !self.s.attachments.contains_key(&blob)
                    && let Some(bytes) = self.engine.store.file_blob(self.session, &blob).await?
                {
                    self.s
                        .attachments
                        .insert(blob, crate::engine::attachments::data_url(&mime, &bytes));
                }
            }
            self.refresh_model(proj, requires_image).await?;
            self.s.parent_session = proj.session.parent;
            self.prepare_prompt(proj).await?;
            let route = self.routes.resolve(&self.selection.model);
            let window = route
                .as_deref()
                .map(|r| rewrite_host::resolved_window(r, self.compact_max_context));
            self.refresh_transcript(proj);
            let errors = rewrite_host::HostErrors::default();
            let log = rewrite_host::TurnLog {
                engine: &self.engine,
                actor_claim: self.claim(),
                cancel: Some(&self.cancel),
                errors: &errors,
            };
            let transcript = rewrite_host::TurnTranscript {
                agent: &self.agent,
                model: &self.selection.model,
                attachments: &self.s.attachments,
            };
            let models = rewrite_host::TurnModels {
                engine: &self.engine,
                depth: self.depth,
                router: self.routes.router(),
                resolved: Some((&self.selection.model, route.as_deref())),
                cancel: Some(&self.cancel),
                errors: &errors,
            };
            let todo_offered = kernel::tools::is_offered(self.offered_tools(), kernel::tools::TODO);
            let binding = &self.binding;
            let cx = RewriteCtx {
                session: self.session,
                message: self.message,
                model: &self.selection.model,
                projection: proj,
                window,
                overhead_tokens: self.prompt.overhead_tokens,
                pressure: None,
                workdir: &self.prompt.workdir,
                token_accounting: self.engine.token_accounting.mode(),
                log: &log,
                transcript: &transcript,
                models: Some(&models),
                hooks: Some(&self.engine),
                todo_offered,
                contracts: &|name| Some(binding.resolve_tool(name)?.contract),
            };
            kernel::rewrite::run_rewrite(
                cx,
                self.binding.rewriters(),
                Some(&self.s.transcript),
                false,
                self.tc.modules.compaction.as_deref(),
                route.as_ref().map(|r| r.capabilities().max_context),
                Some(&self.cancel),
            )
            .await
            .map_err(|e| errors.into_error(e))
        })
    }

    fn request<'a, 'b>(
        &'a mut self,
        view: &'a View<'b>,
    ) -> BoxFuture<'a, Result<CompletionRequest, CoreError>> {
        Box::pin(async move {
            let mut efforts = EffortLimits::of(view.projection);
            if let Some((base, effort)) = self.picked_effort() {
                efforts.pick(base, effort);
            }
            self.s.efforts = efforts;
            self.s.effort_rejection = None;
            self.s.rejected_in_stream = false;
            self.s.decisions.clear();
            self.s.active_choice = None;
            let intent = self
                .tc
                .engine
                .effort_intent(
                    self.routes
                        .resolve(&self.selection.model)
                        .and_then(|r| r.reasoning_default()),
                    &self.selection.model,
                    Some(&self.stable_id),
                    self.tc.agent.reasoning,
                    Some(&self.tc.binding),
                    Some((self.tc.session, &mut self.effort_fb)),
                )
                .await?;
            self.s.intent = Some(intent);
            let fixed = self
                .explicit_route
                .and_then(|r| r.plan().candidates.get(r.plan().selected_index))
                .map(|c| c.reasoning);
            let effort = fixed
                .or_else(|| self.child.and_then(|c| c.requested))
                .or(intent.selected.effort);
            self.prepare_prompt(view.projection).await?;
            if self.prompt.digests != self.recorded_digests {
                let ev = binding_recorded(
                    self.session,
                    self.message,
                    self.binding.generation(),
                    self.prompt.digests.clone(),
                );
                self.engine
                    .emit_for_actor(self.claim(), self.session, ev)
                    .await?;
                self.recorded_digests.clone_from(&self.prompt.digests);
            }
            if self.s.transcript.seq() != Some(view.projection.last_seq) {
                self.refresh_transcript(view.projection);
            }
            let tools = self
                .prompt
                .tools
                .take()
                .unwrap_or_else(|| std::mem::take(&mut self.s.offered));
            let window = self
                .routes
                .resolve(&self.selection.model)
                .as_deref()
                .map(|route| rewrite_host::resolved_window(route, 0));
            let messages = if let Some(builder) = self.tc.modules.context.as_deref() {
                let preempt = self.sampling_preempt();
                let binding = builder.binding();
                let limit = binding.map(|b| b.deadline(deadline::current().map(|d| d.remaining())));
                let request = ContextRequest {
                    builder,
                    prompt_rev: self.s.prompt_rev,
                    deadline: limit,
                    projection: view.projection,
                    model: &self.selection.model,
                    window,
                    overhead: self.prompt.overhead_tokens,
                    system: &self.prompt.system,
                    tools: &tools,
                };
                let result = tokio::select! {
                    biased;
                    () = self.tc.cancel.cancelled() => return Err(CoreError::Cancelled),
                    () = kernel::wait_preempt(preempt.as_ref()) => return Err(CoreError::Cancelled),
                    result = self.s.transcript.build_context(request) => result,
                };
                let (messages, edits) = match (result, binding.zip(limit)) {
                    (Ok(value), _) => value,
                    (Err(error), Some((binding, limit)))
                        if binding.may_fallback(error, limit) && !self.tc.cancel.is_cancelled() =>
                    {
                        // Preserve uses the same, still untouched transcript.
                        let notice = binding.notice(self.session, "context", error, true);
                        self.emit_batch(vec![notice]).await?;
                        (self.s.transcript.take_messages(), None)
                    }
                    (Err(error), _) => {
                        return Err(CoreError::Invalid(format!("context builder: {error}")));
                    }
                };
                self.s.context_edits = edits;
                messages
            } else {
                self.s.transcript.take_messages()
            };
            let mut req = kernel::request::request_with_messages(
                &self.prompt.system,
                tools,
                &self.selection.model,
                messages,
                effort,
            );
            self.s.feedback_tail = window
                .and_then(|w| kernel::request::fit_tool_feedback(&mut req, view.projection, w));
            // A hook can replace the entire conversation. Preview ranking and
            // artifact provenance still come from the authorized input.
            let readable = |tc: &TurnContext, tools: &[ToolSchema]| {
                tools.iter().any(|tool| {
                    let tool = tc.resources.resolve_tool(tool.name.as_str());
                    tool.is_some_and(|t| t.contract.uri == Some(crate::tool::UriAccess::Read))
                })
            };
            let preview = (self.tc.engine.action_mode.is_none() && readable(&self.tc, &req.tools))
                .then(|| crate::core_kernel::output_cap::PreviewSources::capture(&req.messages));
            if let Some(hooks) = self
                .engine
                .active_hook_dispatcher(self.session)
                .filter(|h| h.handles(HookPoint::ChatParams))
            {
                let root_session = self.root_session().await;
                self.s.request_edits = hooks
                    .chat_params_with_edits(
                        ChatParamsContext {
                            session: self.session,
                            root_session,
                            agent: Some(AgentName::new(self.stable_id.as_str())),
                            message: self.message,
                        },
                        &mut req,
                        self.explicit_route.is_some()
                            || self.modules.reasoning.is_some()
                            || self.child.is_some()
                            || intent.protected,
                        self.tool_view.as_deref().map(|v| v.required.as_slice()),
                    )
                    .await;
                let start = self
                    .s
                    .request_edits
                    .unchanged_messages(req.messages.len())
                    .unwrap_or(0);
                messages::validate_hook_history(&req.messages, start)?;
                if req.model != self.selection.model
                    && (self.explicit_route.is_some() || self.selection.protected)
                {
                    return Err(CoreError::Invalid(
                        "chat.params changed a fixed model".into(),
                    ));
                }
            }
            let tracked = !self.s.request_edits.untracked && self.s.request_edits.tools.is_none();
            let overhead = if let Some(view) = self.tool_view.as_deref() {
                self.tc.check_tools()?;
                let declared =
                    view.final_tokens(self.s.request_edits.tools.as_deref(), &req.tools)?;
                messages::append_guidance(&self.tc, &req.tools, &mut req.system);
                Some(
                    declared
                        + req.system.as_deref().map_or(0, |s| {
                            self.engine.token_accounting.tokenizer().count_text(s)
                        }),
                )
            } else {
                (tracked && req.system.as_deref() == Some(self.prompt.system.as_str()))
                    .then_some(self.prompt.overhead_tokens)
            };
            let unchanged = self.s.unchanged(req.messages.len());
            self.s.request_tokens = self.s.transcript.request_tokens(&req, unchanged, overhead);
            // Actions owns a lossless JSON/table view of successful commands.
            // Only select excerpts when the model can also request a reread.
            self.s.preview = preview
                .filter(|_| tracked || readable(&self.tc, &req.tools))
                .map(|sources| {
                    let window =
                        self.routes
                            .resolve(&self.selection.model)
                            .as_deref()
                            .map(|route| {
                                rewrite_host::resolved_window(route, self.compact_max_context)
                            });
                    let remaining = window.filter(|w| w.max_context != 0).map_or(16000, |w| {
                        (w.max_context as usize)
                            .saturating_sub(self.s.request_tokens.estimate(&req, w))
                            .saturating_sub(req.max_output_tokens.unwrap_or_default() as usize)
                    });
                    sources.with_budget(remaining)
                });
            if self.guard_reasoning() {
                let approved = self
                    .reasoning_for_candidate(&req, &req.model, fixed)
                    .await?;
                req.reasoning = self.effort_to_send(&req.model, approved)?;
            }
            self.s
                .request_bodies
                .begin_request(unchanged.unwrap_or(0), tracked.then_some(self.s.prompt_rev));
            Ok(req)
        })
    }

    fn request_sha256(&mut self, req: &CompletionRequest) -> Result<String, CoreError> {
        let e = &self.s.request_edits;
        let unchanged = self.s.unchanged(req.messages.len()).unwrap_or(0);
        self.s.transcript.request_sha256(
            req,
            (!e.untracked && e.tools.is_none()).then_some(self.s.prompt_rev),
            unchanged,
        )
    }

    fn reclaim_request(&mut self, req: CompletionRequest) {
        let unchanged = self.s.unchanged(req.messages.len()).unwrap_or(0);
        let context_edits = self.s.context_edits.take();
        let feedback_tail = self.s.feedback_tail.take();
        let mut edits = std::mem::take(&mut self.s.request_edits);
        let req_tokens = std::mem::take(&mut self.s.request_tokens);
        self.s.request_bodies.invalidate_from(unchanged);
        self.prompt.tools = edits.tools.take();
        if edits.untracked {
            self.s.transcript = RenderedTranscriptCache::default();
            if self.tool_view.is_none() && self.prompt.tools.is_none() {
                self.s.prompt_rev += 1;
                self.prompt.overhead_tokens = self.engine.token_accounting.estimate_request(
                    &[],
                    Some(&self.prompt.system),
                    &req.tools,
                    ReasoningReplayPolicy::None,
                );
            }
        } else {
            let mut msgs = edits.restore_messages(req.messages);
            if let Some((idx, orig)) = feedback_tail {
                msgs.truncate(idx);
                msgs.push(orig);
            }
            if let Some(edits) = context_edits {
                msgs = edits.restore(msgs);
            }
            self.s.transcript.reclaim_messages(msgs);
            self.s.transcript.reclaim_tokens(req_tokens);
        }
        self.s.offered = req.tools;
    }

    fn open<'a>(
        &'a mut self,
        req: &'a mut CompletionRequest,
    ) -> BoxFuture<'a, Result<Option<(BatchEventStream, ModelRef)>, CoreError>> {
        Box::pin(async move {
            let cancel = self.cancel.clone();
            if self.s.step_permit.is_none() {
                self.s.step_permit = Some(
                    self.tc
                        .engine
                        .admit_step(self.reserved_step.take(), self.tc.depth, &cancel)
                        .await?,
                );
            }
            self.s.stream_permit = Some(self.engine.admit_model_stream(self.depth, &cancel).await?);
            self.s.opened = None;
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(None),
                r = self.validate() => r?,
            }
            let res = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(None),
                o = async {
                    match self.explicit_route {
                        Some(route) => self.open_explicit(req, route).await,
                        None => self.open_fallback(req).await,
                    }
                } => o,
            };
            let failed_steps = std::mem::take(&mut self.s.failed_steps);
            if !cancel.is_cancelled() {
                for (attempt, reason) in failed_steps {
                    self.record_effort_downgrade(attempt, Some(&reason)).await?;
                }
            }
            match res {
                Ok((st, model)) => {
                    self.s.serving_model = Some(model.clone());
                    // After an in-stream rejection only a collected round
                    // shows which effort the model takes.
                    if !self.s.rejected_in_stream {
                        self.record_opened_effort().await?;
                    }
                    Ok(Some((st, model)))
                }
                Err(_) if cancel.is_cancelled() => Ok(None),
                Err(e) => Err(e),
            }
        })
    }

    fn failed<'a>(&'a mut self, failure: &'a Failure) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async move {
            (self.s.stream_permit, self.s.step_permit) = (None, None);
            if let Some(att) = self.s.active_account_attempt.take()
                && let Some(hooks) = self.engine.active_hook_dispatcher(self.session)
            {
                let (http_status, retry_after_secs, error_class) = match &failure.error {
                    CoreError::Provider(pe) => {
                        let info = classify_attempt_error(pe, att.attempt_id.clone());
                        (
                            info.http_status,
                            info.retry_after_secs,
                            Some(info.error_class),
                        )
                    }
                    CoreError::Cancelled => (None, None, Some("cancelled".to_owned())),
                    _ => (None, None, Some("internal".to_owned())),
                };
                self.emit_provider_attempt(
                    &hooks,
                    ProviderAttemptReport {
                        provider: att.provider,
                        model: att.model,
                        account_id: att.account_id,
                        attempt_id: att.attempt_id,
                        outcome: "mid_stream_error",
                        http_status,
                        retry_after_secs,
                        latency_ms: att.started.elapsed().as_millis() as u64,
                        input_tokens: None,
                        output_tokens: None,
                        error_class,
                    },
                )
                .await;
            }
            if self.cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if !failure.saw_text
                && !failure.saw_tool_call
                && let CoreError::Provider(pe) = &failure.error
                && let Some(EffortAttempt { model, sent, .. }) = self.s.opened.clone()
                && self.step_effort_down(&model, sent, pe)
            {
                self.s.rejected_in_stream = true;
                self.discard_failed_step(failure).await?;
                return Ok(true);
            }
            let dl = deadline::current();
            let retry = self.retry_delay(failure).await;
            if self.cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if let Some(wait) = retry {
                self.discard_failed_step(failure).await?;
                self.s.retries += 1;
                // Retries can wait minutes in total. Record each one so
                // clients show why the turn has not moved.
                let notice = kernel::round_retry::RoundRetry::new(
                    self.message,
                    u32::try_from(self.s.retries).unwrap_or(u32::MAX),
                    u32::try_from(self.engine.round_retry_waits.len()).unwrap_or(u32::MAX),
                    wait,
                    &failure.error.to_string(),
                );
                self.emit_batch(vec![notice.event(self.session)]).await?;
                tracing::warn!(name: "round_retry", session = %self.session, retry = self.s.retries, error = %failure.error, "provider round failed; waiting {wait:?} before retry");
                let preempt = self.sampling_preempt();
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => {}
                    () = kernel::wait_preempt(preempt.as_ref()) => return Ok(false),
                    () = tokio::time::sleep(wait) => {}
                }
                if self.cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                if dl.as_deref().is_none_or(|d| d.stage() < Stage::Final) {
                    return Ok(true);
                }
            }
            if failure.step_started
                && let Some(route) = self.explicit_route
            {
                route.finalize(Some(core_route_failure_class(&failure.error, &self.cancel)))?;
            }
            Ok(false)
        })
    }

    fn collected<'a>(
        &'a mut self,
        round: &'a Round,
        offered: &'a [ToolSchema],
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.s.stream_permit = None;
            self.record_opened_effort().await?;
            if let Some(att) = self.s.active_account_attempt.take()
                && let Some(hooks) = self.engine.active_hook_dispatcher(self.session)
            {
                self.emit_provider_attempt(
                    &hooks,
                    ProviderAttemptReport {
                        provider: att.provider,
                        model: att.model,
                        account_id: att.account_id,
                        attempt_id: att.attempt_id,
                        outcome: "ok",
                        http_status: Some(200),
                        retry_after_secs: None,
                        latency_ms: att.started.elapsed().as_millis() as u64,
                        input_tokens: round.tokens.map(|t| t.input),
                        output_tokens: round.tokens.map(|t| t.output),
                        error_class: None,
                    },
                )
                .await;
            }
            if self.ran_known_tool.as_deref() == Some(&false) {
                let known = round.tool_calls.iter().any(|c| {
                    kernel::tools::is_offered(offered, &c.name)
                        || (self.tool_view.is_none()
                            && self.tc.resources.resolve_tool(&c.name).is_some())
                });
                if let Some(ran) = self.ran_known_tool.as_deref_mut() {
                    *ran = known;
                }
            }
            if let Some(route) = self.explicit_route {
                route.finalize(None)?;
                self.s.route_candidate = None;
            }
            self.s.serving_model = None;
            self.s.used_fallback = false;
            self.s.reasoning_tokens = round.tokens.map(|t| t.reasoning);
            self.s.last_finish = Some(round.finish);
            self.s.output_tokens = round.tokens.map(|t| t.output);
            if !round.tool_calls.is_empty() {
                self.s.empty_turns = 0;
            }
            if let Some(t) = round.tokens {
                self.s
                    .total_tokens
                    .get_or_insert_with(TokenUsage::default)
                    .add(t);
            }
            self.s.retries = 0;
            self.s.rounds += 1;
            Ok(())
        })
    }

    // After an effort was refused in the stream, `collected` first records which one works.
    fn ends_step_with_output(&self) -> bool {
        !self.s.rejected_in_stream
    }

    fn before_end<'a>(&'a mut self) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async move {
            let proj = self.engine.store.read_projection_core(self.session).await?;
            let parts = proj
                .session
                .messages
                .iter()
                .find(|r| r.id == self.message)
                .and_then(|r| r.parts.get(r.last_step_start.unwrap_or(0)..))
                .unwrap_or_default();
            if parts
                .iter()
                .any(|p| matches!(p, PartProjection::Text { text, .. } if !text.trim().is_empty()))
            {
                self.s.empty_turns = 0;
                return Ok(false);
            }
            let has_r = parts.iter().any(
                |p| matches!(p, PartProjection::Reasoning { text, .. } if !text.trim().is_empty()),
            ) || self.s.reasoning_tokens.is_some_and(|n| n > 0);
            if (!has_r && self.s.last_finish != Some(FinishReason::Length))
                || self.s.empty_turns >= kernel::EMPTY_TURN_NOTICES
                || self.cancel.is_cancelled()
                || deadline::current().is_some_and(|d| d.stage() >= Stage::Final)
            {
                return Ok(false);
            }
            self.s.empty_turns += 1;
            let todo = kernel::tools::is_offered(self.offered_tools(), kernel::tools::TODO);
            let evs = kernel::empty_turn_events(self.session, parts, self.s.output_tokens, todo);
            self.emit_batch(evs).await?;
            Ok(true)
        })
    }

    fn done(&self) -> bool {
        self.s.tool_state.done
    }
    fn deadline_delivery_tool(&self) -> Result<Option<&str>, CoreError> {
        Ok(messages::delivery_tool(&self.resources, &self.s.offered))
    }
    fn compact_max_context(&self) -> u32 {
        self.compact_max_context
    }
    fn compaction(&self) -> Option<&dyn crate::modules::Compaction> {
        self.tc.modules.compaction.as_deref()
    }
    fn compaction_prompt(
        &self,
    ) -> (
        usize,
        hya_domain::domain::context_tokens::TokenAccountingMode,
    ) {
        (
            self.prompt.overhead_tokens,
            self.engine.token_accounting.mode(),
        )
    }
    fn tool_contract(&self, name: &str) -> Option<Arc<crate::tool::ToolContract>> {
        Some(self.binding.resolve_tool(name)?.contract)
    }
    fn served_price(&mut self, model: &ModelRef) -> Option<crate::provider::ModelCost> {
        self.routes.resolve(model)?.capabilities().cost
    }

    fn served_route(&self, m: &ModelRef) -> Option<(ReasoningReplayPolicy, bool)> {
        self.routes
            .cached(m)
            .map(|r| (r.reasoning_replay_policy(), r.sends_tool_images()))
    }
}
