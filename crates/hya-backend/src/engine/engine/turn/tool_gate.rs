//! Tool-step preparation and execution for the harness's `ToolGate`: hooks,
//! permissions, tool context, file snapshots, output capping, and steer
//! notices around the call.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use base64::Engine as _;
use futures::FutureExt as _;
use futures::stream::{FuturesUnordered, StreamExt};
use hya_native_v3_wire::domain::permission::{
    PermissionAttribution, PermissionBatch, PermissionGroup, PermissionOutcome as AuditOutcome,
    PermissionSource,
};
use hya_native_v3_wire::domain::{
    ActorClaim, Event, MessageId, SessionId, ToolCallId, ToolName, ToolSchema,
};
use hya_tool::effects::{
    Candidate, EffectClass, EffectQuery, Exclusivity, ReportedEffects, ToolCallEffects,
};
use hya_tool::permission_batch::{
    BatchDecision, BatchInvocation, CallApproval, CallConsent, GrantId, GroupedAsk, ParkedApproval,
};
use hya_tool::{
    AgentDef, Invocation, PermissionError, PermissionPlane, ResolvedTool, ToolCtx, ToolError,
};
use tokio::sync::Mutex;

use super::super::host_runtime::StagedEvent;
use super::super::permissions::{LiveParentRoots, ToolPermission};
use super::super::roots::SessionWorkspace;
use super::super::stream_governor::StreamGovernor;
use super::super::tool_completion::{StagedEventsGuard, ToolHookContext};
use super::super::tool_error::{tool_error_message_value, tool_error_value};
use super::super::tool_reservation::{self, Footprint, Reservation, ToolReservation};
use super::super::{AgentSpec, SessionEngine, authorize_invocation};
use super::bash_artifact::BashArtifactGuard;
use super::bash_capture::BashCapture;
use super::messages::hidden_behind;
use crate::core::error::CoreError;
use crate::core::kernel::file_snapshot::{BatchBlobBudget, FileCapture, observation};
use crate::core::kernel::{ToolCall, WorkspaceWatches};
use crate::engine::TurnBinding;
use crate::engine::hooks::{HookChain, HookPoint, TurnHookGrants, activation_hook_for};
use crate::engine::runtime_registry::CompiledResourceView;
use crate::engine::store_bridge::{SessionStoreExt as _, ToolResultBatch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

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
    pub(super) shell_jobs: TaskTracker,
    /// No `tool.execute.after` notices until the round ends.
    pub(super) defer_notices: bool,
    step: PreparedStep,
    hook_grants: TurnHookGrants,
    step_lifetime: Option<super::super::scoped_grants::GrantLifetime>,
    step_number: u32,
    mixed_audit: Option<BatchAudit>,
}

#[derive(Default)]
struct PreparedStep {
    calls: HashMap<ToolCallId, Result<PreparedCall, String>>,
    permission: Option<ToolPermission>,
    generation: u64,
    fs_generation: AtomicU64,
    activation_hooks: Option<Arc<HookChain>>,
    tool_hooks: Option<Arc<HookChain>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct AuditDecision {
    generation: u64,
    outcome: AuditOutcome,
    source: PermissionSource,
    rules: Vec<String>,
    groups: Vec<String>,
    grants: Vec<hya_native_v3_wire::domain::permission::PermissionGrantRef>,
}

impl AuditDecision {
    fn authorization(&self) -> hya_native_v3_wire::domain::permission::ToolAuthorization {
        hya_native_v3_wire::domain::permission::ToolAuthorization {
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
                    attribution.additional_runs.push(
                        hya_native_v3_wire::domain::permission::PermissionOrdinalRun {
                            start: ordinal,
                            count: 1,
                            stride: 1,
                        },
                    );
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
    reported: Option<Arc<ReportedEffects>>,
    approval: Option<PreparedApproval>,
}

struct PreparedApproval {
    generation: u64,
    decision: CallApproval,
    paths: PathFence,
}

struct DeferredApproval {
    asks: Vec<GroupedAsk>,
    wait: ParkedApproval,
    consent: CallConsent,
    generation: u64,
}

struct ScheduledCall {
    call: ToolCall,
    prepared: Result<PreparedCall, String>,
    consent: Option<Result<CallConsent, PermissionError>>,
    epoch: Option<u64>,
}

impl ScheduledCall {
    fn effects(&self) -> Option<&ToolCallEffects> {
        self.prepared.as_ref().ok()?.effects.as_ref()
    }

    fn shell_cwd(&self, workdir: &Path) -> Option<PathBuf> {
        let prepared = self.prepared.as_ref().ok()?;
        let (resolved, _) = prepared.tool.as_ref().ok()?;
        self.consent.as_ref()?.as_ref().ok()?;
        (resolved.tool.name() == "bash"
            && prepared.input["command"].is_string()
            && self.effects()?.exclusivity == Exclusivity::Exclusive)
            .then(|| shell_cwd(workdir, &prepared.input))
            .flatten()
    }
}

struct RunningFootprint {
    original: Option<ToolCallEffects>,
    current: Option<ToolCallEffects>,
    input: Option<(
        ResolvedTool,
        serde_json::Value,
        Option<Arc<ReportedEffects>>,
    )>,
}

impl RunningFootprint {
    fn new(slot: &ScheduledCall) -> Self {
        let input = slot.prepared.as_ref().ok().and_then(|prepared| {
            let (resolved, _) = prepared.tool.as_ref().ok()?;
            (resolved.has_declared_effects() || prepared.reported.is_some()).then(|| {
                (
                    resolved.clone(),
                    prepared.input.clone(),
                    prepared.reported.clone(),
                )
            })
        });
        Self {
            original: slot.effects().cloned(),
            current: None,
            input,
        }
    }
}

enum CallProgress<'a> {
    Complete(CompletedCall<'a>),
    Parked(ToolCall, PreparedCall, DeferredApproval),
    Retry(ScheduledCall),
}

enum CompletedCall<'a> {
    Blocked(ToolCall, String),
    Ran(Box<RanCall<'a>>),
}

struct RanCall<'a> {
    call: ToolCall,
    result: Result<serde_json::Value, ToolError>,
    result_policy: hya_tool::ToolResultPolicy,
    notices: hya_tool::Notices,
    ends_turn: bool,
    overloaded: bool,
    activation_hooks: Option<Arc<HookChain>>,
    after_hooks: Option<Arc<HookChain>>,
    input_for_after: Option<serde_json::Value>,
    effect: Option<EffectClass>,
    parallel_replacement: Option<Result<serde_json::Value, ToolError>>,
    file_capture: CompletionCapture,
    shell_cwd: Option<PathBuf>,
    shared_shell: bool,
    artifact_guard: BashArtifactGuard,
    staged_guard: StagedEventsGuard<'a>,
    stamps_by_path: BTreeMap<String, hya_native_v3_wire::domain::event::FileStamp>,
    time_ms: u64,
    reservation: Option<Arc<ToolReservation>>,
    actual: Option<AuditDecision>,
}

#[allow(clippy::large_enum_variant)]
enum CompletionCapture {
    Before(FileCapture, Option<ToolCallId>),
    Bash(BashCapture, Option<ToolCallId>),
}

#[derive(Default)]
struct CaptureWave {
    budget: BatchBlobBudget,
    checkpoint: Option<crate::core::kernel::ToolFileCheckpoint>,
}

// Retain the workspace reservation through the last shell's file receipt.
struct ShellSpan {
    capture: FileCapture,
    cwd: PathBuf,
    next: usize,
    reservation: Arc<ToolReservation>,
}

impl ShellSpan {
    fn accepts(&self, slot: Option<&ScheduledCall>, workdir: &Path) -> bool {
        slot.and_then(|slot| slot.shell_cwd(workdir))
            .is_some_and(|cwd| {
                // The first reservation covers the workspace and its explicit cwd.
                (cwd.starts_with(&self.cwd) || cwd.starts_with(workdir))
                    && self.capture.covers_shell_cwd(&cwd)
            })
    }
}

struct CallReceipt {
    batch: ToolResultBatch,
    staged: Vec<StagedEvent>,
    on_committed: Option<Box<dyn FnOnce() + Send>>,
    outcome: (bool, Option<String>),
    failure: Option<CoreError>,
    bash_capture: Option<BashCapture>,
    // The next conflicting call can only capture after this receipt publishes.
    reservation: Option<Arc<ToolReservation>>,
}

#[derive(Default)]
struct CompletionBatch {
    results: Vec<ToolResultBatch>,
    artifacts: Vec<Box<dyn FnOnce() + Send>>,
    callbacks: Vec<Box<dyn FnOnce() + Send>>,
    reservations: Vec<Arc<ToolReservation>>,
    has_staged: bool,
}

impl CompletionBatch {
    async fn publish(
        self,
        engine: &SessionEngine,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        completion: tokio::sync::OwnedMutexGuard<()>,
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        let emit_t = hya_native_v3_wire::domain::bench::phase::start();
        engine
            .publish_tool_results(
                actor_claim,
                session,
                self.results,
                self.artifacts,
                self.callbacks,
                self.reservations,
                completion,
                cancel,
            )
            .await?;
        hya_native_v3_wire::domain::bench::phase::end(
            hya_native_v3_wire::domain::bench::phase::EMIT_RESULT,
            emit_t,
        );
        Ok(())
    }
}

async fn wait_for_approval(
    index: usize,
    wait: ParkedApproval,
    consent: CallConsent,
) -> (usize, Result<CallConsent, PermissionError>) {
    let result = match hya_tool::deadline::current() {
        Some(run) => {
            let deadline =
                tokio::time::Instant::now() + run.remaining().saturating_sub(run.grace());
            wait.wait_until(consent, deadline).await
        }
        None => wait.wait(consent).await,
    };
    (index, result)
}

#[derive(Clone)]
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
        prepared: &mut Option<PreparedApproval>,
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
            let cached = match prepared.as_ref() {
                Some(result)
                    if generation == result.generation
                        && result
                            .paths
                            .is_current(watches, self.fs_generation.load(Ordering::Relaxed)) =>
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
                    let paths = PathFence::new(
                        &decision,
                        workdir,
                        watches,
                        self.fs_generation.load(Ordering::Relaxed),
                    );
                    prepared.insert(PreparedApproval {
                        generation,
                        decision,
                        paths,
                    })
                }
            };
            let mut decision = cached.decision.clone();
            let paths = cached.paths.clone();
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
                _ => {}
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
        let inputs = if let Some(hooks) = before {
            let mut inputs = Vec::with_capacity(calls.len());
            let mut wave: Vec<(&ToolCall, Option<ToolCallEffects>)> = Vec::new();
            let capacity = self
                .engine
                .stream_governor
                .step_tool_capacity(self.depth, false);
            for &call in calls {
                let effects = if hooks.needs_before_effects(&call.name, calls.len() > 1) {
                    self.resources
                        .resolve_tool(&call.name)
                        .map(|tool| call_effects(self.binding, &tool, &call.input, None))
                } else {
                    None
                };
                if wave.len() == capacity
                    || wave
                        .iter()
                        .any(|(_, previous)| schedule_conflict(previous.as_ref(), effects.as_ref()))
                {
                    inputs.extend(self.intercept_wave(hooks, &activation_hooks, &wave).await?);
                    wave.clear();
                }
                wave.push((call, effects));
            }
            inputs.extend(self.intercept_wave(hooks, &activation_hooks, &wave).await?);
            inputs
        } else {
            if self.cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            calls
                .iter()
                .map(|&call| (call, Ok(call.input.clone())))
                .collect()
        };
        let rewritten = inputs
            .iter()
            .filter_map(|(call, input)| {
                let input = input.as_ref().ok()?;
                (!self.own_call && *input != call.input).then(|| Event::ToolPartUpdated {
                    session: self.session,
                    message: self.message,
                    part: call.part,
                    state: hya_native_v3_wire::domain::ToolPartState::Running {
                        input: input.clone(),
                    },
                })
            })
            .collect::<Vec<_>>();
        events.extend(rewritten);
        for (call, input) in inputs {
            let prepared = input.map(|input| {
                let tool = self.resolve_call_tool(call, &input);
                let effects = tool
                    .as_ref()
                    .ok()
                    .map(|(resolved, _)| call_effects(self.binding, resolved, &input, None));
                PreparedCall {
                    effects,
                    input,
                    tool,
                    reported: None,
                    approval: None,
                }
            });
            step.calls.insert(call.call, prepared);
        }
        let mut queries =
            BTreeMap::<usize, (Arc<dyn EffectQuery>, Vec<(ToolCallId, Candidate<'_>)>)>::new();
        for call in calls {
            let Some((prepared, query)) =
                step.calls[&call.call].as_ref().ok().and_then(|prepared| {
                    let (resolved, _) = prepared.tool.as_ref().ok()?;
                    Some((prepared, resolved.effect_query.as_ref()?))
                })
            else {
                continue;
            };
            queries
                .entry(Arc::as_ptr(query).cast::<()>() as usize)
                .or_insert_with(|| (query.clone(), Vec::new()))
                .1
                .push((
                    call.call,
                    Candidate {
                        input: &prepared.input,
                        raw: if prepared.input == call.input {
                            call.raw_input.as_deref()
                        } else {
                            None
                        },
                    },
                ));
        }
        let workdir = self.binding.workdir();
        let reported =
            futures::future::join_all(queries.into_values().map(|(query, group)| async move {
                let (ids, candidates): (Vec<_>, Vec<_>) = group.into_iter().unzip();
                let effects = query.query(workdir, &candidates).await;
                (ids, effects)
            }));
        let reported = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(CoreError::Cancelled),
            effects = reported => effects,
        };
        for (ids, result) in reported {
            match result {
                Ok(effects) => {
                    for (id, effect) in ids.into_iter().zip(effects) {
                        let Some(Ok(prepared)) = step.calls.get_mut(&id) else {
                            unreachable!("only prepared calls are queried for effects");
                        };
                        let Ok((resolved, _)) = prepared.tool.as_ref() else {
                            unreachable!("prepared calls queried for effects have a resolved tool");
                        };
                        prepared.effects = Some(call_effects(
                            self.binding,
                            resolved,
                            &prepared.input,
                            Some(&effect),
                        ));
                        prepared.reported = Some(Arc::new(effect));
                    }
                }
                Err(error) => {
                    let reason = format!("v3 tool effects query: {error}");
                    for id in ids {
                        let Some(call) = step.calls.get_mut(&id) else {
                            unreachable!("queried calls belong to the step");
                        };
                        *call = Err(reason.clone());
                    }
                }
            }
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
            let perm_t = hya_native_v3_wire::domain::bench::phase::start();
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
                    0,
                );
                prepared.approval = Some(PreparedApproval {
                    generation,
                    decision: approval,
                    paths,
                });
            }
            step.permission = Some(permission);
            step.generation = generation;
            hya_native_v3_wire::domain::bench::phase::end(
                hya_native_v3_wire::domain::bench::phase::PERMISSION,
                perm_t,
            );
        }
        step.activation_hooks = activation_hooks;
        step.tool_hooks = tool_hooks;
        self.state.step = step;
        Ok(())
    }

    async fn intercept_wave<'a>(
        &self,
        hooks: &HookChain,
        activation_hooks: &Option<Arc<HookChain>>,
        wave: &[(&'a ToolCall, Option<ToolCallEffects>)],
    ) -> Result<Vec<(&'a ToolCall, Result<serde_json::Value, String>)>, CoreError> {
        let calls = futures::future::join_all(wave.iter().map(|(call, effects)| async move {
            let context = ToolHookContext {
                session: self.session,
                message: self.message,
                call: call.call,
                tool: &call.name,
                effect: effects.as_ref().map(|effects| effects.effect_class),
            };
            let input = context
                .apply_tool_execute_before_hooks(
                    hooks,
                    call.input.clone(),
                    &self.state.hook_grants,
                    self.binding.workdir(),
                )
                .await;
            (*call, input)
        }));
        let inputs = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(CoreError::Cancelled),
            inputs = calls => inputs,
        };
        if activation_hooks
            .as_ref()
            .is_some_and(|hooks| !hooks.is_healthy())
        {
            return Err(CoreError::Cancelled);
        }
        Ok(inputs)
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

    async fn partition_step(
        &mut self,
        calls: Vec<ToolCall>,
        mut before: Vec<Event>,
        last_batch: bool,
    ) -> Result<(), CoreError> {
        let mut classified_epoch = tool_reservation::WORKSPACE.epoch();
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

        let step = std::mem::take(&mut self.state.step);
        let mut prepared = step;
        let mut slots: Vec<_> = calls
            .into_iter()
            .map(|call| {
                let plan = prepared
                    .calls
                    .remove(&call.call)
                    .unwrap_or_else(|| unreachable!("prepared call"));
                Some(ScheduledCall {
                    call,
                    prepared: plan,
                    consent: Some(Ok(CallConsent::default())),
                    epoch: Some(classified_epoch),
                })
            })
            .collect();
        let step = prepared;
        let finished = self.cancel.child_token();
        let _finish = finished.clone().drop_guard();
        let mut parked = FuturesUnordered::new();
        let mut asks = Vec::new();
        let mut groups = Vec::new();
        if let Some(permission) = &step.permission {
            let plane = permission.plane();
            let parent_roots = permission.live_parent_roots().await;
            for (index, slot) in slots.iter_mut().enumerate() {
                let slot = slot
                    .as_mut()
                    .unwrap_or_else(|| unreachable!("undispatched call"));
                let Some(approval) = slot
                    .prepared
                    .as_ref()
                    .ok()
                    .and_then(|p| p.approval.as_ref())
                else {
                    continue;
                };
                let mut decision = approval.decision.clone();
                permission.apply_grants(slot.call.call, &mut decision, parent_roots.as_ref());
                let call_plane = plane.for_tool_call(self.message, slot.call.call);
                let result = tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => break,
                    result = decision.park(&call_plane) => result,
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
                let mut evidence =
                    AuditDecision::new(step.generation, Some(&decision), Some(permission), outcome);
                if let Ok((pending, _, _)) = &result {
                    evidence
                        .groups
                        .extend(pending.iter().map(|ask| audit.groups[&ask.key].clone()));
                    evidence.groups.sort_unstable();
                    evidence.groups.dedup();
                }
                audit.initial.insert(slot.call.call, evidence);
                match result {
                    Ok((_, wait, consent)) if wait.is_empty() => slot.consent = Some(Ok(consent)),
                    Ok((pending, wait, consent)) => {
                        asks.extend(pending);
                        slot.consent = None;
                        parked.push(wait_for_approval(index, wait, consent));
                    }
                    Err(error) => slot.consent = Some(Err(error)),
                }
            }
        }
        let generation = step.generation;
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
        if !asks.is_empty() {
            let permission = step.permission();
            self.engine
                .publish_step_approvals(
                    permission,
                    &permission.plane(),
                    generation,
                    asks,
                    finished.clone(),
                )
                .await;
        }
        let hashline = slots.iter().flatten().any(|slot| {
            slot.prepared
                .as_ref()
                .ok()
                .and_then(|p| p.tool.as_ref().ok())
                .is_some_and(|(tool, _)| tool.is_hashline_reader())
        });
        let capacity = self
            .engine
            .stream_governor
            .step_tool_capacity(self.depth, hashline);
        let nested_engine = Arc::clone(
            self.nested_engine
                .get_or_insert_with(|| Arc::new(self.engine.clone())),
        );
        let shell_jobs = self.state.shell_jobs.clone();
        let mut pending: BTreeSet<_> = (0..slots.len()).collect();
        let cancel = self.cancel.clone();
        let mut running = FuturesUnordered::new();
        let submissions = Arc::new(hya_tool::tool_host::Batch::default());
        let mut running_effects = BTreeMap::<usize, RunningFootprint>::new();
        let mut ready_completions = Vec::with_capacity(capacity);
        let mut failure = None;
        let mut footprint_dirty = false;
        let mut shell_span: Option<ShellSpan> = None;
        while !pending.is_empty() {
            let current_epoch = tool_reservation::WORKSPACE.epoch();
            if current_epoch != classified_epoch || footprint_dirty {
                for slot in slots.iter_mut().flatten() {
                    if let Ok(prepared) = &mut slot.prepared
                        && let Ok((resolved, _)) = &prepared.tool
                    {
                        let effects = call_effects(
                            self.binding,
                            resolved,
                            &prepared.input,
                            prepared.reported.as_deref(),
                        );
                        if prepared.effects.as_ref() != Some(&effects) {
                            prepared.approval = None;
                        }
                        prepared.effects = Some(effects);
                    }
                    slot.epoch = Some(current_epoch);
                }
                for footprint in running_effects.values_mut() {
                    if let Some((resolved, input, reported)) = &footprint.input {
                        let current =
                            call_effects(self.binding, resolved, input, reported.as_deref());
                        footprint.current =
                            (footprint.original.as_ref() != Some(&current)).then_some(current);
                    }
                }
                classified_epoch = current_epoch;
                footprint_dirty = false;
            }
            shell_span.take_if(|span| {
                !running_effects.contains_key(&span.next)
                    && (failure.is_some()
                        || cancel.is_cancelled()
                        || self.state.done
                        || !span.accepts(slots[span.next].as_ref(), self.binding.workdir()))
            });
            if failure.is_none() && !cancel.is_cancelled() && !self.state.done {
                let mut earlier = Vec::new();
                for &index in &pending {
                    if running_effects.len() == capacity
                        || shell_span.as_ref().is_some_and(|span| index > span.next)
                    {
                        break;
                    }
                    let Some(slot) = &slots[index] else {
                        let footprint = &running_effects[&index];
                        // A running candidate may still be authorizing. Keep
                        // its original footprint and any new alias in order.
                        earlier.push(footprint.original.clone());
                        if let Some(current) = &footprint.current {
                            earlier.push(Some(current.clone()));
                        }
                        continue;
                    };
                    let effects = slot.effects();
                    if slot.consent.is_none()
                        || (slot.consent.as_ref().is_some_and(Result::is_ok)
                            && earlier
                                .iter()
                                .any(|previous| schedule_conflict(previous.as_ref(), effects)))
                    {
                        earlier.push(effects.cloned());
                        continue;
                    }
                    let slot = slots[index]
                        .take()
                        .unwrap_or_else(|| unreachable!("ready call"));
                    earlier.push(slot.effects().cloned());
                    running_effects.insert(index, RunningFootprint::new(&slot));
                    running.push(
                        self.call_body_boxed(
                            index,
                            slot,
                            &step,
                            &nested_engine,
                            &shell_jobs,
                            shell_span
                                .as_ref()
                                .filter(|span| index == span.next)
                                .map(|span| (span.reservation.clone(), span.capture.clone())),
                            &cancel,
                        ),
                    );
                }
            }
            if ready_completions.is_empty() {
                if running.is_empty()
                    && (parked.is_empty() || cancel.is_cancelled() || self.state.done)
                {
                    break;
                }
                tokio::select! {
                    biased;
                    Some((index, result)) = poll_running(&submissions, &mut running) => {
                        ready_completions.push((index, result));
                    }
                    Some((index, consent)) = parked.next(), if !cancel.is_cancelled() && !self.state.done => {
                        let slot = slots[index].as_mut().unwrap_or_else(|| unreachable!("parked call"));
                        if let Ok(prepared) = &mut slot.prepared {
                            prepared.approval = None;
                        }
                        slot.consent = Some(consent);
                        continue;
                    }
                    () = self.cancel.cancelled(), if running.is_empty() => break,
                    else => break,
                }
            }
            while let Some(Some(ready)) = poll_running(&submissions, &mut running).now_or_never() {
                ready_completions.push(ready);
            }
            ready_completions.sort_unstable_by_key(|(index, _)| *index);
            let mut completed = Vec::with_capacity(ready_completions.len());
            let mut approvals = Vec::new();
            for (index, result) in ready_completions.drain(..) {
                running_effects
                    .remove(&index)
                    .unwrap_or_else(|| unreachable!("running call"));
                match result {
                    Ok(CallProgress::Complete(mut call)) => {
                        pending.remove(&index);
                        let prior = shell_span.take_if(|span| span.next == index);
                        if let CompletedCall::Ran(ran) = &mut call
                            && let CompletionCapture::Bash(capture, attribution) =
                                &mut ran.file_capture
                        {
                            let succeeded = ran
                                .result
                                .as_ref()
                                .is_ok_and(|output| output["exit_code"].as_i64() == Some(0));
                            if succeeded && ran.shared_shell {
                                *attribution = None;
                            }
                            let next = index + 1;
                            if succeeded
                                && !ran.ends_turn
                                && !cancel.is_cancelled()
                                && ran.after_hooks.is_none()
                                && running_effects.is_empty()
                                && pending.first() == Some(&next)
                                && let Some(cwd) =
                                    prior.map(|span| span.cwd).or_else(|| ran.shell_cwd.take())
                                && let Some(reservation) = &ran.reservation
                            {
                                let span = ShellSpan {
                                    capture: capture.files().clone(),
                                    cwd,
                                    next,
                                    reservation: reservation.clone(),
                                };
                                if span.accepts(slots[next].as_ref(), self.binding.workdir())
                                    && span
                                        .capture
                                        .shell_unchanged(&self.engine.workspace_watches)
                                        .await
                                {
                                    // Only a clean pre-image may outlive this tool result.
                                    let old = std::mem::replace(
                                        &mut ran.file_capture,
                                        CompletionCapture::Before(FileCapture::default(), None),
                                    );
                                    if let CompletionCapture::Bash(capture, _) = old {
                                        capture.disarm();
                                    }
                                    shell_span = Some(span);
                                }
                            }
                        }
                        completed.push(call);
                    }
                    Ok(CallProgress::Parked(call, prepared, approval)) => {
                        approvals.push((call.call, approval.generation, approval.asks));
                        footprint_dirty = true;
                        parked.push(wait_for_approval(index, approval.wait, approval.consent));
                        slots[index] = Some(ScheduledCall {
                            call,
                            prepared: Ok(prepared),
                            consent: None,
                            epoch: Some(classified_epoch),
                        });
                    }
                    Ok(CallProgress::Retry(slot)) => {
                        slots[index] = Some(slot);
                        footprint_dirty = true;
                    }
                    Err(error) => {
                        pending.remove(&index);
                        failure.get_or_insert(error);
                        cancel.cancel();
                    }
                }
                shell_span.take_if(|span| span.next == index);
            }
            // Body futures borrow only call-local data. Give the completion
            // phase the sole mutable view of turn notices and terminal flags.
            if !completed.is_empty() {
                let commit = Self::commit_calls(
                    self.engine,
                    self.actor_claim,
                    self.session,
                    self.message,
                    self.binding,
                    self.resources,
                    self.offered,
                    self.own_call,
                    self.state,
                    completed,
                    Some(&mut audit),
                    last_batch && pending.is_empty(),
                    &cancel,
                );
                if let Err(error) =
                    drive_while(&submissions, commit, &mut running, &mut ready_completions).await
                {
                    failure.get_or_insert(error);
                    cancel.cancel();
                }
            }
            for (call, generation, asks) in approvals {
                let groups = audit.new_groups(&asks);
                if !groups.is_empty() {
                    let notice = Event::PermissionBatchDecided {
                        session: self.session,
                        message: self.message,
                        batch: Box::new(PermissionBatch {
                            snapshot_generation: generation,
                            step: self.state.step_number,
                            first_call: call,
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
                    let persist = self.engine.store.commit_durable(
                        self.actor_claim,
                        self.session,
                        vec![notice],
                    );
                    match drive_while(&submissions, persist, &mut running, &mut ready_completions)
                        .await
                    {
                        Ok(envelopes) => {
                            drive_while(
                                &submissions,
                                self.engine.emit_committed(envelopes),
                                &mut running,
                                &mut ready_completions,
                            )
                            .await;
                        }
                        Err(error) => {
                            failure.get_or_insert(error);
                            cancel.cancel();
                            break;
                        }
                    }
                }
                let permission = step.permission();
                let plane = permission.plane();
                let publish = self.engine.publish_step_approvals(
                    permission,
                    &plane,
                    generation,
                    asks,
                    finished.clone(),
                );
                drive_while(&submissions, publish, &mut running, &mut ready_completions).await;
            }
        }
        let last_batch = last_batch || self.state.done || self.cancel.is_cancelled();
        if let Some(mixed) = &mut self.state.mixed_audit {
            mixed.actual.extend(audit.initial);
            mixed.actual.extend(audit.actual);
            mixed.groups = audit.groups;
            if !last_batch {
                return failure.map_or(Ok(()), Err);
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
        failure.map_or(Ok(()), Err)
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
            && let Some(code) = hidden_behind(
                self.offered,
                self.engine.code_tool.as_ref(),
                &call.name,
                resolved.is_code_only(),
            )
        {
            return Err(ToolError::Other(format!(
                "`{}` is not offered here: call it from a `{code}` program",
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
        let result = Box::pin(self.call_single(tc)).await;
        self.state.step = PreparedStep::default();
        let checkpoint = self.end_step().await;
        let result = result?;
        checkpoint?;
        Ok(result)
    }

    async fn call_single(&mut self, call: ToolCall) -> Result<(bool, Option<String>), CoreError> {
        self.prepare_step(&[&call]).await?;
        let mut step = std::mem::take(&mut self.state.step);
        let prepared = step
            .calls
            .remove(&call.call)
            .unwrap_or_else(|| unreachable!("prepared call"));
        let slot = ScheduledCall {
            call,
            prepared,
            consent: Some(Ok(CallConsent::default())),
            epoch: None,
        };
        let nested_engine = Arc::clone(
            self.nested_engine
                .get_or_insert_with(|| Arc::new(self.engine.clone())),
        );
        let shell_jobs = self.state.shell_jobs.clone();
        let completed = match self
            .call_body_boxed(
                0,
                slot,
                &step,
                &nested_engine,
                &shell_jobs,
                None,
                self.cancel,
            )
            .await
            .1?
        {
            CallProgress::Complete(call) => call,
            CallProgress::Retry(_) => unreachable!("direct calls have no cached footprint"),
            CallProgress::Parked(..) => unreachable!("a direct call handles its own approvals"),
        };
        Self::commit_calls(
            self.engine,
            self.actor_claim,
            self.session,
            self.message,
            self.binding,
            self.resources,
            self.offered,
            self.own_call,
            self.state,
            vec![completed],
            None,
            true,
            self.cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    fn call_body_boxed<'b>(
        &self,
        index: usize,
        slot: ScheduledCall,
        step: &'b PreparedStep,
        nested_engine: &'b Arc<SessionEngine>,
        shell_jobs: &'b TaskTracker,
        span: Option<(Arc<ToolReservation>, FileCapture)>,
        cancel: &'b CancellationToken,
    ) -> futures::future::BoxFuture<'b, (usize, Result<CallProgress<'b>, CoreError>)>
    where
        Self: 'b,
    {
        let Self {
            engine,
            session,
            message,
            binding,
            resources,
            agents,
            agent,
            external_dirs,
            workspace,
            actor_claim,
            guidance,
            parent_session,
            depth,
            own_call,
            ..
        } = *self;
        let defer_notices = self.state.defer_notices || self.state.done;
        let hook_grants = self.state.hook_grants.clone();
        Box::pin(async move {
            (
                index,
                Self::call_body(
                    engine,
                    session,
                    message,
                    binding,
                    resources,
                    agents,
                    agent,
                    external_dirs,
                    workspace,
                    actor_claim,
                    guidance,
                    parent_session,
                    depth,
                    own_call,
                    defer_notices,
                    hook_grants,
                    slot,
                    step,
                    nested_engine,
                    shell_jobs,
                    span,
                    cancel,
                )
                .await,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_body<'a>(
        engine: &'a SessionEngine,
        session: SessionId,
        message: MessageId,
        binding: &TurnBinding,
        resources: &Arc<CompiledResourceView>,
        agents: &Arc<[AgentDef]>,
        live_agent: &AgentSpec,
        external_dirs: &[PathBuf],
        workspace: &SessionWorkspace,
        actor_claim: Option<&ActorClaim>,
        guidance: &Option<Arc<str>>,
        parent_session: Option<SessionId>,
        depth: u32,
        own_call: bool,
        defer_notices: bool,
        hook_grants: TurnHookGrants,
        ScheduledCall {
            mut call,
            prepared,
            consent,
            epoch,
        }: ScheduledCall,
        step: &PreparedStep,
        nested_engine: &Arc<SessionEngine>,
        shell_jobs: &TaskTracker,
        span: Option<(Arc<ToolReservation>, FileCapture)>,
        cancel: &CancellationToken,
    ) -> Result<CallProgress<'a>, CoreError> {
        let tc = &mut call;
        let consent = consent.unwrap_or_else(|| unreachable!("ready call has consent"));
        engine.validate_actor_claim(actor_claim).await?;
        let activation_hooks = &step.activation_hooks;
        let dispatcher = &step.tool_hooks;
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
            reported,
            mut approval,
        } = match prepared {
            Ok(prepared) => prepared,
            Err(reason) => {
                return Ok(CallProgress::Complete(CompletedCall::Blocked(call, reason)));
            }
        };
        if tc.raw_input.is_some() && tc.input != input {
            tc.raw_input = None;
        }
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
        let effect = effects.as_ref().map(|effects| effects.effect_class);
        let mut after_hooks = tool_hooks
            .as_ref()
            .filter(|hooks| hooks.has_tool_after(&tc.name, effect));
        let mut input_for_after = after_hooks.map(|_| tc.input.clone());
        let staged_guard = engine.open_staged_events(session, tc.call);
        let started = std::time::Instant::now();
        let mut file_capture = FileCapture::default();
        let mut ran_shell = None;
        let mut bash_capture = None;
        let mut shared_shell = false;
        let nested_stamps = Arc::new(Mutex::new(BTreeMap::new()));
        let mut ends_turn = false;
        let execution = ExecutionContext {
            raw_input: tc.raw_input.clone(),
            ..ExecutionContext::default()
        };
        let nested_overload = Arc::new(AtomicBool::new(false));
        let mut notices = hya_tool::Notices::Allowed;
        let mut ran_mutating_tool = false;
        let mut reservation = None;
        let mut deferred = None;
        let mut retry_consent = None;
        let mut actual = None;
        let collect_tool = async {
            Ok::<_, CoreError>(match &tool {
                Ok((resolved, invocation)) => {
                    let result_policy = resolved.tool.result_policy();
                    let (mut consent, rejected) = match consent {
                        Ok(consent) => (consent, None),
                        Err(error) => (CallConsent::default(), Some(error)),
                    };
                    let authorized = match rejected {
                        Some(error) => Err(ToolError::Permission(error)),
                        None if let Err(error) =
                            engine.stream_governor.check_leaf(resolved, session, depth) =>
                        {
                            Err(error)
                        }
                        None => {
                            let perm_t = hya_native_v3_wire::domain::bench::phase::start();
                            let authorized = tokio::select! {
                                biased;
                                () = cancel.cancelled() => Err(ToolError::Cancelled),
                                result = step.authorize(
                                    batch_invocation(tc.call, resolved, invocation, own_call, &tc.input),
                                    binding.workdir(), &engine.workspace_watches, message,
                                    &mut approval, &mut consent, &mut deferred, &mut actual,
                                ) => result,
                            };
                            hya_native_v3_wire::domain::bench::phase::end(
                                hya_native_v3_wire::domain::bench::phase::PERMISSION,
                                perm_t,
                            );
                            authorized
                        }
                    };
                    let result = match authorized {
                        Ok((
                            authorized,
                            mut generation,
                            mut paths,
                            mut grants,
                            mut parent_roots,
                        )) => {
                            let mut extensions =
                                hya_tool::ExtensionPlanes::new().with(agents.clone());
                            if let Some(parent) = parent_session {
                                extensions.insert(hya_tool::ParentSession(parent));
                            }
                            if !binding.post_write().is_empty() {
                                extensions.insert(binding.post_write().clone());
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
                                schemas: binding.uri_plane().clone(),
                                nested: hya_tool::NestedToolPlane::disconnected(),
                                extensions,
                                guidance: guidance.clone(),
                            };
                            let visibility = if own_call {
                                crate::engine::hooks::ToolVisibilityOutcome::Preserve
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
                            let leaf = Arc::new(std::sync::Mutex::new(None));
                            let parent_reservation =
                                Arc::new(std::sync::Mutex::new(std::sync::Weak::new()));
                            let nested = super::super::nested_tools::TurnNestedTools {
                                engine: Arc::clone(nested_engine),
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
                                hook_grants: hook_grants.clone(),
                                shell_jobs: shell_jobs.clone(),
                                parent_reservation: Arc::clone(&parent_reservation),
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
                            let permission = step.permission();
                            let mut policy_stale = false;
                            let result = loop {
                                engine.validate_actor_claim(actor_claim).await?;
                                if policy_stale
                                    || paths.as_ref().is_some_and(|paths| {
                                        !paths.is_current(
                                            &engine.workspace_watches,
                                            step.fs_generation.load(Ordering::Relaxed),
                                        )
                                    })
                                {
                                    match tokio::select! {
                                        biased;
                                        () = cancel.cancelled() => Err(ToolError::Cancelled),
                                        result = step.authorize(
                                            batch_invocation(tc.call, resolved, invocation, own_call, &tc.input),
                                            binding.workdir(), &engine.workspace_watches, message,
                                            &mut approval, &mut consent, &mut deferred, &mut actual,
                                        ) => result,
                                    } {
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
                                let bundle_slot = match hya_tool::tool_host::acquire_bundle_slot(
                                    resolved.bundle_slots.as_ref(),
                                    cancel,
                                )
                                .await
                                {
                                    Ok(slot) => slot,
                                    Err(error) => break Err(error),
                                };
                                if let Some((held, _)) = &span {
                                    reservation = Some(held.clone());
                                } else if !StreamGovernor::orchestrates(resolved) {
                                    match tool_reservation::WORKSPACE
                                        .reserve(
                                            cancel,
                                            || {
                                                Footprint::new(
                                                    call_effects(
                                                        binding,
                                                        resolved,
                                                        &tc.input,
                                                        reported.as_deref(),
                                                    ),
                                                    resolved.tool.name(),
                                                    &tc.input,
                                                    binding.workdir(),
                                                    &workspace.roots,
                                                )
                                            },
                                            None,
                                            epoch,
                                        )
                                        .await
                                    {
                                        Ok(Reservation::Held(held)) => reservation = held,
                                        Ok(Reservation::Stale) => {
                                            retry_consent = Some(consent);
                                            break Err(ToolError::Cancelled);
                                        }
                                        Err(error) => break Err(error),
                                    }
                                }
                                let cap_t = hya_native_v3_wire::domain::bench::phase::start();
                                let name = resolved.tool.name();
                                let shell = matches!(name, "bash" | "shell");
                                let exclusive_shell = shell
                                    && effects.as_ref().map_or_else(
                                        || {
                                            call_effects(
                                                binding,
                                                resolved,
                                                &tc.input,
                                                reported.as_deref(),
                                            )
                                            .exclusivity
                                                == Exclusivity::Exclusive
                                        },
                                        |effects| effects.exclusivity == Exclusivity::Exclusive,
                                    );
                                let clean_span = if let Some((_, prior)) = &span {
                                    prior.shell_unchanged(&engine.workspace_watches).await
                                } else {
                                    false
                                };
                                let mut capture = if clean_span {
                                    span.as_ref()
                                        .map(|(_, prior)| prior.clone())
                                        .unwrap_or_default()
                                } else if shell && !exclusive_shell {
                                    FileCapture::default()
                                } else {
                                    Box::pin(FileCapture::full_watched(
                                        name,
                                        &tc.input,
                                        binding.workdir(),
                                        &engine.workspace_watches,
                                    ))
                                    .await
                                };
                                if let Some(reported) = &reported {
                                    capture_reported_writes(&mut capture, &ctx, &reported.writes)
                                        .await;
                                }
                                hya_native_v3_wire::domain::bench::phase::end(
                                    hya_native_v3_wire::domain::bench::phase::FILE_CAPTURE,
                                    cap_t,
                                );
                                engine.validate_actor_claim(actor_claim).await?;
                                if paths.as_ref().is_some_and(|paths| {
                                    !paths.is_current(
                                        &engine.workspace_watches,
                                        step.fs_generation.load(Ordering::Relaxed),
                                    )
                                }) {
                                    reservation = None;
                                    policy_stale = true;
                                    continue;
                                }
                                let result = permission
                                    .dispatch_granted(
                                        engine,
                                        actor_claim,
                                        generation,
                                        &grants,
                                        parent_roots.as_ref(),
                                        async {
                                            if cancel.is_cancelled() {
                                                return Err(ToolError::Cancelled);
                                            }
                                            *leaf.lock().unwrap_or_else(
                                                std::sync::PoisonError::into_inner,
                                            ) = engine
                                                .stream_governor
                                                .leaf(resolved, session, depth)?;
                                            if exclusive_shell && name == "bash" {
                                                ran_shell = shell_cwd(binding.workdir(), &tc.input);
                                                shared_shell = clean_span;
                                                bash_capture = Some(BashCapture::new(
                                                    nested_engine.clone(), session, message, tc.call,
                                                    actor_claim.copied(), binding.workdir().to_path_buf(),
                                                    capture, reservation.clone(), ctx.cancel.clone(),
                                                ));
                                            } else {
                                                file_capture = capture;
                                            }
                                            ran_mutating_tool = resolved.permission
                                                != hya_tool::ToolPermission::ReadOnly
                                                || effects.as_ref().is_some_and(|effects| {
                                                    effects.effect_class != EffectClass::ReadOnly
                                                        || effects.exclusivity
                                                            == Exclusivity::Exclusive
                                                });
                                            if let Some(held) = &reservation {
                                                *parent_reservation.lock().unwrap_or_else(
                                                    std::sync::PoisonError::into_inner,
                                                ) = Arc::downgrade(held);
                                            }
                                            let exec_t = hya_native_v3_wire::domain::bench::phase::start();
                                            let body = staged_guard.scope(execute_body(
                                                permission,
                                                resolved,
                                                &ctx,
                                                std::mem::take(&mut tc.input),
                                                reservation.as_ref(),
                                                shell_jobs,
                                                engine,
                                                message,
                                                depth,
                                                &execution,
                                                bundle_slot,
                                            ));
                                            let result = if let Some(capture) = &bash_capture {
                                                crate::core::kernel::tools::process_group::track_capture_job(
                                                    capture.jobs.clone(),
                                                    body,
                                                )
                                                .await
                                            } else {
                                                body.await
                                            };
                                            leaf.lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                                .take();
                                            hya_native_v3_wire::domain::bench::phase::end(
                                                hya_native_v3_wire::domain::bench::phase::EXECUTE,
                                                exec_t,
                                            );
                                            result
                                        },
                                    )
                                    .await?;
                                if let Some(result) = result {
                                    break result;
                                }
                                reservation = None;
                                approval = None;
                                policy_stale = true;
                            };
                            ends_turn = result.is_ok() && resolved.tool.ends_turn();
                            if let Ok(output) = &result {
                                notices = execution
                                    .notices
                                    .get()
                                    .copied()
                                    .unwrap_or_else(|| resolved.tool.notices(output));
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
        let (result, result_policy) = collect_tool.await?;
        if let Some(consent) = retry_consent {
            let prepared = Ok(PreparedCall {
                input: tc.input.clone(),
                tool,
                effects,
                reported,
                approval,
            });
            return Ok(CallProgress::Retry(ScheduledCall {
                call,
                prepared,
                consent: Some(Ok(consent)),
                epoch,
            }));
        }
        if let Some(deferred) = deferred {
            let prepared = PreparedCall {
                input: tc.input.clone(),
                tool,
                effects,
                reported,
                approval: None,
            };
            return Ok(CallProgress::Parked(call, prepared, deferred));
        }
        let result = match tool {
            Err(error) if !cancel.is_cancelled() => Err(error),
            _ => result,
        };
        execution
            .take_secondary(&mut reservation, &mut file_capture)
            .await;
        let overloaded = matches!(&result, Err(ToolError::Overloaded(_)))
            || nested_overload.load(Ordering::Relaxed);
        if ran_mutating_tool {
            step.fs_generation.fetch_add(1, Ordering::Relaxed);
        }
        let artifact_guard =
            BashArtifactGuard::capture(tc.name.as_str(), result.as_ref().ok(), binding.workdir());
        let time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let may_notify =
            !(own_call || ends_turn || notices != hya_tool::Notices::Allowed || defer_notices);
        let parallel_replacement =
            if after_hooks.is_some_and(|hooks| !hooks.needs_ordered_tool_after(&tc.name, effect)) {
                ToolHookContext {
                    session,
                    message,
                    call: tc.call,
                    tool: &tc.name,
                    effect,
                }
                .apply_tool_execute_after_hooks(
                    after_hooks
                        .take()
                        .unwrap_or_else(|| unreachable!("matching after hooks")),
                    None,
                    input_for_after
                        .take()
                        .unwrap_or_else(|| unreachable!("matching after input")),
                    &result,
                    time_ms,
                    may_notify,
                    cancel,
                )
                .await
            } else {
                None
            };
        let file_capture = if let Some(capture) = bash_capture {
            CompletionCapture::Bash(capture, Some(tc.call))
        } else {
            CompletionCapture::Before(file_capture, Some(tc.call))
        };
        let stamps_by_path = std::mem::take(&mut *nested_stamps.lock().await);
        let after_hooks = after_hooks.cloned();
        Ok(CallProgress::Complete(CompletedCall::Ran(Box::new(
            RanCall {
                call,
                result,
                result_policy,
                notices,
                ends_turn,
                overloaded,
                activation_hooks: activation_hooks.clone(),
                after_hooks,
                input_for_after,
                effect,
                parallel_replacement,
                file_capture,
                shell_cwd: ran_shell,
                shared_shell,
                artifact_guard,
                staged_guard,
                stamps_by_path,
                time_ms,
                reservation,
                actual,
            },
        ))))
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_calls(
        engine: &SessionEngine,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        message: MessageId,
        binding: &TurnBinding,
        resources: &CompiledResourceView,
        offered: &[ToolSchema],
        own_call: bool,
        state: &mut ToolState,
        calls: Vec<CompletedCall<'_>>,
        mut audit: Option<&mut BatchAudit>,
        checkpoint: bool,
        cancel: &CancellationToken,
    ) -> Result<(bool, Option<String>), CoreError> {
        engine.validate_actor_claim(actor_claim).await?;
        let mut completion = engine.lock_tool_completion(session, cancel).await?;
        let mut batch = CompletionBatch {
            results: Vec::with_capacity(calls.len()),
            ..CompletionBatch::default()
        };
        let mut outcome = (false, None);
        let mut failure = None;
        let mut capture_wave = CaptureWave::default();
        for call in calls {
            // After-hooks can consult the committed watermark for notices.
            // Publish a staged prefix before running another such hook.
            if batch.has_staged
                && matches!(&call, CompletedCall::Ran(call) if call.after_hooks.is_some())
            {
                std::mem::take(&mut batch)
                    .publish(engine, actor_claim, session, completion, cancel)
                    .await?;
                completion = engine.lock_tool_completion(session, cancel).await?;
                capture_wave = CaptureWave::default();
            }
            let mut receipt = match call {
                CompletedCall::Blocked(tc, reason) => {
                    let message_text = format!("blocked by plugin: {reason}");
                    let value = tool_error_message_value("blocked", &message_text);
                    CallReceipt {
                        batch: ToolResultBatch {
                            blobs: Vec::new(),
                            events: vec![tc.error_event(
                                session,
                                message,
                                message_text.clone(),
                                Some(value),
                            )],
                            staged: Vec::new(),
                        },
                        staged: Vec::new(),
                        on_committed: None,
                        outcome: (false, Some(message_text)),
                        failure: None,
                        bash_capture: None,
                        reservation: None,
                    }
                }
                CompletedCall::Ran(call) => {
                    Self::finish_call(
                        engine,
                        session,
                        message,
                        binding,
                        resources,
                        offered,
                        own_call,
                        state,
                        *call,
                        audit.as_deref_mut(),
                        cancel,
                        &mut capture_wave,
                    )
                    .await?
                }
            };
            batch.has_staged |= !receipt.staged.is_empty();
            for staged in receipt.staged {
                receipt.batch.staged.push(staged.event);
                batch.callbacks.extend(staged.on_commit);
            }
            if let Some(capture) = receipt.bash_capture {
                batch.callbacks.push(Box::new(move || capture.disarm()));
            }
            batch.artifacts.extend(receipt.on_committed);
            batch.reservations.extend(receipt.reservation);
            batch.results.push(receipt.batch);
            outcome = receipt.outcome;
            if failure.is_none() {
                failure = receipt.failure;
            }
        }
        if checkpoint
            && !cancel.is_cancelled()
            && let Some(checkpoint) = engine.permission_budget_checkpoint(session).await
        {
            batch
                .results
                .last_mut()
                .unwrap_or_else(|| unreachable!("a completed call"))
                .staged
                .extend(checkpoint.events);
            batch.artifacts.push(checkpoint.on_commit);
        }
        batch
            .publish(engine, actor_claim, session, completion, cancel)
            .await?;
        failure.map_or(Ok(outcome), Err)
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_call(
        engine: &SessionEngine,
        session: SessionId,
        message: MessageId,
        binding: &TurnBinding,
        resources: &CompiledResourceView,
        offered: &[ToolSchema],
        own_call: bool,
        state: &mut ToolState,
        RanCall {
            call: tc,
            result,
            result_policy,
            notices,
            ends_turn,
            overloaded,
            activation_hooks,
            after_hooks,
            input_for_after,
            effect,
            parallel_replacement,
            file_capture,
            shell_cwd: _,
            shared_shell: _,
            mut artifact_guard,
            staged_guard,
            mut stamps_by_path,
            time_ms,
            reservation,
            actual,
        }: RanCall<'_>,
        audit: Option<&mut BatchAudit>,
        cancel: &CancellationToken,
        capture_wave: &mut CaptureWave,
    ) -> Result<CallReceipt, CoreError> {
        let mut own_audit = None;
        let mut final_authorization = None;
        if let Some(audit) = audit {
            if let Some(evidence) = actual {
                if state.mixed_audit.is_some() || audit.initial.get(&tc.call) != Some(&evidence) {
                    final_authorization = Some(Box::new(evidence.authorization()));
                }
                audit.actual.insert(tc.call, evidence);
            } else if matches!(result, Err(ToolError::Permission(_)))
                && let Some(initial) = audit.initial.get(&tc.call)
                && initial.outcome == AuditOutcome::Pending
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
        state.overloaded |= overloaded;
        let hook_context = ToolHookContext {
            session,
            message,
            call: tc.call,
            tool: &tc.name,
            effect,
        };
        let replacement = match (after_hooks.as_deref(), input_for_after) {
            (Some(hooks), Some(input)) => {
                hook_context
                    .apply_tool_execute_after_hooks(
                        hooks,
                        Some(&staged_guard),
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
            _ => parallel_replacement,
        };
        let staged_eligible = result.is_ok();
        let mut bash_capture = None;
        let (blobs, changed, stamps) = match file_capture {
            CompletionCapture::Bash(capture, call) => {
                let cap_t = hya_native_v3_wire::domain::bench::phase::start();
                capture_wave.checkpoint = None;
                let captured = capture.snapshot(call, &mut capture_wave.budget).await?;
                hya_native_v3_wire::domain::bench::phase::end(
                    hya_native_v3_wire::domain::bench::phase::FILE_CAPTURE,
                    cap_t,
                );
                bash_capture = Some(capture);
                captured
            }
            CompletionCapture::Before(before, call) => {
                let cap_t = hya_native_v3_wire::domain::bench::phase::start();
                // Ordered after-hooks run between receipts and can touch the workspace.
                if after_hooks.is_some() {
                    capture_wave.checkpoint = None;
                }
                let captured = Box::pin(before.finish_in_wave(
                    &engine.store,
                    session,
                    message,
                    call,
                    result.as_ref().ok(),
                    (&engine.workspace_watches, binding.workdir()),
                    &mut capture_wave.budget,
                    &mut capture_wave.checkpoint,
                ))
                .await?;
                hya_native_v3_wire::domain::bench::phase::end(
                    hya_native_v3_wire::domain::bench::phase::FILE_CAPTURE,
                    cap_t,
                );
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
            return Ok(CallReceipt {
                batch: ToolResultBatch {
                    blobs,
                    events,
                    staged: Vec::new(),
                },
                staged: Vec::new(),
                on_committed: None,
                outcome: (false, None),
                failure: Some(CoreError::Cancelled),
                bash_capture,
                reservation,
            });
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
                crate::core::output_cap::cap_tool_output_with_policy(output, result_policy)
            } else {
                crate::core::output_cap::cap_tool_output_spilling(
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
        let on_committed: Option<Box<dyn FnOnce() + Send>> = retains_artifact.then(|| {
            Box::new(move || {
                artifact_guard.disarm();
            }) as Box<dyn FnOnce() + Send>
        });
        Ok(CallReceipt {
            batch: ToolResultBatch {
                blobs,
                events,
                staged: Vec::new(),
            },
            staged,
            on_committed,
            outcome: (tool_succeeded, error_text),
            failure: cleanup_error,
            bash_capture,
            reservation,
        })
    }
}

async fn poll_running<T>(
    submissions: &Arc<hya_tool::tool_host::Batch>,
    running: &mut FuturesUnordered<impl Future<Output = T>>,
) -> Option<T> {
    use futures::Stream as _;
    std::future::poll_fn(|cx| submissions.poll(|| std::pin::Pin::new(&mut *running).poll_next(cx)))
        .await
}

// A body can hold a store connection or workspace observation needed by the
// completion phase. Keep those futures moving while the batch publishes.
async fn drive_while<T, O>(
    submissions: &Arc<hya_tool::tool_host::Batch>,
    work: impl Future<Output = O>,
    running: &mut FuturesUnordered<impl Future<Output = T>>,
    completed: &mut Vec<T>,
) -> O {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            result = &mut work => return result,
            Some(result) = poll_running(submissions, running) => completed.push(result),
        }
    }
}

fn shell_cwd(workdir: &Path, input: &serde_json::Value) -> Option<PathBuf> {
    let cwd = input["cwd"]
        .as_str()
        .map(|path| hya_tool::path::resolve_file(workdir, path));
    cwd.as_deref().unwrap_or(workdir).canonicalize().ok()
}

fn schedule_conflict(left: Option<&ToolCallEffects>, right: Option<&ToolCallEffects>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.conflicts_with(right),
        (None, effects) | (effects, None) => effects.is_some_and(|effects| {
            effects.barrier || effects.exclusivity == Exclusivity::Exclusive
        }),
    }
}

pub(crate) fn call_effects(
    binding: &TurnBinding,
    resolved: &ResolvedTool,
    input: &serde_json::Value,
    reported: Option<&ReportedEffects>,
) -> ToolCallEffects {
    let declared = resolved.call_effects(input, binding.workdir());
    let mut effects = match reported {
        None => declared,
        Some(reported) => {
            let mut effective = reported.resolve(binding.workdir());
            if resolved.has_declared_effects() {
                effective.read_set.extend(declared.read_set);
                effective.write_set.extend(declared.write_set);
                effective.barrier |= declared.barrier;
                if declared.exclusivity == Exclusivity::Exclusive {
                    effective.exclusivity = Exclusivity::Exclusive;
                }
            }
            if resolved.permission == hya_tool::ToolPermission::Task {
                effective.barrier = true;
                effective.exclusivity = Exclusivity::Exclusive;
            }
            effective
        }
    };
    if resolved.tool.ends_turn() {
        effects.exclusivity = Exclusivity::Exclusive;
    }
    effects
}

#[derive(Default)]
pub(crate) struct ExecutionContext {
    raw_input: Option<Arc<str>>,
    pub(crate) notices: Arc<std::sync::OnceLock<hya_tool::Notices>>,
    secondary: Arc<Mutex<SecondaryEffects>>,
}

#[derive(Default)]
struct SecondaryEffects {
    last: Option<Arc<ToolReservation>>,
    capture: FileCapture,
}

impl ExecutionContext {
    pub(crate) async fn take_secondary(
        &self,
        held: &mut Option<Arc<ToolReservation>>,
        capture: &mut FileCapture,
    ) {
        let mut effects = self.secondary.lock().await;
        if let Some(last) = effects.last.take() {
            *held = Some(last);
        }
        capture.merge_writes(std::mem::take(&mut effects.capture));
    }
}

fn resolved_writes<'a>(
    workdir: &'a Path,
    targets: &'a [String],
) -> impl Iterator<Item = PathBuf> + 'a {
    targets
        .iter()
        .filter(|target| !target.contains("://"))
        .filter_map(|target| {
            hya_tool::project_scope::resolve_path(&hya_tool::path::resolve_file(workdir, target))
                .ok()
        })
}

pub(crate) async fn capture_reported_writes(
    capture: &mut FileCapture,
    ctx: &ToolCtx,
    targets: &[String],
) {
    if targets.is_empty() {
        return;
    }
    let workspace = hya_tool::ProjectScope::for_ctx(ctx);
    for path in resolved_writes(&ctx.workdir, targets) {
        if workspace.contains(&path)
            && ctx
                .permission
                .check_non_interactive(
                    hya_tool::Action::Edit,
                    &hya_tool::Resource::Path(path.to_string_lossy().into_owned()),
                    None,
                )
                .await
                .is_ok()
        {
            capture.add_paths([path]).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_body(
    permission: &ToolPermission,
    resolved: &ResolvedTool,
    ctx: &ToolCtx,
    input: serde_json::Value,
    reservation: Option<&Arc<ToolReservation>>,
    shell_jobs: &TaskTracker,
    engine: &SessionEngine,
    message: MessageId,
    depth: u32,
    execution: &ExecutionContext,
    bundle_slot: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Result<serde_json::Value, ToolError> {
    let body = permission.execute_tool(resolved.tool.as_ref(), ctx, input);
    if resolved.tool.name() == "bash" {
        // The process supervisor acknowledges cancellation after reaping.
        return crate::core::kernel::tools::process_group::with_shell_job_context(
            shell_jobs.clone(),
            reservation
                .cloned()
                .map(|held| held as Arc<dyn Send + Sync>),
            body,
        )
        .await;
    }
    let mutations = TaskTracker::new();
    let stager = ctx
        .session
        .and_then(|session| engine.capture_event_stager(session))
        .map(|stage| {
            Arc::new(move |event, committed| stage(event, committed).map_err(|err| err.to_string()))
                as Arc<hya_tool::tool_host::Stage>
        });
    let held = reservation.map(Arc::downgrade);
    let workdir = ctx.workdir.clone();
    let extend = {
        let cancel = ctx.cancel.clone();
        let workdir = workdir.clone();
        let primary = reservation.cloned();
        let secondary = execution.secondary.clone();
        Arc::new(move |targets: Vec<String>, write| {
            let (cancel, workdir, primary, secondary) = (
                cancel.clone(),
                workdir.clone(),
                primary.clone(),
                secondary.clone(),
            );
            let acquire = async move {
                let mut secondary = secondary.lock().await;
                let parent = secondary.last.clone().or(primary);
                let classify = || {
                    let class = if write {
                        EffectClass::WorkspaceWrite
                    } else {
                        EffectClass::ReadOnly
                    };
                    let mut effects = ToolCallEffects::new(class, Exclusivity::Concurrent);
                    let keys = targets
                        .iter()
                        .map(|target| hya_tool::effects::ResourceKey::for_target(&workdir, target));
                    for key in keys {
                        match key {
                            Some(key) if write => {
                                effects.write_set.insert(key);
                            }
                            Some(key) => {
                                effects.read_set.insert(key);
                            }
                            None => {
                                effects.exclusivity = Exclusivity::Exclusive;
                            }
                        }
                    }
                    Footprint::from(effects)
                };
                let Reservation::Held(held) = tool_reservation::WORKSPACE
                    .reserve(&cancel, classify, parent, None)
                    .await?
                else {
                    unreachable!("secondary reservation is resolved at acquisition");
                };
                secondary.last = held;
                if write {
                    secondary
                        .capture
                        .add_paths(resolved_writes(&workdir, &targets))
                        .await;
                }
                Ok(())
            };
            Box::pin(acquire)
                as std::pin::Pin<Box<dyn Future<Output = Result<(), ToolError>> + Send>>
        }) as Arc<hya_tool::tool_host::Extend>
    };
    let metadata = hya_tool::tool_host::Metadata {
        raw_input: execution.raw_input.clone(),
        notices: execution.notices.clone(),
        bundle_slot: std::sync::Mutex::new(bundle_slot),
        extend,
        message,
        depth,
        stager,
        tasks: mutations.clone(),
        reserve: Arc::new(move |path| {
            let held = held.as_ref()?.upgrade()?;
            held.covers_file(&workdir, path)
                .then_some(held as Arc<dyn Send + Sync>)
        }),
    };
    let body = hya_tool::tool_host::CONTEXT.scope(metadata, body);
    let execution = async {
        match reservation {
            Some(held) => {
                crate::core::kernel::tools::blocking_mutation::with_reservation(
                    mutations.clone(),
                    held.clone() as Arc<dyn Send + Sync>,
                    body,
                )
                .await
            }
            None => body.await,
        }
    };
    let result = tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
        result = execution => result,
    };
    // A worker already inside a blocking write cannot be aborted. Capture
    // the final file state only after that worker acknowledges exit.
    mutations.close();
    mutations.wait().await;
    result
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
