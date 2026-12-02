//! Tool-step preparation and execution for the harness's `ToolGate`: hooks,
//! permissions, tool context, file snapshots, output capping, and steer
//! notices around the call.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::stream::{FuturesUnordered, StreamExt};
use hya_proto::{ActorClaim, Event, MessageId, SessionId, ToolCallId, ToolName, ToolSchema};
use hya_tool::effects::{EffectClass, Exclusivity, ResourceKey, ToolCallEffects};
use hya_tool::permission_batch::{
    BatchDecision, BatchInvocation, CallApproval, CallConsent, GrantId, GroupedAsk, ParkedApproval,
};
use hya_tool::{
    AgentDef, Invocation, PermissionError, PermissionPlane, ResolvedTool, ToolCtx, ToolError,
};
use tokio::sync::Mutex;

use super::super::file_snapshot::{FileCapture, observation};
use super::super::permissions::{LiveParentRoots, ToolPermission};
use super::super::roots::SessionWorkspace;
use super::super::tool_completion::ToolHookContext;
use super::super::tool_error::{tool_error_message_value, tool_error_value};
use super::super::{AgentSpec, SessionEngine, authorize_invocation};
use super::bash_artifact::BashArtifactGuard;
use super::messages::hidden_behind;
use crate::TurnBinding;
use crate::error::CoreError;
use crate::hooks::{HookPoint, activation_hook_for};
use crate::kernel::{ToolCall, WorkspaceWatches};
use crate::runtime_registry::CompiledResourceView;
use crate::store_bridge::{SessionStoreExt as _, ToolResultBatch};
use tokio_util::sync::CancellationToken;

/// One round's tool calls.
pub(super) struct TurnToolGate<'a> {
    pub(super) engine: &'a SessionEngine,
    pub(super) session: SessionId,
    pub(super) message: MessageId,
    pub(super) binding: &'a TurnBinding,
    pub(super) resources: &'a Arc<CompiledResourceView>,
    pub(super) agents: &'a Arc<[AgentDef]>,
    pub(super) agent: &'a AgentSpec,
    pub(super) external_dirs: &'a [PathBuf],
    pub(super) workspace: &'a SessionWorkspace,
    pub(super) actor_claim: Option<&'a ActorClaim>,
    pub(super) guidance: &'a Option<Arc<str>>,
    pub(super) cancel: &'a tokio_util::sync::CancellationToken,
    pub(super) state: &'a mut ToolState,
    /// Engine handle for nested tool calls, cloned once per turn on first use.
    pub(super) nested_engine: &'a mut Option<Arc<SessionEngine>>,
    pub(super) parent_session: Option<SessionId>,
    /// Tool schemas the round's request offered.
    pub(super) offered: &'a [ToolSchema],
    /// Parent links between the session and its tree root.
    pub(super) depth: u32,
    /// The user issued this call themself: its permission plane approves
    /// it as theirs ([`hya_tool::PermissionPlane::approving_own_call`]).
    pub(super) own_call: bool,
}

#[derive(Default)]
pub(super) struct ToolState {
    pub(super) done: bool,
    pub(super) overloaded: bool,
    /// No `tool.execute.after` notices until the round ends.
    pub(super) defer_notices: bool,
    step: PreparedStep,
    step_lifetime: Option<super::super::scoped_grants::GrantLifetime>,
}

#[derive(Default)]
struct PreparedStep {
    calls: HashMap<ToolCallId, Result<PreparedCall, String>>,
    permission: Option<ToolPermission>,
    generation: u64,
    fs_generation: u64,
}

struct PreparedCall {
    input: serde_json::Value,
    tool: Result<(ResolvedTool, Invocation), ToolError>,
    effects: Option<ToolCallEffects>,
    approval: Option<PreparedApproval>,
}

struct PreparedApproval {
    decision: CallApproval,
    paths: PathFence,
}

struct DeferredApproval {
    asks: Vec<GroupedAsk>,
    wait: ParkedApproval,
    consent: CallConsent,
    generation: u64,
}

#[allow(clippy::large_enum_variant)]
enum CallProgress {
    Complete(bool, Option<String>),
    Parked(ToolCall, DeferredApproval),
}

async fn wait_for_approval(
    call: ToolCall,
    wait: ParkedApproval,
    consent: CallConsent,
    predecessors: Vec<CancellationToken>,
    done: CancellationToken,
) -> (
    ToolCall,
    Result<CallConsent, PermissionError>,
    CancellationToken,
) {
    let result = match hya_tool::deadline::current() {
        Some(run) if !wait.is_empty() => {
            let deadline =
                tokio::time::Instant::now() + run.remaining().saturating_sub(run.grace());
            wait.wait_until(consent, deadline).await
        }
        _ => wait.wait(consent).await,
    };
    if result.is_ok() {
        for predecessor in predecessors {
            predecessor.cancelled().await;
        }
    }
    (call, result, done)
}

struct PathFence {
    fs_generation: u64,
    revisions: Vec<(PathBuf, Option<(u64, u64)>)>,
}

impl PathFence {
    fn new(
        decision: &CallApproval,
        workdir: &Path,
        watches: &WorkspaceWatches,
        fs_generation: u64,
    ) -> Self {
        let revisions = decision
            .watched_paths(workdir)
            .map(|path| {
                let revision = watches.path_revision(&path);
                (path, revision)
            })
            .collect();
        Self {
            fs_generation,
            revisions,
        }
    }

    fn is_current(&self, watches: &WorkspaceWatches, fs_generation: u64) -> bool {
        self.revisions.is_empty()
            || (self.fs_generation == fs_generation
                && self
                    .revisions
                    .iter()
                    .all(|(path, revision)| watches.path_revision(path) == *revision))
    }
}

fn decide_batch(
    snapshot: &dyn hya_tool::permission_batch::BatchSnapshot,
    calls: &[BatchInvocation<'_>],
    workdir: &Path,
) -> BatchDecision {
    #[cfg(test)]
    tests::record_batch_size(calls.len());
    snapshot.batch_decide(snapshot.resolve_step(calls, workdir))
}

fn batch_invocation<'a>(
    call: ToolCallId,
    resolved: &'a ResolvedTool,
    invocation: &'a Invocation,
    own_call: bool,
    input: &'a serde_json::Value,
) -> BatchInvocation<'a> {
    BatchInvocation {
        call,
        invocation,
        tool: resolved.tool.name(),
        permission: resolved.permission,
        own_call,
        input: Some(input),
    }
}

fn authorizations(decision: BatchDecision) -> impl Iterator<Item = (ToolCallId, CallApproval)> {
    decision
        .allowed
        .into_iter()
        .chain(
            decision
                .needs_approval
                .into_iter()
                .map(|pending| (pending.call, pending.approval)),
        )
        .chain(
            decision
                .denied
                .into_iter()
                .map(|(call, _, approval)| (call, approval)),
        )
}

impl PreparedStep {
    fn permission(&self) -> &ToolPermission {
        let Some(permission) = &self.permission else {
            unreachable!("resolved call has a permission view");
        };
        permission
    }

    #[allow(clippy::too_many_arguments)]
    async fn authorize(
        &self,
        call: BatchInvocation<'_>,
        workdir: &Path,
        watches: &WorkspaceWatches,
        message: MessageId,
        mut prepared: Option<PreparedApproval>,
        consent: &mut CallConsent,
        deferred: &mut Option<DeferredApproval>,
    ) -> Result<
        (
            PermissionPlane,
            u64,
            Option<PathFence>,
            Vec<GrantId>,
            Option<LiveParentRoots>,
        ),
        ToolError,
    > {
        let permission = self.permission();
        let mut prepared_generation = self.generation;
        loop {
            let (generation, plane, snapshot) = permission.step_view();
            if snapshot.is_none() && (call.own_call || plane.invocation_model().is_none()) {
                return authorize_invocation(
                    call.invocation,
                    permission,
                    message,
                    call.call,
                    call.own_call,
                )
                .await
                .map(|(plane, generation)| (plane, generation, None, Vec::new(), None));
            }
            let plane = plane.for_tool_call(message, call.call);
            let plane = if call.own_call {
                plane.approving_own_call()
            } else {
                plane
            };
            let PreparedApproval {
                mut decision,
                paths,
            } = match prepared.take() {
                Some(result)
                    if generation == prepared_generation
                        && result.paths.is_current(watches, self.fs_generation) =>
                {
                    result
                }
                _ => {
                    let decision = if let Some(snapshot) = &snapshot {
                        let batch =
                            decide_batch(snapshot.as_ref(), std::slice::from_ref(&call), workdir);
                        authorizations(batch)
                            .next()
                            .unwrap_or_else(|| unreachable!("one invocation produces one decision"))
                            .1
                    } else {
                        plane.legacy_call_approval(&call).await
                    };
                    let paths = PathFence::new(&decision, workdir, watches, self.fs_generation);
                    PreparedApproval { decision, paths }
                }
            };
            let parent_roots = permission.live_parent_roots().await;
            permission.apply_grants(call.call, &mut decision, parent_roots.as_ref());
            let mut grants: Vec<_> = decision.grants().collect();
            grants.sort_unstable_by_key(|id| id.0);
            grants.dedup();
            if !call.own_call {
                let (asks, wait, accepted) = decision
                    .park_with_consent(&plane, std::mem::take(consent))
                    .await?;
                if !wait.is_empty() {
                    *deferred = Some(DeferredApproval {
                        asks,
                        wait,
                        consent: accepted,
                        generation,
                    });
                    return Err(ToolError::Cancelled);
                }
                *consent = accepted;
            }
            let model = plane
                .invocation_model()
                .unwrap_or(hya_tool::PermissionModel::Default);
            let plane = permission
                .approve_step_call(
                    &mut decision,
                    plane,
                    call.invocation,
                    model,
                    generation,
                    consent,
                    !call.own_call,
                )
                .await?;
            match plane {
                Some(plane) if permission.generation() == generation => {
                    return Ok((plane, generation, Some(paths), grants, parent_roots));
                }
                Some(_) => {}
                None => {
                    // Retain the checks only while these revisions still match.
                    prepared = Some(PreparedApproval { decision, paths });
                    prepared_generation = generation;
                }
            }
        }
    }
}

impl TurnToolGate<'_> {
    pub(super) fn begin_step(&mut self) {
        self.state.step_lifetime = Some(
            self.engine
                .session_permissions
                .grants
                .begin_step(self.session),
        );
    }

    pub(super) fn end_step(&mut self) {
        self.state.step_lifetime = None;
    }

    pub(super) async fn prepare_step(&mut self, calls: &[&ToolCall]) -> Result<(), CoreError> {
        self.state.step = PreparedStep::default();
        let mut step = PreparedStep::default();
        self.engine.validate_actor_claim(self.actor_claim).await?;
        let activation_hooks = activation_hook_for(self.session);
        let tool_hooks = self.engine.active_hook_dispatcher(self.session);
        let before = tool_hooks
            .as_ref()
            .filter(|hooks| hooks.handles(HookPoint::ToolExecuteBefore));
        let mut inputs = Vec::with_capacity(calls.len());
        for &call in calls {
            if self.cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let input = if let Some(hooks) = before {
                let context = ToolHookContext {
                    session: self.session,
                    message: self.message,
                    call: call.call,
                    tool: &call.name,
                };
                let input = context
                    .apply_tool_execute_before_hooks(hooks, call.input.clone())
                    .await;
                if activation_hooks
                    .as_ref()
                    .is_some_and(|hooks| !hooks.is_healthy())
                {
                    return Err(CoreError::Cancelled);
                }
                input
            } else {
                Ok(call.input.clone())
            };
            inputs.push((call, input));
        }
        let rewritten = inputs
            .iter()
            .filter_map(|(call, input)| {
                let input = input.as_ref().ok()?;
                (!self.own_call && *input != call.input).then(|| Event::ToolPartUpdated {
                    session: self.session,
                    message: self.message,
                    part: call.part,
                    state: hya_proto::ToolPartState::Running {
                        input: input.clone(),
                    },
                })
            })
            .collect::<Vec<_>>();
        if !rewritten.is_empty() {
            self.engine
                .emit_batch_for_actor(self.actor_claim, self.session, rewritten)
                .await?;
        }
        for (call, input) in inputs {
            let prepared = input.map(|input| {
                let tool = self.resolve_call_tool(call, &input);
                let effects = tool.as_ref().ok().map(|(resolved, _)| {
                    let mut effects = resolved.call_effects(&input, self.binding.workdir());
                    if effects.effect_class == EffectClass::WorkspaceWrite
                        && !self.engine.post_write.is_empty()
                    {
                        // Normalizers may do work beyond the target.
                        effects.exclusivity = Exclusivity::Exclusive;
                    }
                    effects
                });
                PreparedCall {
                    effects,
                    input,
                    tool,
                    approval: None,
                }
            });
            step.calls.insert(call.call, prepared);
        }
        let batch: Vec<_> = calls
            .iter()
            .filter_map(|call| {
                let prepared = step.calls[&call.call].as_ref().ok()?;
                let (resolved, invocation) = prepared.tool.as_ref().ok()?;
                Some(batch_invocation(
                    call.call,
                    resolved,
                    invocation,
                    self.own_call,
                    &prepared.input,
                ))
            })
            .collect();
        if !batch.is_empty() {
            let perm_t = hya_proto::bench::phase::start();
            let permission = self
                .engine
                .tool_call_permission(
                    self.binding,
                    self.session,
                    &self.agent.name,
                    self.external_dirs,
                    self.workspace,
                    activation_hooks.as_ref(),
                )
                .await?;
            let (generation, plane, snapshot) = permission.step_view();
            let decisions: Vec<_> = if let Some(snapshot) = snapshot {
                authorizations(decide_batch(
                    snapshot.as_ref(),
                    &batch,
                    self.binding.workdir(),
                ))
                .collect()
            } else if !self.own_call {
                let mut decisions = Vec::with_capacity(batch.len());
                for call in &batch {
                    decisions.push((call.call, plane.legacy_call_approval(call).await));
                }
                decisions
            } else {
                Vec::new()
            };
            for (call, approval) in decisions {
                let Some(Ok(prepared)) = step.calls.get_mut(&call) else {
                    unreachable!("vetoed calls are excluded from decisions");
                };
                let paths = PathFence::new(
                    &approval,
                    self.binding.workdir(),
                    &self.engine.workspace_watches,
                    step.fs_generation,
                );
                prepared.approval = Some(PreparedApproval {
                    decision: approval,
                    paths,
                });
            }
            step.permission = Some(permission);
            step.generation = generation;
            hya_proto::bench::phase::end(hya_proto::bench::phase::PERMISSION, perm_t);
        }
        self.state.step = step;
        Ok(())
    }

    pub(super) async fn execute_step(&mut self, calls: Vec<ToolCall>) -> Result<(), CoreError> {
        let result = self.partition_step_boxed(calls).await;
        self.state.step = PreparedStep::default();
        result
    }

    #[inline(never)]
    fn partition_step_boxed<'b>(
        &'b mut self,
        calls: Vec<ToolCall>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), CoreError>> + Send + 'b>>
    {
        Box::pin(self.partition_step(calls))
    }

    #[inline(never)]
    fn call_ready_boxed<'b>(
        &'b mut self,
        tc: ToolCall,
        consent: Result<CallConsent, PermissionError>,
        refresh: bool,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<CallProgress, CoreError>> + Send + 'b>,
    > {
        Box::pin(self.call_ready(tc, consent, refresh))
    }

    async fn partition_step(&mut self, calls: Vec<ToolCall>) -> Result<(), CoreError> {
        self.prepare_step(&calls.iter().collect::<Vec<_>>()).await?;
        let finished = self.cancel.child_token();
        let _finish = finished.clone().drop_guard();
        let mut asks = Vec::new();
        let mut ready = Vec::new();
        let mut parked = FuturesUnordered::new();
        let mut earlier_writes = HashMap::<PathBuf, CancellationToken>::new();
        let mut earlier_write_keys = Vec::<(ResourceKey, CancellationToken)>::new();
        if let Some(permission) = &self.state.step.permission {
            let plane = permission.plane();
            let parent_roots = permission.live_parent_roots().await;
            for call in calls {
                let prepared = self
                    .state
                    .step
                    .calls
                    .get(&call.call)
                    .and_then(|call| call.as_ref().ok());
                let Some(approval) = prepared.and_then(|call| call.approval.as_ref()) else {
                    ready.push((call, Ok(CallConsent::default())));
                    continue;
                };
                // Test the grant overlay without changing the prepared decision.
                // Authorization selects and charges the live grants again.
                let mut decision = approval.decision.clone();
                permission.apply_grants(call.call, &mut decision, parent_roots.as_ref());
                let call_plane = plane.for_tool_call(self.message, call.call);
                let prepare = decision.park(&call_plane);
                let result = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return Ok(()),
                    result = prepare => result,
                };
                match result {
                    Ok((pending, wait, consent)) => {
                        let paths = decision.file_targets().collect::<Vec<_>>();
                        let writes = matches!(call.name.as_str(), "write" | "edit" | "apply_patch");
                        let keys = prepared
                            .and_then(|call| call.effects.as_ref())
                            .into_iter()
                            .flat_map(|effects| &effects.write_set);
                        let mut predecessors: Vec<_> = keys
                            .clone()
                            .flat_map(|key| {
                                earlier_write_keys
                                    .iter()
                                    .filter(move |(earlier, _)| key.overlaps(earlier))
                                    .map(|(_, done)| done.clone())
                            })
                            .collect();
                        if writes {
                            predecessors.extend(
                                paths
                                    .iter()
                                    .filter_map(|&path| earlier_writes.get(path).cloned()),
                            );
                        }
                        if wait.is_empty() && predecessors.is_empty() {
                            ready.push((call, Ok(consent)));
                            continue;
                        }
                        asks.extend(pending);
                        let done = tokio_util::sync::CancellationToken::new();
                        if writes {
                            for path in paths {
                                earlier_writes.insert(path.to_owned(), done.clone());
                            }
                        }
                        for key in keys {
                            earlier_write_keys.push((key.clone(), done.clone()));
                        }
                        parked.push(wait_for_approval(call, wait, consent, predecessors, done));
                    }
                    Err(error) => ready.push((call, Err(error))),
                }
            }
            if !asks.is_empty() {
                self.engine
                    .publish_step_approvals(
                        permission,
                        &plane,
                        self.state.step.generation,
                        asks,
                        finished.clone(),
                    )
                    .await;
            }
        } else {
            ready.extend(
                calls
                    .into_iter()
                    .map(|call| (call, Ok(CallConsent::default()))),
            );
        }
        let mut ready = ready.into_iter();
        loop {
            if self.cancel.is_cancelled() {
                break;
            }
            let (call, consent, done, refresh) = if let Some((call, consent)) = ready.next() {
                (call, consent, CancellationToken::new(), false)
            } else {
                let next = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => break,
                    next = parked.next() => next,
                };
                let Some((call, consent, done)) = next else {
                    break;
                };
                (call, consent, done, true)
            };
            match self.call_ready_boxed(call, consent, refresh).await? {
                CallProgress::Complete(..) => done.cancel(),
                CallProgress::Parked(
                    call,
                    DeferredApproval {
                        asks,
                        wait,
                        consent,
                        generation,
                    },
                ) => {
                    let permission = self.state.step.permission();
                    self.engine
                        .publish_step_approvals(
                            permission,
                            &permission.plane(),
                            generation,
                            asks,
                            finished.clone(),
                        )
                        .await;
                    parked.push(wait_for_approval(call, wait, consent, Vec::new(), done));
                }
            }
        }
        Ok(())
    }

    fn resolve_call_tool(
        &self,
        call: &ToolCall,
        input: &serde_json::Value,
    ) -> Result<(ResolvedTool, Invocation), ToolError> {
        let resolved = self
            .resources
            .resolve_tool(&call.name)
            .ok_or_else(|| ToolError::Other(format!("unknown tool: {}", call.name)))?;
        // The model's offer does not bind the user's own call.
        if !self.own_call
            && let Some(exclusive) = hidden_behind(
                self.offered,
                self.engine.exclusive_tool.as_deref(),
                &call.name,
            )
        {
            return Err(ToolError::Other(format!(
                "`{}` is not offered here: call it from a `{exclusive}` program",
                call.name,
            )));
        }
        let invocation = resolved.invocation(input)?;
        Ok((resolved, invocation))
    }

    /// Run `tc` and record its outcome; returns `(succeeded, error_message)`.
    /// An `Err` ends the turn.
    pub(super) async fn call(&mut self, tc: ToolCall) -> Result<(bool, Option<String>), CoreError> {
        self.begin_step();
        let result = match self.prepare_step(&[&tc]).await {
            Ok(()) => Box::pin(self.call_ready(tc, Ok(CallConsent::default()), false)).await,
            Err(error) => Err(error),
        };
        self.state.step = PreparedStep::default();
        self.end_step();
        match result? {
            CallProgress::Complete(succeeded, error) => Ok((succeeded, error)),
            CallProgress::Parked(..) => unreachable!("a direct call handles its own approvals"),
        }
    }

    async fn call_ready(
        &mut self,
        mut tc: ToolCall,
        consent: Result<CallConsent, PermissionError>,
        refresh: bool,
    ) -> Result<CallProgress, CoreError> {
        let Some(prepared) = self.state.step.calls.remove(&tc.call) else {
            unreachable!("step contains call");
        };
        let &mut Self {
            engine,
            session,
            message,
            binding,
            resources,
            agents,
            agent: live_agent,
            external_dirs,
            workspace,
            actor_claim,
            guidance,
            cancel,
            ref mut state,
            ref mut nested_engine,
            parent_session,
            offered,
            depth,
            own_call,
        } = self;
        engine.validate_actor_claim(actor_claim).await?;
        let activation_hooks = activation_hook_for(session);
        let hook_context = ToolHookContext {
            session,
            message,
            call: tc.call,
            tool: &tc.name,
        };
        let dispatcher = engine.active_hook_dispatcher(session);
        let before_hooks = dispatcher
            .as_ref()
            .filter(|hooks| hooks.handles(HookPoint::ToolExecuteBefore));
        let tool_hooks = dispatcher
            .as_ref()
            .filter(|hooks| hooks.handles(HookPoint::ToolExecuteAfter))
            .cloned();
        let PreparedCall {
            input,
            tool,
            effects,
            approval,
        } = match prepared {
            Ok(prepared) => prepared,
            Err(reason) => {
                let message_text = format!("blocked by plugin: {reason}");
                let value = tool_error_message_value("blocked", &message_text);
                engine
                    .emit_for_actor(
                        actor_claim,
                        session,
                        tc.error_event(session, message, message_text.clone(), Some(value)),
                    )
                    .await?;
                return Ok(CallProgress::Complete(false, Some(message_text)));
            }
        };
        tc.input = input;
        if own_call {
            let envelopes = engine
                .store
                .commit_durable(
                    actor_claim,
                    session,
                    vec![Event::ToolCallRequested {
                        session,
                        message,
                        part: tc.part,
                        call: tc.call,
                        name: ToolName::new(tc.name.as_str()),
                        input: tc.input.clone(),
                        provider_data: None,
                    }],
                )
                .await?;
            engine.emit_committed(envelopes).await;
        }
        let input_for_after = tool_hooks.as_ref().map(|_| tc.input.clone());
        let staged_guard = engine.open_staged_events(session, tc.call);
        let started = std::time::Instant::now();
        let mut file_capture = FileCapture::default();
        let nested_stamps = Arc::new(Mutex::new(BTreeMap::new()));
        let mut ends_turn = false;
        let nested_overload = Arc::new(AtomicBool::new(false));
        let mut notices = hya_tool::Notices::Allowed;
        let mut ran_mutating_tool = false;
        let mut deferred = None;
        let collect_tool = async {
            Ok::<_, CoreError>(match &tool {
                Ok((resolved, invocation)) => {
                    let result_policy = resolved.tool.result_policy();
                    let (mut consent, rejected) = match consent {
                        Ok(consent) => (consent, None),
                        Err(error) => (CallConsent::default(), Some(error)),
                    };
                    let authorized =
                        match engine.stream_governor.check_leaf(resolved, session, depth) {
                            _ if rejected.is_some() => Err(ToolError::Permission(
                                rejected.unwrap_or_else(|| unreachable!("parked denial")),
                            )),
                            Err(error) => Err(error),
                            Ok(()) => {
                                let perm_t = hya_proto::bench::phase::start();
                                let authorized = state
                                    .step
                                    .authorize(
                                        batch_invocation(
                                            tc.call, resolved, invocation, own_call, &tc.input,
                                        ),
                                        binding.workdir(),
                                        &engine.workspace_watches,
                                        message,
                                        if refresh { None } else { approval },
                                        &mut consent,
                                        &mut deferred,
                                    )
                                    .await;
                                hya_proto::bench::phase::end(
                                    hya_proto::bench::phase::PERMISSION,
                                    perm_t,
                                );
                                authorized
                            }
                        };
                    let admitted = authorized.and_then(
                        |(authorized, generation, paths, grants, parent_roots)| {
                            engine
                                .stream_governor
                                .leaf(resolved, session, depth)
                                .map(|permit| {
                                    (authorized, generation, paths, grants, parent_roots, permit)
                                })
                        },
                    );
                    let result = match admitted {
                        Ok((
                            authorized,
                            mut generation,
                            mut paths,
                            mut grants,
                            mut parent_roots,
                            permit,
                        )) => {
                            let mut extensions =
                                hya_tool::ExtensionPlanes::new().with(agents.clone());
                            if let Some(parent) = parent_session {
                                extensions.insert(hya_tool::ParentSession(parent));
                            }
                            if !engine.post_write.is_empty() {
                                extensions.insert(engine.post_write.clone());
                            }
                            let mut ctx = ToolCtx {
                                workdir: binding.workdir().to_path_buf(),
                                roots: workspace.roots.clone(),
                                cancel: cancel.clone(),
                                session: Some(session),
                                operation: hya_tool::ToolOperation::from_tool_call(tc.call)
                                    .with_actor_claim(actor_claim.copied()),
                                permission: authorized,
                                interaction: engine.interaction.for_session(session),
                                skills: resources.skill_plane(),
                                artifacts: engine.artifacts,
                                schemas: engine.schemas.clone(),
                                nested: hya_tool::NestedToolPlane::disconnected(),
                                extensions,
                                guidance: guidance.clone(),
                            };
                            let visibility = if own_call {
                                crate::hooks::ToolVisibilityOutcome::Preserve
                            } else {
                                engine
                                    .tool_visibility_outcome(
                                        session,
                                        Some(&live_agent.name),
                                        resources,
                                        depth,
                                    )
                                    .await
                            };
                            let leaf = Arc::new(std::sync::Mutex::new(permit));
                            let nested = super::super::nested_tools::TurnNestedTools {
                                engine: Arc::clone(
                                    nested_engine.get_or_insert_with(|| Arc::new(engine.clone())),
                                ),
                                binding: binding.clone(),
                                resources: Arc::clone(resources),
                                agent: live_agent.name.clone(),
                                session,
                                depth,
                                overloaded: nested_overload.clone(),
                                leaf: Arc::downgrade(&leaf),
                                message,
                                actor_claim: actor_claim.copied(),
                                external_dirs: external_dirs.into(),
                                workspace: workspace.clone(),
                                activation_hooks: activation_hooks.clone(),
                                before_hooks: before_hooks.cloned(),
                                after_hooks: tool_hooks.clone(),
                                effects: Default::default(),
                                caller: resolved.tool.name().to_string(),
                                stamps: Arc::clone(&nested_stamps),
                                base: ctx.clone(),
                                visibility,
                            };
                            ctx.nested = hya_tool::NestedToolPlane::new(Arc::new(nested));
                            // Permission and plugin hooks can await. Recheck at the
                            // actual dispatch boundary so takeover cannot turn a
                            // previously valid resident into an unfenced launch.
                            engine.validate_actor_claim(actor_claim).await?;
                            let cap_t = hya_proto::bench::phase::start();
                            file_capture = Box::pin(FileCapture::full(
                                resolved.tool.name(),
                                &tc.input,
                                binding.workdir(),
                            ))
                            .await;
                            hya_proto::bench::phase::end(
                                hya_proto::bench::phase::FILE_CAPTURE,
                                cap_t,
                            );
                            let permission = state.step.permission();
                            let mut policy_stale = false;
                            let result = loop {
                                engine.validate_actor_claim(actor_claim).await?;
                                if policy_stale
                                    || paths.as_ref().is_some_and(|paths| {
                                        !paths.is_current(
                                            &engine.workspace_watches,
                                            state.step.fs_generation,
                                        )
                                    })
                                {
                                    match state
                                        .step
                                        .authorize(
                                            batch_invocation(
                                                tc.call, resolved, invocation, own_call, &tc.input,
                                            ),
                                            binding.workdir(),
                                            &engine.workspace_watches,
                                            message,
                                            None,
                                            &mut consent,
                                            &mut deferred,
                                        )
                                        .await
                                    {
                                        Ok((
                                            authorized,
                                            current,
                                            current_paths,
                                            current_grants,
                                            current_roots,
                                        )) => {
                                            parent_roots = current_roots;
                                            grants = current_grants;
                                            ctx.permission = authorized;
                                            generation = current;
                                            paths = current_paths;
                                            policy_stale = false;
                                            // Authorization can await a reply after the claim check.
                                            continue;
                                        }
                                        Err(error) => {
                                            file_capture = FileCapture::default();
                                            break Err(error);
                                        }
                                    }
                                }
                                let result = permission
                                    .dispatch_granted(
                                        generation,
                                        &grants,
                                        parent_roots.as_ref(),
                                        async {
                                            ran_mutating_tool = resolved.permission
                                                != hya_tool::ToolPermission::ReadOnly
                                                || effects.as_ref().is_some_and(|effects| {
                                                    effects.effect_class != EffectClass::ReadOnly
                                                        || effects.exclusivity
                                                            == Exclusivity::Exclusive
                                                });
                                            let exec_t = hya_proto::bench::phase::start();
                                            let result =
                                                staged_guard
                                                    .scope(resolved.tool.execute(
                                                        &ctx,
                                                        std::mem::take(&mut tc.input),
                                                    ))
                                                    .await;
                                            hya_proto::bench::phase::end(
                                                hya_proto::bench::phase::EXECUTE,
                                                exec_t,
                                            );
                                            result
                                        },
                                    )
                                    .await;
                                if let Some(result) = result {
                                    break result;
                                }
                                policy_stale = true;
                            };
                            drop(leaf);
                            ends_turn = result.is_ok() && resolved.tool.ends_turn();
                            if let Ok(output) = &result {
                                notices = resolved.tool.notices(output);
                            }
                            result
                        }
                        Err(error) => Err(error),
                    };
                    (result, result_policy)
                }
                Err(_) => (
                    Err(ToolError::Cancelled),
                    hya_tool::ToolResultPolicy::Default,
                ),
            })
        };
        let (result, result_policy) = tokio::select! {
            biased;
            () = cancel.cancelled() => (Err(ToolError::Cancelled), hya_tool::ToolResultPolicy::Default),
            result = collect_tool => result?,
        };
        if let Some(deferred) = deferred {
            state.step.calls.insert(
                tc.call,
                Ok(PreparedCall {
                    input: tc.input.clone(),
                    tool,
                    effects,
                    approval: None,
                }),
            );
            return Ok(CallProgress::Parked(tc, deferred));
        }
        let result = match tool {
            Err(error) if !cancel.is_cancelled() => Err(error),
            _ => result,
        };
        state.overloaded |= matches!(&result, Err(ToolError::Overloaded(_)))
            || nested_overload.load(Ordering::Relaxed);
        if ran_mutating_tool {
            state.step.fs_generation += 1;
        }
        let mut artifact_guard =
            BashArtifactGuard::capture(tc.name.as_str(), result.as_ref().ok(), binding.workdir());
        let time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        engine.validate_actor_claim(actor_claim).await?;
        let mut file_capture = Some(file_capture);
        let mut pre_capture = if tool_hooks.is_none() {
            let cap_t = hya_proto::bench::phase::start();
            let captured = Box::pin(
                file_capture
                    .take()
                    .unwrap_or_else(|| unreachable!("file_capture available"))
                    .finish(
                        &engine.store,
                        session,
                        message,
                        tc.call,
                        result.as_ref().ok(),
                        (&engine.workspace_watches, binding.workdir()),
                    ),
            )
            .await?;
            hya_proto::bench::phase::end(hya_proto::bench::phase::FILE_CAPTURE, cap_t);
            Some(captured)
        } else {
            None
        };
        let mut stamps_by_path = std::mem::take(&mut *nested_stamps.lock().await);
        let completion = engine.lock_tool_completion(session, cancel).await?;
        let replacement = match (tool_hooks.as_deref(), input_for_after) {
            (Some(hooks), Some(input)) => {
                hook_context
                    .apply_tool_execute_after_hooks(
                        hooks,
                        &staged_guard,
                        input,
                        &result,
                        time_ms,
                        // The user's own call has no model round to read a notice in.
                        !(own_call
                            || ends_turn
                            || notices != hya_tool::Notices::Allowed
                            || state.done
                            || state.defer_notices),
                        cancel,
                    )
                    .await
            }
            _ => None,
        };
        let staged_eligible = result.is_ok();
        let (blobs, changed, stamps) = match pre_capture.take() {
            Some(captured) => captured,
            None => {
                let cap_t = hya_proto::bench::phase::start();
                let captured = Box::pin(
                    file_capture
                        .take()
                        .unwrap_or_else(|| unreachable!("file_capture available"))
                        .finish(
                            &engine.store,
                            session,
                            message,
                            tc.call,
                            result.as_ref().ok(),
                            (&engine.workspace_watches, binding.workdir()),
                        ),
                )
                .await?;
                hya_proto::bench::phase::end(hya_proto::bench::phase::FILE_CAPTURE, cap_t);
                captured
            }
        };
        let mut events: Vec<_> = changed.into_iter().collect();
        let replaced = replacement.is_some();
        let mut result = replacement.unwrap_or(result);
        if activation_hooks
            .as_ref()
            .is_some_and(|hooks| !hooks.is_healthy())
        {
            if !events.is_empty() {
                engine
                    .emit_tool_result_with_staged(
                        actor_claim,
                        session,
                        ToolResultBatch {
                            blobs,
                            events,
                            staged: Vec::new(),
                        },
                        Vec::new(),
                        None,
                        completion,
                        cancel,
                    )
                    .await?;
            }
            return Err(CoreError::Cancelled);
        }
        if let Ok(output) = &mut result {
            artifact_guard.remove_unowned_path(output);
        }
        stamps_by_path.extend(stamps.into_iter().map(|file| (file.path.clone(), file)));
        // A result that withheld notices but does not reach the model as the
        // tool returned it leaves what it showed pending: what was staged
        // with it (an acknowledgement) is dropped, and the round's later
        // results get no notice of it either.
        let withheld = notices != hya_tool::Notices::Allowed;
        state.defer_notices |= notices == hya_tool::Notices::NotInRound || (withheld && replaced);
        // Cap every tool after hooks, before durable publication. User-issued
        // shell turns cap in place without spilling to the artifact store.
        let result = result.map(|output| {
            if own_call {
                hya_core::output_cap::cap_tool_output_with_policy(output, result_policy)
            } else {
                hya_core::output_cap::cap_tool_output_spilling(
                    output,
                    result_policy,
                    &engine.artifacts.store(binding.workdir()),
                    tc.name.as_str(),
                )
            }
        });
        let retains_artifact = result
            .as_ref()
            .is_ok_and(|output| artifact_guard.retained_by(output));
        let cleanup_error = if retains_artifact {
            None
        } else {
            artifact_guard.discard().err()
        };
        let tool_succeeded = result.is_ok() && cleanup_error.is_none();
        let error_text = result.as_ref().err().map(ToString::to_string);
        state.done |= ends_turn && tool_succeeded;
        let event = match (cleanup_error.as_ref(), result) {
            (Some(error), _) => {
                let value = match error {
                    CoreError::Tool(error) => Some(tool_error_value(error)),
                    _ => None,
                };
                tc.error_event(session, message, error.to_string(), value)
            }
            (None, Ok(mut output)) => {
                // Deadline notices ride the same result tail; after-hooks
                // appended theirs during `apply_tool_execute_after_hooks`.
                if !state.done
                    && let Some(deadline) = hya_tool::deadline::current()
                {
                    if let Some(stage) = deadline.take_notice(session) {
                        let delivery = super::hooks::delivery_tool(resources, offered);
                        let notice = deadline.notice(stage, delivery);
                        append_steer_notice(&mut output, &format!("\n\n{notice}"));
                    } else if let Some(clock) = deadline.take_clock(session) {
                        append_steer_notice(&mut output, &format!("\n\n{clock}"));
                    }
                }
                tc.result_event(session, message, output, time_ms)
            }
            (None, Err(error)) => tc.error_event(
                session,
                message,
                error.to_string(),
                Some(tool_error_value(&error)),
            ),
        };
        let staged = if staged_eligible
            && tool_succeeded
            && !(withheld && replaced)
            && !cancel.is_cancelled()
        {
            staged_guard.take()
        } else {
            drop(staged_guard);
            Vec::new()
        };
        events.push(event);
        events.extend(observation(
            session,
            false,
            stamps_by_path.into_values().collect(),
        ));
        let on_committed: Option<Box<dyn FnOnce() + Send>> = retains_artifact.then(|| {
            Box::new(move || {
                artifact_guard.disarm();
            }) as Box<dyn FnOnce() + Send>
        });
        let emit_t = hya_proto::bench::phase::start();
        engine
            .emit_tool_result_with_staged(
                actor_claim,
                session,
                ToolResultBatch {
                    blobs,
                    events,
                    staged: Vec::new(),
                },
                staged,
                on_committed,
                completion,
                cancel,
            )
            .await?;
        hya_proto::bench::phase::end(hya_proto::bench::phase::EMIT_RESULT, emit_t);
        if let Some(error) = cleanup_error {
            return Err(error);
        }
        Ok(CallProgress::Complete(tool_succeeded, error_text))
    }
}

/// Splice a steer notice into a tool result's model-facing text.
fn append_steer_notice(output: &mut serde_json::Value, notice: &str) {
    let serde_json::Value::Object(object) = output else {
        *output = serde_json::json!({
            "result": std::mem::take(output),
            "steer": notice.trim_start(),
        });
        return;
    };
    let (key, updated) = match (object.get("output"), object.get("steer")) {
        (Some(serde_json::Value::String(text)), _) => ("output", format!("{text}{notice}")),
        (_, Some(serde_json::Value::String(text))) => ("steer", format!("{text}{notice}")),
        _ => ("steer", notice.trim_start().to_string()),
    };
    object.insert(key.to_string(), serde_json::Value::String(updated));
}

#[cfg(test)]
#[path = "tool_gate_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tool_staging_tests.rs"]
mod staging_tests;
