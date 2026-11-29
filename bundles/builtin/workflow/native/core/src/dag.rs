//! Workflow DAG preflight, topological scheduling, loop verification, and durable event emission.
//!
//! All host interactions flow exclusively through `Arc<dyn HostRuntime>`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hya_proto::{ActorClaim, AgentName, ModelRef, SessionId};
use hya_runtime_abi::{
    HostError, HostRuntime, ModelRouteEntry, ResolvedModelRoute, TurnRouteFailureClass,
    TurnRouteOutcome,
};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::compile::{
    CompiledWorkflow, FailurePolicy, MAX_PREDECESSOR_OUTPUT_BYTES, StageEvidence, StageMode,
    VerifySpec, WorkflowStage,
};
use crate::error::WorkflowError;
use crate::events::WorkflowEvent;
use crate::model::{
    WorkflowMemberRole, WorkflowModelAssignment, WorkflowRouteFailureClass, WorkflowRunId,
    WorkflowStageStatus,
};
use crate::reducer::extension_event_parts;
use members::{ActivationStatus, Member, MemberActivation, MemberSpawn};

/// Terminal status of one workflow stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    /// The Stage has not started.
    Pending,
    /// The Stage finished successfully.
    Done,
    /// The Stage finished with an execution failure.
    Failed,
    /// The activated Stage was cancelled.
    Cancelled,
    /// The Stage never activated (failure policy, predecessor, or cancellation).
    Skipped,
}

impl std::fmt::Display for StageStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::Done => write!(f, "done"),
            Self::Failed => write!(f, "failed"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Skipped => write!(f, "skipped"),
        }
    }
}

/// Lead-visible result of one stage.
#[derive(Clone, Debug, Serialize)]
pub struct StageReport {
    /// Stage id from the definition.
    pub stage: String,
    /// Resolved agent id that ran the stage.
    pub agent: String,
    /// Terminal member status.
    pub status: StageStatus,
    /// Child session carrying the transcript, when the member ran.
    pub session: Option<String>,
    /// Bounded terminal output or failure detail; empty while pending/skipped.
    pub output: String,
}

/// Overall terminal state of a workflow run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStatus {
    /// Every Stage of the DAG ran successfully.
    Completed,
    /// At least one Stage failed.
    Failed,
    /// The run was cancelled.
    Cancelled,
}

impl std::fmt::Display for WorkflowStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Completed => write!(f, "completed"),
            Self::Failed => write!(f, "failed"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

/// Result of a full workflow execution: overall status plus one row per stage
/// in declaration order.
#[derive(Clone, Debug, Serialize)]
pub struct WorkflowRunReport {
    /// Overall terminal state.
    pub status: WorkflowStatus,
    /// One row per compiled Stage; unstarted Stages are skipped.
    pub stages: Vec<StageReport>,
}

/// Fully preflighted Workflow execution running exclusively over [`HostRuntime`].
pub struct PreparedWorkflowRun {
    runtime: Arc<dyn HostRuntime>,
    lead: SessionId,
    caller: AgentName,
    workflow: CompiledWorkflow,
    inputs: BTreeMap<String, String>,
    worker_routes: Vec<Option<ResolvedModelRoute>>,
    verifier_routes: Vec<Option<ResolvedModelRoute>>,
    durable_run: Option<WorkflowRunId>,
    actor_claim: Option<ActorClaim>,
}

impl PreparedWorkflowRun {
    /// Return the prepared worker route for a Stage, when explicitly assigned.
    #[must_use]
    pub fn worker_route(&self, stage_index: usize) -> Option<&ResolvedModelRoute> {
        self.worker_routes.get(stage_index)?.as_ref()
    }

    /// Return the prepared verifier route for a Stage, when explicitly assigned.
    #[must_use]
    pub fn verifier_route(&self, stage_index: usize) -> Option<&ResolvedModelRoute> {
        self.verifier_routes.get(stage_index)?.as_ref()
    }

    /// Whether any Stage has an explicit worker or verifier route.
    #[must_use]
    pub fn has_explicit_routes(&self) -> bool {
        self.worker_routes.iter().any(Option::is_some)
            || self.verifier_routes.iter().any(Option::is_some)
    }

    /// Execute the already-validated DAG; registrations consume live capacity.
    ///
    /// # Errors
    /// Returns rendering or governed Stage execution failures.
    pub async fn execute(
        self,
        cancel: CancellationToken,
    ) -> Result<WorkflowRunReport, WorkflowError> {
        let Self {
            runtime,
            lead,
            caller,
            workflow,
            inputs,
            worker_routes,
            verifier_routes,
            durable_run,
            actor_claim,
        } = self;
        let workflow = Arc::new(workflow);
        let inputs = Arc::new(inputs);
        let worker_routes: Arc<[Option<ResolvedModelRoute>]> = Arc::from(worker_routes);
        let verifier_routes: Arc<[Option<ResolvedModelRoute>]> = Arc::from(verifier_routes);

        let activity = members::root_activity(&runtime, lead).await?;

        let plan = workflow.plan();
        let name = workflow.definition().name();
        let mut reports: Vec<StageReport> = plan.stages().iter().map(pending_report).collect();
        let mut actors: BTreeMap<String, Member> = BTreeMap::new();
        let mut registered: Vec<Member> = Vec::new();
        let run_cancel = cancel.child_token();
        let mut running = tokio::task::JoinSet::new();

        let result = async {
            let mut remaining = plan
                .stages()
                .iter()
                .map(|stage| stage.predecessor_indices().len())
                .collect::<Vec<_>>();
            let mut successors = vec![Vec::new(); reports.len()];
            for (index, stage) in plan.stages().iter().enumerate() {
                for &predecessor in stage.predecessor_indices() {
                    successors[predecessor].push(index);
                }
            }
            let mut ready = remaining
                .iter()
                .enumerate()
                .filter_map(|(index, &count)| (count == 0).then_some(index))
                .collect::<BTreeSet<_>>();
            let mut busy_actors = BTreeSet::new();
            let mut failed = false;

            loop {
                let admit = !(run_cancel.is_cancelled()
                    || failed && workflow.definition().on_failure() == FailurePolicy::FailFast);
                if admit {
                    let candidates = ready.iter().copied().collect::<Vec<_>>();
                    let mut pending_spawns = Vec::new();
                    for index in candidates {
                        if run_cancel.is_cancelled() {
                            break;
                        }
                        let stage = &plan.stages()[index];
                        if stage
                            .actor()
                            .is_some_and(|actor| busy_actors.contains(actor))
                        {
                            continue;
                        }
                        ready.remove(&index);
                        if stage
                            .predecessor_indices()
                            .iter()
                            .any(|&predecessor| reports[predecessor].status != StageStatus::Done)
                        {
                            reports[index].status = StageStatus::Skipped;
                            if let Some(run) = durable_run {
                                append_workflow_event(
                                    runtime.as_ref(),
                                    actor_claim,
                                    WorkflowEvent::WorkflowStageFinished {
                                        session: lead,
                                        run,
                                        stage: stage.id().to_string(),
                                        status: WorkflowStageStatus::Skipped,
                                    },
                                )
                                .await?;
                            }
                            for &successor in &successors[index] {
                                remaining[successor] -= 1;
                                if remaining[successor] == 0 {
                                    ready.insert(successor);
                                }
                            }
                            continue;
                        }

                        let stage_evidence =
                            reports.iter().map(report_evidence).collect::<Vec<_>>();
                        let rendered = workflow.render_stage(index, &inputs, &stage_evidence)?;
                        if let Some(run) = durable_run {
                            append_workflow_event(
                                runtime.as_ref(),
                                actor_claim,
                                WorkflowEvent::WorkflowStageStarted {
                                    session: lead,
                                    run,
                                    stage: stage.id().to_string(),
                                },
                            )
                            .await?;
                        }

                        let existing = stage.actor().and_then(|key| actors.get(key)).cloned();
                        let member_handle = if let Some(handle) = existing {
                            handle
                        } else {
                            let label = match stage.actor() {
                                Some(key) => format!("Workflow {name} resident actor `{key}`"),
                                None => format!("Workflow {name} / stage {}", stage.id()),
                            };
                            let spawned = members::spawn(
                                runtime.as_ref(),
                                MemberSpawn {
                                    parent: lead,
                                    caller: caller.clone(),
                                    agent: AgentName::new(stage.agent()),
                                    label,
                                    route: worker_routes[index].clone(),
                                    system_context: Some(rendered.system_context().to_string()),
                                },
                            )
                            .await
                            .map_err(map_spawn_host_error)?;
                            registered.push(spawned.clone());
                            if let Some(key) = stage.actor() {
                                actors.insert(key.to_string(), spawned.clone());
                            }
                            spawned
                        };

                        if let Some(run) = durable_run {
                            append_workflow_event(
                                runtime.as_ref(),
                                actor_claim,
                                WorkflowEvent::WorkflowStageMemberLinked {
                                    session: lead,
                                    run,
                                    stage: stage.id().to_string(),
                                    member: member_handle.member,
                                    role: WorkflowMemberRole::Worker,
                                    iteration: 0,
                                },
                            )
                            .await?;
                        }
                        if let Some(key) = stage.actor() {
                            busy_actors.insert(key);
                        }

                        pending_spawns.push((index, member_handle, rendered));
                    }

                    for (index, member_handle, rendered) in pending_spawns {
                        let runtime = Arc::clone(&runtime);
                        let workflow = Arc::clone(&workflow);
                        let caller = caller.clone();
                        let worker_route = worker_routes[index].clone();
                        let verifier_route = verifier_routes[index].clone();
                        let stage_cancel = run_cancel.child_token();

                        running.spawn(async move {
                            let name = workflow.definition().name();
                            let stage = &workflow.plan().stages()[index];
                            let result = async {
                                let mut report = activate_stage(
                                    runtime.as_ref(),
                                    lead,
                                    stage,
                                    &member_handle,
                                    rendered.directive().to_string(),
                                    rendered.system_context().to_string(),
                                    worker_route.clone(),
                                    durable_run,
                                    actor_claim,
                                    stage_cancel.clone(),
                                )
                                .await?;

                                if let Some(verify) = stage.verify()
                                    && report.status == StageStatus::Done
                                {
                                    match drive_loop_stage(
                                        runtime.as_ref(),
                                        lead,
                                        &caller,
                                        name,
                                        stage,
                                        verify,
                                        rendered.directive(),
                                        rendered.system_context(),
                                        rendered
                                            .verification_condition()
                                            .unwrap_or_else(|| verify.until()),
                                        &member_handle,
                                        worker_route,
                                        verifier_route,
                                        report.clone(),
                                        durable_run,
                                        actor_claim,
                                        stage_cancel.clone(),
                                    )
                                    .await
                                    {
                                        Ok(completed) => report = completed,
                                        Err(
                                            error @ (WorkflowError::CapacityExceeded(_)
                                            | WorkflowError::Host(
                                                HostError::Storage(_) | HostError::Unavailable(_),
                                            )),
                                        ) => {
                                            return Err(error);
                                        }
                                        Err(error) => {
                                            report.status = if stage_cancel.is_cancelled() {
                                                StageStatus::Cancelled
                                            } else {
                                                StageStatus::Failed
                                            };
                                            report.output =
                                                clamp(format!("loop Stage failed: {error}"));
                                        }
                                    }
                                }
                                Ok::<_, WorkflowError>((index, report))
                            }
                            .await;

                            if stage.actor().is_none() {
                                members::end(runtime.as_ref(), lead, &member_handle).await?;
                            }
                            result
                        });
                    }
                }

                let Some(joined) = running.join_next().await else {
                    if admit && !ready.is_empty() {
                        continue;
                    }
                    break;
                };
                let (index, report) = joined.map_err(|error| WorkflowError::Invalid {
                    workflow: name.to_string(),
                    detail: format!("workflow stage task failed: {error}"),
                })??;
                if let Some(key) = plan.stages()[index].actor() {
                    busy_actors.remove(key);
                }
                failed |= report.status == StageStatus::Failed;

                if let Some(run) = durable_run {
                    append_workflow_event(
                        runtime.as_ref(),
                        actor_claim,
                        WorkflowEvent::WorkflowStageFinished {
                            session: lead,
                            run,
                            stage: report.stage.clone(),
                            status: protocol_stage_status(report.status),
                        },
                    )
                    .await?;
                }
                reports[index] = report;
                for &successor in &successors[index] {
                    remaining[successor] -= 1;
                    if remaining[successor] == 0 {
                        ready.insert(successor);
                    }
                }
            }

            for report in &mut reports {
                if report.status == StageStatus::Pending {
                    report.status = StageStatus::Skipped;
                    if let Some(run) = durable_run {
                        append_workflow_event(
                            runtime.as_ref(),
                            actor_claim,
                            WorkflowEvent::WorkflowStageFinished {
                                session: lead,
                                run,
                                stage: report.stage.clone(),
                                status: WorkflowStageStatus::Skipped,
                            },
                        )
                        .await?;
                    }
                }
            }
            if run_cancel.is_cancelled() {
                return Ok(WorkflowRunReport {
                    status: WorkflowStatus::Cancelled,
                    stages: reports,
                });
            }
            let status = if reports
                .iter()
                .any(|report| report.status == StageStatus::Failed)
            {
                WorkflowStatus::Failed
            } else {
                WorkflowStatus::Completed
            };
            Ok(WorkflowRunReport {
                status,
                stages: reports,
            })
        }
        .await;

        if result.is_err() {
            run_cancel.cancel();
            while running.join_next().await.is_some() {}
        }
        let settled = if matches!(&result, Ok(report) if report.status == WorkflowStatus::Completed)
        {
            // Resident actors stay parked for reuse; the run no longer waits on them.
            let mut released = Ok(());
            for member in actors.values() {
                released = released.and(members::release(runtime.as_ref(), lead, member).await);
            }
            released
        } else {
            futures::future::join_all(
                registered
                    .iter()
                    .map(|member| members::end(runtime.as_ref(), lead, member)),
            )
            .await
            .into_iter()
            .collect::<Result<(), HostError>>()
        };
        activity.end().await;
        settled?;
        result
    }
}

/// Preflight and validate one compiled Workflow before any child or durable side effects.
///
/// # Errors
/// Returns validation, authorization, route, capacity, or host failures.
pub async fn prepare_workflow_run(
    runtime: Arc<dyn HostRuntime>,
    lead: SessionId,
    caller: AgentName,
    workflow: &CompiledWorkflow,
    inputs: BTreeMap<String, String>,
    durable_run: Option<WorkflowRunId>,
    actor_claim: Option<ActorClaim>,
) -> Result<PreparedWorkflowRun, WorkflowError> {
    workflow.validate_inputs(&inputs)?;
    let plan = workflow.plan();
    let name = workflow.definition().name();
    let wanted = worst_case_admission_units(plan.stages());

    let mut worker_routes = Vec::with_capacity(plan.stages().len());
    let mut verifier_routes = Vec::with_capacity(plan.stages().len());

    for stage in plan.stages() {
        authorize_stage_agent(runtime.as_ref(), lead, &caller, stage.agent()).await?;
        let worker_route = resolve_optional_route(
            runtime.as_ref(),
            name,
            stage.agent(),
            "worker",
            stage.model(),
        )
        .await?;
        worker_routes.push(worker_route);

        let verifier_route = if let Some(verify) = stage.verify() {
            authorize_stage_agent(runtime.as_ref(), lead, &caller, verify.agent()).await?;
            resolve_optional_route(
                runtime.as_ref(),
                name,
                verify.agent(),
                "verifier",
                verify.model(),
            )
            .await?
        } else {
            None
        };
        verifier_routes.push(verifier_route);
    }

    validate_resolved_semantics(name, plan.stages(), &worker_routes)?;
    members::preflight(runtime.as_ref(), lead, wanted)
        .await
        .map_err(|error| map_preflight_capacity_error(name, error))?;

    Ok(PreparedWorkflowRun {
        runtime,
        lead,
        caller,
        workflow: workflow.clone(),
        inputs,
        worker_routes,
        verifier_routes,
        durable_run,
        actor_claim,
    })
}

async fn authorize_stage_agent(
    runtime: &dyn HostRuntime,
    lead: SessionId,
    caller: &AgentName,
    agent_id: &str,
) -> Result<(), WorkflowError> {
    runtime
        .catalog_reader()
        .authorize_agent_run(lead, caller, &AgentName::new(agent_id))
        .await
        .map_err(|error| match error {
            HostError::PermissionDenied(detail) | HostError::NotFound(detail) => {
                WorkflowError::Unauthorized {
                    caller: caller.to_string(),
                    agent_id: agent_id.to_string(),
                    detail,
                }
            }
            other => WorkflowError::Host(other),
        })
}

async fn resolve_optional_route(
    runtime: &dyn HostRuntime,
    workflow: &str,
    stage: &str,
    role: &str,
    assignment: Option<&WorkflowModelAssignment>,
) -> Result<Option<ResolvedModelRoute>, WorkflowError> {
    let Some(assignment) = assignment else {
        return Ok(None);
    };
    let mut entries = Vec::with_capacity(1 + assignment.fallback().len());
    entries.push(ModelRouteEntry {
        model: ModelRef::new(assignment.id()),
        reasoning: assignment.reasoning().map(str::to_string),
    });
    for candidate in assignment.fallback() {
        entries.push(ModelRouteEntry {
            model: ModelRef::new(candidate.id()),
            reasoning: candidate.reasoning().map(str::to_string),
        });
    }
    for (index, entry) in entries.iter().enumerate() {
        if entry.model.as_str().contains('#') || entry.model.as_str().trim().is_empty() {
            return Err(WorkflowError::Invalid {
                workflow: workflow.to_string(),
                detail: format!(
                    "Stage `{stage}` {role} route has invalid model id at index {index}"
                ),
            });
        }
    }
    let resolved = runtime
        .model_caller()
        .resolve_model_route(&entries)
        .await
        .map_err(|error| match error {
            HostError::InvalidInput(detail) | HostError::NotFound(detail) => {
                WorkflowError::Invalid {
                    workflow: workflow.to_string(),
                    detail: format!("Stage `{stage}` {role} route: {detail}"),
                }
            }
            other => WorkflowError::Host(other),
        })?;
    if resolved.selected().is_none() {
        return Err(WorkflowError::Invalid {
            workflow: workflow.to_string(),
            detail: format!("Stage `{stage}` {role} route selected no candidate"),
        });
    }
    Ok(Some(resolved))
}

fn validate_resolved_semantics(
    workflow: &str,
    stages: &[WorkflowStage],
    worker_routes: &[Option<ResolvedModelRoute>],
) -> Result<(), WorkflowError> {
    let mut actor_routes: BTreeMap<&str, Option<&ResolvedModelRoute>> = BTreeMap::new();
    for (stage, route) in stages.iter().zip(worker_routes) {
        if let Some(actor) = stage.actor() {
            if let Some(existing) = actor_routes.get(actor) {
                if *existing != route.as_ref() {
                    return Err(WorkflowError::Invalid {
                        workflow: workflow.to_string(),
                        detail: format!(
                            "Stages sharing actor `{actor}` must use an identical effective worker route"
                        ),
                    });
                }
            } else {
                actor_routes.insert(actor, route.as_ref());
            }
        }
        if stage.actor().is_some() && stage.mode() == StageMode::Loop {
            return Err(WorkflowError::Invalid {
                workflow: workflow.to_string(),
                detail: format!("Stage `{}` cannot combine actor and loop modes", stage.id()),
            });
        }
    }
    Ok(())
}

fn worst_case_admission_units(stages: &[WorkflowStage]) -> u64 {
    stages.iter().fold(0_u64, |total, stage| {
        let units = match stage.verify() {
            Some(verify) => u64::from(verify.max_iterations()).saturating_mul(2),
            None => 1,
        };
        total.saturating_add(units)
    })
}

fn map_preflight_capacity_error(workflow: &str, error: HostError) -> WorkflowError {
    match error {
        HostError::InvalidInput(detail) => {
            if detail.contains("depth") {
                WorkflowError::MaxDepth
            } else {
                WorkflowError::Invalid {
                    workflow: workflow.to_string(),
                    detail,
                }
            }
        }
        HostError::Unavailable(detail) | HostError::Conflict(detail) => {
            WorkflowError::CapacityExceeded(detail)
        }
        other => WorkflowError::Host(other),
    }
}

fn map_spawn_host_error(error: HostError) -> WorkflowError {
    match error {
        HostError::Unavailable(detail) | HostError::Conflict(detail) => {
            WorkflowError::CapacityExceeded(detail)
        }
        other => WorkflowError::Host(other),
    }
}

#[allow(clippy::too_many_arguments)]
async fn activate_stage(
    runtime: &dyn HostRuntime,
    lead: SessionId,
    stage: &WorkflowStage,
    member: &Member,
    directive: String,
    system_context: String,
    route: Option<ResolvedModelRoute>,
    durable_run: Option<WorkflowRunId>,
    actor_claim: Option<ActorClaim>,
    cancel: CancellationToken,
) -> Result<StageReport, WorkflowError> {
    if cancel.is_cancelled() {
        return Ok(StageReport {
            stage: stage.id().to_string(),
            agent: stage.agent().to_string(),
            status: StageStatus::Cancelled,
            session: Some(member.session.to_string()),
            output: "Workflow activation cancelled".into(),
        });
    }
    let outcome = members::activate(
        runtime,
        MemberActivation {
            parent: lead,
            member: member.clone(),
            directive,
            system_context,
            route,
        },
        cancel,
    )
    .await;
    match outcome {
        Ok(outcome) => {
            if let Some(run) = durable_run {
                persist_route_outcomes(
                    runtime,
                    actor_claim,
                    lead,
                    run,
                    stage.id(),
                    member.member,
                    WorkflowMemberRole::Worker,
                    0,
                    &outcome.route_outcomes,
                )
                .await?;
            }
            let status = match outcome.status {
                ActivationStatus::Done => StageStatus::Done,
                ActivationStatus::Failed => StageStatus::Failed,
                ActivationStatus::Cancelled => StageStatus::Cancelled,
            };
            let output = if status == StageStatus::Cancelled && outcome.output_text.is_empty() {
                "Workflow activation cancelled".to_string()
            } else {
                clamp(outcome.output_text)
            };
            Ok(StageReport {
                stage: stage.id().to_string(),
                agent: stage.agent().to_string(),
                status,
                session: Some(member.session.to_string()),
                output,
            })
        }
        Err(HostError::Cancelled) => Ok(StageReport {
            stage: stage.id().to_string(),
            agent: stage.agent().to_string(),
            status: StageStatus::Cancelled,
            session: Some(member.session.to_string()),
            output: "Workflow activation cancelled".into(),
        }),
        Err(error @ (HostError::Storage(_) | HostError::Unavailable(_))) => {
            Err(WorkflowError::Host(error))
        }
        Err(error) => Ok(StageReport {
            stage: stage.id().to_string(),
            agent: stage.agent().to_string(),
            status: StageStatus::Failed,
            session: Some(member.session.to_string()),
            output: clamp(error.to_string()),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_loop_stage(
    runtime: &dyn HostRuntime,
    lead: SessionId,
    caller: &AgentName,
    workflow_name: &str,
    stage: &WorkflowStage,
    verify: &VerifySpec,
    directive: &str,
    system_context: &str,
    verification_condition: &str,
    worker: &Member,
    worker_route: Option<ResolvedModelRoute>,
    verifier_route: Option<ResolvedModelRoute>,
    mut report: StageReport,
    durable_run: Option<WorkflowRunId>,
    actor_claim: Option<ActorClaim>,
    cancel: CancellationToken,
) -> Result<StageReport, WorkflowError> {
    let max_iterations = verify.max_iterations().max(1);
    let mut latest_output = report.output.clone();
    let mut next_directive =
        format!("{directive}\nContinue working toward the verified condition.");
    let label = format!("Workflow {workflow_name} / {}", stage.id());

    for iteration in 0..max_iterations {
        if cancel.is_cancelled() {
            report.status = StageStatus::Cancelled;
            report.output = format!("{}\n\n[loop cancelled]", clamp(latest_output));
            return Ok(report);
        }

        if iteration > 0 {
            if let Some(run) = durable_run {
                append_workflow_event(
                    runtime,
                    actor_claim,
                    WorkflowEvent::WorkflowStageMemberLinked {
                        session: lead,
                        run,
                        stage: stage.id().to_string(),
                        member: worker.member,
                        role: WorkflowMemberRole::Worker,
                        iteration,
                    },
                )
                .await?;
            }
            let worker_outcome = members::activate(
                runtime,
                MemberActivation {
                    parent: lead,
                    member: worker.clone(),
                    directive: next_directive.clone(),
                    system_context: system_context.to_string(),
                    route: worker_route.clone(),
                },
                cancel.clone(),
            )
            .await?;
            if let Some(run) = durable_run {
                persist_route_outcomes(
                    runtime,
                    actor_claim,
                    lead,
                    run,
                    stage.id(),
                    worker.member,
                    WorkflowMemberRole::Worker,
                    iteration,
                    &worker_outcome.route_outcomes,
                )
                .await?;
            }
            match worker_outcome.status {
                ActivationStatus::Done => {
                    latest_output = worker_outcome.output_text;
                }
                ActivationStatus::Cancelled => {
                    report.status = StageStatus::Cancelled;
                    report.output = format!("{}\n\n[loop cancelled]", clamp(latest_output));
                    return Ok(report);
                }
                ActivationStatus::Failed => {
                    report.status = StageStatus::Failed;
                    report.output = clamp(worker_outcome.output_text);
                    return Ok(report);
                }
            }
        }

        // Independent verifier judgment: spawn a fresh verifier member, run it, and end it.
        if cancel.is_cancelled() {
            report.status = StageStatus::Cancelled;
            report.output = format!("{}\n\n[loop cancelled]", clamp(latest_output));
            return Ok(report);
        }
        let verifier_handle = members::spawn(
            runtime,
            MemberSpawn {
                parent: lead,
                caller: caller.clone(),
                agent: AgentName::new(verify.agent()),
                label: format!("{label} verify"),
                route: verifier_route.clone(),
                system_context: Some(system_context.to_string()),
            },
        )
        .await
        .map_err(map_spawn_host_error)?;

        let verifier_result = async {
            if let Some(run) = durable_run {
                append_workflow_event(
                    runtime,
                    actor_claim,
                    WorkflowEvent::WorkflowStageMemberLinked {
                        session: lead,
                        run,
                        stage: stage.id().to_string(),
                        member: verifier_handle.member,
                        role: WorkflowMemberRole::Verifier,
                        iteration,
                    },
                )
                .await?;
            }
            let judge_directive = format!(
                "You are an independent verifier with no stake in the work. Judge ONLY \
                 whether the condition below is satisfied by the latest worker output.\n\
                 CONDITION: {verification_condition}\n\nLATEST WORKER OUTPUT:\n{}\n\n\
                 Respond with ONLY a JSON object: {{\"met\": true|false, \"reason\": \"...\"}}. \
                 If you cannot see evidence the condition holds, answer met=false.",
                clamp(latest_output.clone())
            );
            let outcome = members::activate(
                runtime,
                MemberActivation {
                    parent: lead,
                    member: verifier_handle.clone(),
                    directive: judge_directive,
                    system_context: system_context.to_string(),
                    route: verifier_route.clone(),
                },
                cancel.clone(),
            )
            .await?;
            if let Some(run) = durable_run {
                persist_route_outcomes(
                    runtime,
                    actor_claim,
                    lead,
                    run,
                    stage.id(),
                    verifier_handle.member,
                    WorkflowMemberRole::Verifier,
                    iteration,
                    &outcome.route_outcomes,
                )
                .await?;
            }
            Ok::<_, WorkflowError>(outcome)
        }
        .await;

        members::end(runtime, lead, &verifier_handle).await?;

        let verifier_outcome = verifier_result?;
        match verifier_outcome.status {
            ActivationStatus::Cancelled => {
                report.status = StageStatus::Cancelled;
                report.output = format!("{}\n\n[loop cancelled]", clamp(latest_output));
                return Ok(report);
            }
            ActivationStatus::Failed => {
                report.status = StageStatus::Failed;
                report.output = clamp(verifier_outcome.output_text);
                return Ok(report);
            }
            ActivationStatus::Done => {}
        }

        let verdict = parse_verdict(&verifier_outcome.output_text);
        if verdict.met {
            report.output = format!("{}\n\n[verified: {}]", clamp(latest_output), verdict.reason);
            return Ok(report);
        }
        next_directive = format!(
            "{verification_condition}\n\nThe verifier reports the condition is not yet met: {}\n\
             Continue working toward it.",
            verdict.reason
        );
    }

    report.output = format!(
        "{}\n\n[loop capped after {max_iterations} iterations without verification]",
        clamp(latest_output)
    );
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
async fn persist_route_outcomes(
    runtime: &dyn HostRuntime,
    actor_claim: Option<ActorClaim>,
    session: SessionId,
    run: WorkflowRunId,
    stage: &str,
    member: hya_proto::MemberId,
    role: WorkflowMemberRole,
    iteration: u32,
    outcomes: &[TurnRouteOutcome],
) -> Result<(), WorkflowError> {
    for outcome in outcomes {
        append_workflow_event(
            runtime,
            actor_claim,
            WorkflowEvent::WorkflowStageRouteOutcome {
                session,
                run,
                stage: stage.to_string(),
                member,
                role,
                iteration,
                step: outcome.step,
                candidate_index: outcome.candidate_index,
                model: outcome.model.clone(),
                reasoning: outcome.reasoning.clone(),
                failure_class: map_route_failure_class(outcome.failure_class),
            },
        )
        .await?;
    }
    Ok(())
}

async fn append_workflow_event(
    runtime: &dyn HostRuntime,
    actor_claim: Option<ActorClaim>,
    event: WorkflowEvent,
) -> Result<(), WorkflowError> {
    let (session, bundle, kind, payload) = extension_event_parts(event)?;
    runtime
        .session_store()
        .append_extension_event(session, &bundle, &kind, payload, actor_claim)
        .await?;
    Ok(())
}

const fn map_route_failure_class(class: TurnRouteFailureClass) -> WorkflowRouteFailureClass {
    match class {
        TurnRouteFailureClass::None => WorkflowRouteFailureClass::None,
        TurnRouteFailureClass::Transport => WorkflowRouteFailureClass::Transport,
        TurnRouteFailureClass::RateLimited => WorkflowRouteFailureClass::RateLimited,
        TurnRouteFailureClass::Server => WorkflowRouteFailureClass::Server,
        TurnRouteFailureClass::UnknownModel => WorkflowRouteFailureClass::UnknownModel,
        TurnRouteFailureClass::Auth => WorkflowRouteFailureClass::Auth,
        TurnRouteFailureClass::Incompatible => WorkflowRouteFailureClass::Incompatible,
        TurnRouteFailureClass::Http => WorkflowRouteFailureClass::Http,
        TurnRouteFailureClass::Decode => WorkflowRouteFailureClass::Decode,
        TurnRouteFailureClass::Internal => WorkflowRouteFailureClass::Internal,
        TurnRouteFailureClass::Aborted => WorkflowRouteFailureClass::Aborted,
        TurnRouteFailureClass::Cancelled => WorkflowRouteFailureClass::Cancelled,
    }
}

const fn protocol_stage_status(status: StageStatus) -> WorkflowStageStatus {
    match status {
        StageStatus::Pending => WorkflowStageStatus::Pending,
        StageStatus::Done => WorkflowStageStatus::Completed,
        StageStatus::Failed => WorkflowStageStatus::Failed,
        StageStatus::Cancelled => WorkflowStageStatus::Cancelled,
        StageStatus::Skipped => WorkflowStageStatus::Skipped,
    }
}

fn pending_report(stage: &WorkflowStage) -> StageReport {
    StageReport {
        stage: stage.id().to_string(),
        agent: stage.agent().to_string(),
        status: StageStatus::Pending,
        session: None,
        output: String::new(),
    }
}

fn report_evidence(report: &StageReport) -> Option<StageEvidence<'_>> {
    (report.status == StageStatus::Done).then_some(StageEvidence::new(&report.output))
}

/// Clamp predecessor/transcript output to `MAX_PREDECESSOR_OUTPUT_BYTES` on a UTF-8 boundary.
pub(crate) fn clamp(mut text: String) -> String {
    if text.len() <= MAX_PREDECESSOR_OUTPUT_BYTES {
        return text;
    }
    let mut end = MAX_PREDECESSOR_OUTPUT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

struct Verdict {
    met: bool,
    reason: String,
}

fn parse_verdict(text: &str) -> Verdict {
    let trimmed = text.trim();
    let Some(start) = trimmed.find('{') else {
        return Verdict {
            met: false,
            reason: "verifier returned malformed output".to_string(),
        };
    };
    let Some(end) = trimmed.rfind('}') else {
        return Verdict {
            met: false,
            reason: "verifier returned malformed output".to_string(),
        };
    };
    match serde_json::from_str::<serde_json::Value>(&trimmed[start..=end]) {
        Ok(value) => Verdict {
            met: value.get("met").and_then(|v| v.as_bool()).unwrap_or(false),
            reason: value
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("no reason given")
                .to_string(),
        },
        Err(_) => Verdict {
            met: false,
            reason: "verifier returned malformed output".to_string(),
        },
    }
}

/// The `hya/multi-agent` member endpoints Workflow drives its stages
/// through (session scope = the lead; the lead's fence is its own claim).
pub(crate) mod members {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use hya_bundle::ApiMethod;
    use hya_proto::SessionId;
    use hya_proto::{AgentName, MemberId};
    use hya_runtime_abi::{
        BundleApiInvocation, HostError, HostRuntime, ResolvedModelRoute, TurnRouteOutcome,
    };
    use serde::Deserialize;
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;

    const MULTI_AGENT: &str = "hya/multi-agent";

    /// A parked member `POST /members/spawn` created under the lead.
    #[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
    pub(crate) struct Member {
        /// Member session.
        pub(crate) session: SessionId,
        /// Team handle.
        pub(crate) handle: String,
        /// Member row on the lead's log.
        pub(crate) member: MemberId,
    }

    /// `POST /members/spawn` inputs.
    pub(crate) struct MemberSpawn {
        pub(crate) parent: SessionId,
        pub(crate) caller: AgentName,
        pub(crate) agent: AgentName,
        pub(crate) label: String,
        pub(crate) route: Option<ResolvedModelRoute>,
        pub(crate) system_context: Option<String>,
    }

    /// `POST /members/{member}/activate` inputs.
    pub(crate) struct MemberActivation {
        pub(crate) parent: SessionId,
        pub(crate) member: Member,
        pub(crate) directive: String,
        pub(crate) system_context: String,
        pub(crate) route: Option<ResolvedModelRoute>,
    }

    /// How one activation ended.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub(crate) enum ActivationStatus {
        Done,
        Failed,
        Cancelled,
    }

    /// `POST /members/{member}/activate` reply.
    #[derive(Debug, Deserialize)]
    pub(crate) struct ActivationOutcome {
        pub(crate) status: ActivationStatus,
        pub(crate) output_text: String,
        pub(crate) route_outcomes: Vec<TurnRouteOutcome>,
    }

    async fn call(
        runtime: &dyn HostRuntime,
        lead: SessionId,
        method: ApiMethod,
        path: String,
        body: Value,
    ) -> Result<Value, HostError> {
        let reply = runtime
            .extension_registry()
            .invoke_bundle_api(BundleApiInvocation {
                bundle: MULTI_AGENT.to_owned(),
                method,
                session: Some(lead),
                path,
                query: BTreeMap::new(),
                body,
            })
            .await?;
        if (200..300).contains(&reply.status) {
            return Ok(reply.body);
        }
        let message = reply
            .body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("hya/multi-agent refused the request")
            .to_owned();
        Err(match reply.status {
            400 => HostError::InvalidInput(message),
            403 => HostError::PermissionDenied(message),
            404 => HostError::NotFound(message),
            409 => HostError::Conflict(message),
            499 => HostError::Cancelled,
            503 => HostError::Unavailable(message),
            _ => HostError::Internal(message),
        })
    }

    fn decode<T: serde::de::DeserializeOwned>(body: Value) -> Result<T, HostError> {
        serde_json::from_value(body)
            .map_err(|error| HostError::Internal(format!("hya/multi-agent member reply: {error}")))
    }

    /// `POST /members/preflight`: depth and capacity for `wanted` members.
    pub(crate) async fn preflight(
        runtime: &dyn HostRuntime,
        lead: SessionId,
        wanted: u64,
    ) -> Result<(), HostError> {
        call(
            runtime,
            lead,
            ApiMethod::Post,
            "/members/preflight".into(),
            json!({ "wanted": wanted }),
        )
        .await
        .map(drop)
    }

    /// A root-activity lease; [`RootActivity::end`] releases it, and so does
    /// dropping it (a cancelled run's future is dropped mid-await).
    pub(crate) struct RootActivity {
        runtime: Arc<dyn HostRuntime>,
        lead: SessionId,
        id: Option<String>,
        spawner: tokio::runtime::Handle,
    }

    async fn release_root_activity(runtime: &dyn HostRuntime, lead: SessionId, id: &str) {
        let path = format!("/members/root-activity/{id}");
        if let Err(error) = call(runtime, lead, ApiMethod::Delete, path, Value::Null).await {
            tracing::warn!(%lead, %error, "Workflow root activity not released");
        }
    }

    impl RootActivity {
        /// `DELETE /members/root-activity/{id}`.
        pub(crate) async fn end(mut self) {
            if let Some(id) = self.id.take() {
                release_root_activity(self.runtime.as_ref(), self.lead, &id).await;
            }
        }
    }

    impl Drop for RootActivity {
        fn drop(&mut self) {
            if let Some(id) = self.id.take() {
                let runtime = Arc::clone(&self.runtime);
                let lead = self.lead;
                // A handle spawns without a runtime context: the drop may
                // run on a host thread outside this library's bridge.
                self.spawner.spawn(async move {
                    release_root_activity(runtime.as_ref(), lead, &id).await;
                });
            }
        }
    }

    /// `POST /members/root-activity`: hold root progress while a run drives it.
    pub(crate) async fn root_activity(
        runtime: &Arc<dyn HostRuntime>,
        lead: SessionId,
    ) -> Result<RootActivity, HostError> {
        let reply = call(
            runtime.as_ref(),
            lead,
            ApiMethod::Post,
            "/members/root-activity".into(),
            Value::Null,
        )
        .await?;
        let id = reply
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| HostError::Internal("root-activity reply without `id`".into()))?
            .to_owned();
        Ok(RootActivity {
            runtime: Arc::clone(runtime),
            lead,
            id: Some(id),
            spawner: tokio::runtime::Handle::current(),
        })
    }

    /// `POST /members/spawn`: a parked member under the lead.
    pub(crate) async fn spawn(
        runtime: &dyn HostRuntime,
        request: MemberSpawn,
    ) -> Result<Member, HostError> {
        let body = json!({
            "caller": request.caller,
            "agent": request.agent,
            "label": request.label,
            "route": request.route,
            "system_context": request.system_context,
        });
        decode(
            call(
                runtime,
                request.parent,
                ApiMethod::Post,
                "/members/spawn".into(),
                body,
            )
            .await?,
        )
    }

    /// `POST /members/{member}/activate`: run one episode and wait for its
    /// result; a cancel ends the member.
    pub(crate) async fn activate(
        runtime: &dyn HostRuntime,
        request: MemberActivation,
        cancel: CancellationToken,
    ) -> Result<ActivationOutcome, HostError> {
        let cancelled = || ActivationOutcome {
            status: ActivationStatus::Cancelled,
            output_text: String::new(),
            route_outcomes: Vec::new(),
        };
        if cancel.is_cancelled() {
            return Ok(cancelled());
        }
        let path = format!("/members/{}/activate", request.member.session);
        let body = json!({
            "directive": request.directive,
            "system_context": request.system_context,
            "route": request.route,
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                end(runtime, request.parent, &request.member).await?;
                Ok(cancelled())
            }
            reply = call(runtime, request.parent, ApiMethod::Post, path, body) => decode(reply?),
        }
    }

    /// `DELETE /members/{member}`: end a member and its descendants.
    pub(crate) async fn end(
        runtime: &dyn HostRuntime,
        lead: SessionId,
        member: &Member,
    ) -> Result<(), HostError> {
        call(
            runtime,
            lead,
            ApiMethod::Delete,
            format!("/members/{}", member.session),
            Value::Null,
        )
        .await
        .map(drop)
    }

    /// `POST /members/{member}/release`: a finished run no longer needs the
    /// parked member, so a headless lead does not wait on it.
    pub(crate) async fn release(
        runtime: &dyn HostRuntime,
        lead: SessionId,
        member: &Member,
    ) -> Result<(), HostError> {
        call(
            runtime,
            lead,
            ApiMethod::Post,
            format!("/members/{}/release", member.session),
            Value::Null,
        )
        .await
        .map(drop)
    }
}
