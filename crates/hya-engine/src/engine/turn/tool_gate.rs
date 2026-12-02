//! Tool-step preparation and execution for the harness's `ToolGate`: hooks,
//! permissions, tool context, file snapshots, output capping, and steer
//! notices around the call.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine as _;
use futures::stream::{FuturesUnordered, StreamExt};
use hya_proto::permission::{
    PermissionAttribution, PermissionBatch, PermissionGroup, PermissionOutcome as AuditOutcome,
    PermissionSource,
};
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
    step_number: u32,
    mixed_audit: Option<BatchAudit>,
}

#[derive(Default)]
struct PreparedStep {
    calls: HashMap<ToolCallId, Result<PreparedCall, String>>,
    permission: Option<ToolPermission>,
    generation: u64,
    fs_generation: u64,
    audit: Option<BatchAudit>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct AuditDecision {
    generation: u64,
    outcome: AuditOutcome,
    source: PermissionSource,
    rules: Vec<String>,
    groups: Vec<String>,
    grants: Vec<hya_proto::permission::PermissionGrantRef>,
}

impl AuditDecision {
    fn authorization(&self) -> hya_proto::permission::ToolAuthorization {
        hya_proto::permission::ToolAuthorization {
            snapshot_generation: self.generation,
            outcome: self.outcome,
            source: self.source,
            rule_ids: self.rules.clone(),
            grants: self.grants.clone(),
        }
    }

    fn new(
        generation: u64,
        approval: Option<&CallApproval>,
        permission: Option<&ToolPermission>,
        outcome: AuditOutcome,
    ) -> Self {
        let mut rules = approval
            .into_iter()
            .flat_map(CallApproval::rule_ids)
            .map(|(tier, selector)| format!("{tier}:{selector}"))
            .collect::<Vec<_>>();
        rules.sort_unstable();
        rules.dedup();
        let grants = match (approval, permission) {
            (Some(approval), Some(permission)) => permission.grant_audit_refs(approval.grants()),
            _ => Vec::new(),
        };
        let source = if !grants.is_empty() {
            PermissionSource::User
        } else if !rules.is_empty() {
            PermissionSource::Rule
        } else {
            PermissionSource::Mode
        };
        Self {
            generation,
            outcome,
            source,
            rules,
            groups: Vec::new(),
            grants,
        }
    }
}

struct BatchAudit {
    order: Vec<ToolCallId>,
    initial: HashMap<ToolCallId, AuditDecision>,
    actual: HashMap<ToolCallId, AuditDecision>,
    groups: HashMap<hya_tool::permission_batch::ApprovalGroupKey, String>,
}

impl BatchAudit {
    fn new(calls: &[ToolCall]) -> Self {
        Self::for_order(calls.iter().map(|call| call.call).collect())
    }

    fn for_order(order: Vec<ToolCallId>) -> Self {
        Self {
            order,
            initial: HashMap::new(),
            actual: HashMap::new(),
            groups: HashMap::new(),
        }
    }

    fn new_groups(&mut self, asks: &[GroupedAsk]) -> Vec<PermissionGroup> {
        let mut groups = Vec::new();
        for ask in asks {
            self.groups.entry(ask.key.clone()).or_insert_with(|| {
                let key = ask.key.id();
                groups.push(PermissionGroup {
                    key: key.clone(),
                    pattern: ask.key.pattern.clone(),
                });
                key
            });
        }
        groups
    }

    #[allow(clippy::too_many_arguments)]
    fn event(
        &self,
        session: SessionId,
        message: MessageId,
        step: u32,
        generation: u64,
        groups: Vec<PermissionGroup>,
        settled: bool,
        closes_step: bool,
    ) -> Event {
        let mut batch = PermissionBatch {
            snapshot_generation: generation,
            step,
            first_call: self.order[0],
            settled,
            closes_step,
            allowed_count: 0,
            denied_count: 0,
            pending_count: 0,
            denied_calls: Vec::new(),
            attribution: Vec::new(),
            groups,
            closed_groups: Vec::new(),
        };
        if settled {
            batch.closed_groups.extend(self.groups.values().cloned());
            batch.closed_groups.sort_unstable();
        }
        let mut by_authority = HashMap::new();
        for (ordinal, id) in self.order.iter().enumerate() {
            let initial = self.initial.get(id);
            let decision = if settled {
                self.actual
                    .get(id)
                    .filter(|actual| initial != Some(*actual))
            } else {
                initial
            };
            let Some(decision) = decision else { continue };
            match decision.outcome {
                AuditOutcome::Allowed => batch.allowed_count += 1,
                AuditOutcome::Denied => batch.denied_count += 1,
                AuditOutcome::Pending => batch.pending_count += 1,
            }
            let override_generation =
                (decision.generation != generation).then_some(decision.generation);
            let next = batch.attribution.len();
            let index = *by_authority.entry(decision).or_insert(next);
            if index == next {
                batch.attribution.push(PermissionAttribution {
                    start: ordinal,
                    count: 1,
                    stride: None,
                    additional_runs: Vec::new(),
                    bitset_b64: None,
                    outcome: decision.outcome,
                    groups: decision.groups.clone(),
                    rule_ids: decision.rules.clone(),
                    grants: decision.grants.clone(),
                    source: Some(decision.source),
                    generation: override_generation,
                });
            } else {
                let attribution = &mut batch.attribution[index];
                let (start, count, stride) =
                    if let Some(run) = attribution.additional_runs.last_mut() {
                        (run.start, &mut run.count, Some(&mut run.stride))
                    } else {
                        (attribution.start, &mut attribution.count, None)
                    };
                let distance = stride
                    .as_ref()
                    .map_or(attribution.stride.unwrap_or(1), |distance| **distance);
                if *count == 1 {
                    *count += 1;
                    if let Some(stride) = stride {
                        *stride = ordinal - start;
                    } else if ordinal != start + 1 {
                        attribution.stride = Some(ordinal - start);
                    }
                } else if ordinal - start == *count * distance {
                    *count += 1;
                } else {
                    attribution
                        .additional_runs
                        .push(hya_proto::permission::PermissionOrdinalRun {
                            start: ordinal,
                            count: 1,
                            stride: 1,
                        });
                }
            }
        }
        for attribution in &mut batch.attribution {
            let Some(last) = attribution.additional_runs.last() else {
                continue;
            };
            let span = last.start + (last.count - 1) * last.stride - attribution.start + 1;
            let bytes = span.div_ceil(8);
            // Compare only the JSON fields that differ between encodings.
            let encoded_len = (bytes * 4).div_ceil(3) + r#","bitset_b64":"""#.len();
            let run_fields = serde_json::to_vec(&attribution.additional_runs)
                .unwrap_or_else(|_| unreachable!("ordinal runs serialize"))
                .len()
                + r#","additional_runs":"#.len();
            let count = attribution.count
                + attribution
                    .additional_runs
                    .iter()
                    .map(|run| run.count)
                    .sum::<usize>();
            let stride_field = attribution
                .stride
                .map_or(0, |stride| r#","stride":"#.len() + stride.to_string().len());
            if encoded_len + count.to_string().len()
                >= run_fields + stride_field + attribution.count.to_string().len()
            {
                continue;
            }
            let mut packed = vec![0u8; bytes];
            let mut set_run = |start: usize, count: usize, stride: usize| {
                for index in 0..count {
                    let offset = start + index * stride - attribution.start;
                    packed[offset / 8] |= 1 << (offset % 8);
                }
            };
            set_run(
                attribution.start,
                attribution.count,
                attribution.stride.unwrap_or(1),
            );
            for run in &attribution.additional_runs {
                set_run(run.start, run.count, run.stride);
            }
            attribution.bitset_b64 =
                Some(base64::engine::general_purpose::STANDARD_NO_PAD.encode(packed));
            attribution.count = count;
            attribution.stride = None;
            attribution.additional_runs.clear();
        }
        // A denied span already identifies every call in request order.
        // Singletons also keep the original ID for common sparse denials.
        batch.denied_calls.extend(
            batch
                .attribution
                .iter()
                .filter(|run| {
                    run.outcome == AuditOutcome::Denied
                        && run.count == 1
                        && run.additional_runs.is_empty()
                })
                .map(|run| self.order[run.start]),
        );
        Event::PermissionBatchDecided {
            session,
            message,
            batch: Box::new(batch),
        }
    }

    fn changed(&self) -> bool {
        !self.groups.is_empty()
            || self
                .actual
                .iter()
                .any(|(id, actual)| self.initial.get(id) != Some(actual))
    }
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
        audit: &mut Option<AuditDecision>,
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
                let result = authorize_invocation(
                    call.invocation,
                    permission,
                    message,
                    call.call,
                    call.own_call,
                )
                .await;
                let (decided_generation, outcome) = match &result {
                    Ok((_, current)) => (*current, AuditOutcome::Allowed),
                    Err(_) => (generation, AuditOutcome::Denied),
                };
                let mut evidence = AuditDecision::new(decided_generation, None, None, outcome);
                if call.own_call {
                    evidence.source = PermissionSource::User;
                }
                *audit = Some(evidence);
                return result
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
            let mut evidence = AuditDecision::new(
                generation,
                Some(&decision),
                Some(permission),
                AuditOutcome::Denied,
            );
            if !consent.is_empty() && evidence.grants.is_empty() {
                evidence.source = PermissionSource::User;
            }
            *audit = Some(evidence);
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
                    if let Some(evidence) = audit {
                        evidence.outcome = AuditOutcome::Allowed;
                    }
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
    pub(super) fn begin_step(&mut self, step: u32, mixed_order: Option<Vec<ToolCallId>>) {
        self.state.step_number = step;
        self.state.mixed_audit = mixed_order.map(BatchAudit::for_order);
        self.state.step_lifetime = Some(
            self.engine
                .session_permissions
                .grants
                .begin_step(self.session),
        );
    }

    pub(super) async fn end_step(&mut self) -> Result<(), CoreError> {
        let checkpoint = self
            .engine
            .flush_permission_budget(self.session, self.actor_claim)
            .await;
        self.state.step_lifetime = None;
        checkpoint
    }

    pub(super) async fn prepare_step(&mut self, calls: &[&ToolCall]) -> Result<(), CoreError> {
        let mut events = Vec::new();
        self.prepare(calls, &mut events).await?;
        if !events.is_empty() {
            self.engine
                .emit_batch_for_actor(self.actor_claim, self.session, events)
                .await?;
        }
        Ok(())
    }

    async fn prepare(
        &mut self,
        calls: &[&ToolCall],
        events: &mut Vec<Event>,
    ) -> Result<(), CoreError> {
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
        events.extend(inputs.iter().filter_map(|(call, input)| {
            let input = input.as_ref().ok()?;
            (!self.own_call && *input != call.input).then(|| Event::ToolPartUpdated {
                session: self.session,
                message: self.message,
                part: call.part,
                state: hya_proto::ToolPartState::Running {
                    input: input.clone(),
                },
            })
        }));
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

    pub(super) async fn execute_step(
        &mut self,
        calls: Vec<ToolCall>,
        before: Vec<Event>,
        last_batch: bool,
    ) -> Result<(), CoreError> {
        let result = self.partition_step_boxed(calls, before, last_batch).await;
        self.state.step = PreparedStep::default();
        result
    }

    #[inline(never)]
    fn partition_step_boxed<'b>(
        &'b mut self,
        calls: Vec<ToolCall>,
        before: Vec<Event>,
        last_batch: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), CoreError>> + Send + 'b>>
    {
        Box::pin(self.partition_step(calls, before, last_batch))
    }

    #[inline(never)]
    fn call_ready_boxed<'b>(
        &'b mut self,
        tc: ToolCall,
        consent: Result<CallConsent, PermissionError>,
        refresh: bool,
        checkpoint: bool,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<CallProgress, CoreError>> + Send + 'b>,
    > {
        Box::pin(self.call_ready(tc, consent, refresh, checkpoint))
    }

    async fn partition_step(
        &mut self,
        calls: Vec<ToolCall>,
        mut before: Vec<Event>,
        last_batch: bool,
    ) -> Result<(), CoreError> {
        let prepared = self
            .prepare(&calls.iter().collect::<Vec<_>>(), &mut before)
            .await;
        if let Err(error) = prepared {
            if !before.is_empty() {
                self.engine
                    .emit_batch_for_actor(self.actor_claim, self.session, before)
                    .await?;
            }
            return Err(error);
        }
        let mut audit = BatchAudit::new(&calls);
        let mixed = self.state.mixed_audit.is_some();
        if let Some(mixed) = &self.state.mixed_audit {
            audit.groups.clone_from(&mixed.groups);
        }
        let finished = self.cancel.child_token();
        let _finish = finished.clone().drop_guard();
        let mut asks = Vec::new();
        let mut groups = Vec::new();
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
                    _ = self.cancel.cancelled() => break,
                    result = prepare => result,
                };
                let mut evidence_groups = match &result {
                    Ok((pending, _, _)) => audit.new_groups(pending),
                    Err(_) => Vec::new(),
                };
                groups.append(&mut evidence_groups);
                let outcome = match &result {
                    Err(_) => AuditOutcome::Denied,
                    Ok((_, wait, _)) if !wait.is_empty() => AuditOutcome::Pending,
                    Ok(_) if decision.is_denied() => AuditOutcome::Denied,
                    Ok(_) => AuditOutcome::Allowed,
                };
                let mut evidence = AuditDecision::new(
                    self.state.step.generation,
                    Some(&decision),
                    Some(permission),
                    outcome,
                );
                if let Ok((pending, _, _)) = &result {
                    evidence
                        .groups
                        .extend(pending.iter().map(|ask| audit.groups[&ask.key].clone()));
                    evidence.groups.sort_unstable();
                    evidence.groups.dedup();
                }
                audit.initial.insert(call.call, evidence);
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
        } else {
            ready.extend(
                calls
                    .into_iter()
                    .map(|call| (call, Ok(CallConsent::default()))),
            );
        }
        let generation = self.state.step.generation;
        if (!mixed && !audit.initial.is_empty()) || !groups.is_empty() {
            before.push(audit.event(
                self.session,
                self.message,
                self.state.step_number,
                generation,
                groups,
                false,
                false,
            ));
        }
        if !before.is_empty() {
            let committed = self
                .engine
                .store
                .commit_durable(self.actor_claim, self.session, before)
                .await?;
            self.engine.emit_committed(committed).await;
        }
        self.state.step.audit = Some(audit);
        if !asks.is_empty() {
            let permission = self.state.step.permission();
            let plane = permission.plane();
            self.engine
                .publish_step_approvals(permission, &plane, generation, asks, finished.clone())
                .await;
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
            // Polling and group publication can wake parked members in
            // chunks. The step boundary is independent of those chunks.
            let checkpoint = last_batch && ready.len() == 0 && parked.is_empty();
            match self
                .call_ready_boxed(call, consent, refresh, checkpoint)
                .await?
            {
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
                    let audit = self
                        .state
                        .step
                        .audit
                        .as_mut()
                        .unwrap_or_else(|| unreachable!("delegated batch"));
                    let groups = audit.new_groups(&asks);
                    if !groups.is_empty() {
                        let notice = Event::PermissionBatchDecided {
                            session: self.session,
                            message: self.message,
                            batch: Box::new(PermissionBatch {
                                snapshot_generation: generation,
                                step: self.state.step_number,
                                first_call: call.call,
                                settled: false,
                                closes_step: false,
                                allowed_count: 0,
                                denied_count: 0,
                                pending_count: 1,
                                denied_calls: Vec::new(),
                                attribution: Vec::new(),
                                groups,
                                closed_groups: Vec::new(),
                            }),
                        };
                        self.engine
                            .emit_batch_for_actor(self.actor_claim, self.session, vec![notice])
                            .await?;
                    }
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
        let mut audit = self
            .state
            .step
            .audit
            .take()
            .unwrap_or_else(|| unreachable!("delegated batch"));
        if let Some(mixed) = &mut self.state.mixed_audit {
            mixed.actual.extend(audit.initial);
            mixed.actual.extend(audit.actual);
            mixed.groups = audit.groups;
            if !last_batch {
                return Ok(());
            }
            audit = self
                .state
                .mixed_audit
                .take()
                .unwrap_or_else(|| unreachable!("mixed step"));
        }
        // A cancelled or vetoed last call can skip its completion transaction.
        self.engine
            .flush_permission_budget(self.session, self.actor_claim)
            .await?;
        let ledger = &self.engine.session_permissions.grants;
        let step_end = if last_batch {
            Some(ledger.mutation.lock().await)
        } else {
            None
        };
        let closes_step = last_batch && ledger.has_step_grant(self.session);
        if last_batch {
            self.state.step_lifetime = None;
        }
        if closes_step || audit.changed() {
            let event = audit.event(
                self.session,
                self.message,
                self.state.step_number,
                generation,
                Vec::new(),
                true,
                closes_step,
            );
            let envelopes = self
                .engine
                .store
                .commit_durable(self.actor_claim, self.session, vec![event])
                .await?;
            drop(step_end);
            self.engine.emit_committed(envelopes).await;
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
        self.begin_step(0, None);
        let result = match self.prepare_step(&[&tc]).await {
            Ok(()) => Box::pin(self.call_ready(tc, Ok(CallConsent::default()), false, true)).await,
            Err(error) => Err(error),
        };
        self.state.step = PreparedStep::default();
        let checkpoint = self.end_step().await;
        let result = result?;
        checkpoint?;
        match result {
            CallProgress::Complete(succeeded, error) => Ok((succeeded, error)),
            CallProgress::Parked(..) => unreachable!("a direct call handles its own approvals"),
        }
    }

    async fn call_ready(
        &mut self,
        mut tc: ToolCall,
        consent: Result<CallConsent, PermissionError>,
        refresh: bool,
        checkpoint: bool,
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
        let mut actual = None;
        let mut own_audit = None;
        let mut final_authorization = None;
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
                                        &mut actual,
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
                                            &mut actual,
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
                                        engine,
                                        actor_claim,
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
                                            let result = staged_guard
                                                .scope(permission.execute_tool(
                                                    resolved.tool.as_ref(),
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
                                    .await?;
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
        if let Some(audit) = &mut state.step.audit {
            if let Some(evidence) = actual {
                if state.mixed_audit.is_some() || audit.initial.get(&tc.call) != Some(&evidence) {
                    final_authorization = Some(Box::new(evidence.authorization()));
                }
                audit.actual.insert(tc.call, evidence);
            } else if refresh
                && matches!(result, Err(ToolError::Permission(_)))
                && let Some(initial) = audit.initial.get(&tc.call)
            {
                let mut denied = initial.clone();
                denied.outcome = AuditOutcome::Denied;
                denied.groups.clear();
                denied.source = PermissionSource::User;
                final_authorization = Some(Box::new(denied.authorization()));
                audit.actual.insert(tc.call, denied);
            }
        } else if own_call && let Some(evidence) = actual {
            let generation = evidence.generation;
            let audit = BatchAudit {
                order: vec![tc.call],
                initial: HashMap::from([(tc.call, evidence)]),
                actual: HashMap::new(),
                groups: HashMap::new(),
            };
            own_audit = Some(audit.event(
                session,
                message,
                state.step_number,
                generation,
                Vec::new(),
                false,
                false,
            ));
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
        events.extend(own_audit);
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
        let mut event = match (cleanup_error.as_ref(), result) {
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
        match &mut event {
            Event::ToolResult { authorization, .. } | Event::ToolError { authorization, .. } => {
                *authorization = final_authorization;
            }
            _ => unreachable!("tool completion is a result or error"),
        }
        events.push(event);
        events.extend(observation(
            session,
            false,
            stamps_by_path.into_values().collect(),
        ));
        let (budget_events, budget_committed) = if checkpoint && !cancel.is_cancelled() {
            engine
                .permission_budget_checkpoint(session)
                .await
                .map_or((Vec::new(), None), |budget| {
                    (budget.events, Some(budget.on_commit))
                })
        } else {
            (Vec::new(), None)
        };
        let on_committed: Option<Box<dyn FnOnce() + Send>> =
            (retains_artifact || budget_committed.is_some()).then(|| {
                Box::new(move || {
                    if retains_artifact {
                        artifact_guard.disarm();
                    }
                    if let Some(committed) = budget_committed {
                        committed();
                    }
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
                    staged: budget_events,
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
