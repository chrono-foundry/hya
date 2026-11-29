//! Goal-mode iteration driver, safety caps, contract validation, and ABI v2
//! The `hya/goal` [`NativeDriver`] (`hya/goal:goal`), backed strictly by [`HostRuntime`].

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
pub use hya_bundle_iteration_driver::{
    GateOutcome, IterationDriver, IterationExecutor, IterationGate, SafetyCaps, render_transcript,
    wrap_up_directive,
};
use hya_proto::{AgentName, ModelRef, SessionId};
use hya_runtime_abi::{
    DriverReport, DriverRequest, DriverRunOutcome, HostError, HostRuntime, NativeDriver, TurnStart,
    TurnStartRequest,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::evaluator::{
    DEFAULT_EVALUATOR_SYSTEM_PROMPT, GoalEvaluator, ModelGoalEvaluator, PluginGoalEvaluator,
    extract_config_string, resolve_evaluator_model, skill_prompt_body,
};
use crate::service::BUNDLE_ID;

/// Stable driver identifier registered by `hya/goal`.
pub const GOAL_DRIVER_ID: &str = "goal";

/// Goal-condition contract sections (`/guided-goal` shape): when an author
/// structures a goal at all, these are the expected `##` sections.
const GOAL_CONTRACT_SECTIONS: [&str; 5] = [
    "objective",
    "success criteria",
    "verification",
    "boundaries",
    "stop conditions",
];

/// Validate the structural goal-condition contract.
///
/// Free-form conditions stay allowed — the checks apply only when the author
/// already uses `##` section structure:
/// - at least four of the five contract sections must be present;
/// - the `verification` section, when present, must contain an executable
///   signal: a fenced code block, a backtick-quoted command, or a `$ ` line.
///
/// # Errors
/// Returns [`HostError::InvalidInput`] with the missing sections / missing
/// verification signal.
pub fn validate_goal_condition(condition: &str) -> Result<(), HostError> {
    let section_line = |section: &str| {
        condition.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("## ")
                && trimmed[3..]
                    .trim()
                    .to_ascii_lowercase()
                    .starts_with(section)
        })
    };
    let present = GOAL_CONTRACT_SECTIONS
        .iter()
        .filter(|section| section_line(section))
        .count();
    if present == 0 {
        return Ok(());
    }
    if present < 4 {
        return Err(HostError::InvalidInput(format!(
            "structured goal condition carries only {present}/5 contract sections \
             (objective, success criteria, verification, boundaries, stop conditions); \
             either complete the structure or drop the `##` headers"
        )));
    }
    let verification = condition
        .lines()
        .skip_while(|line| {
            !line
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("## verification")
        })
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with("## "))
        .collect::<Vec<_>>()
        .join("\n");
    let has_executable_signal = verification.contains("```")
        || verification.contains('`')
        || verification
            .lines()
            .any(|line| line.trim_start().starts_with("$ "));
    if !has_executable_signal {
        return Err(HostError::InvalidInput(
            "structured goal condition has a `## Verification` section without an \
             executable signal; add the exact command (fenced block, backticks, or a \
             `$ ` line)"
                .to_string(),
        ));
    }
    Ok(())
}

/// [`IterationGate`] that wraps a [`GoalEvaluator`].
pub struct GoalGate {
    condition: String,
    evaluator: Arc<dyn GoalEvaluator>,
}

impl GoalGate {
    /// Construct a new [`GoalGate`] for `condition` backed by `evaluator`.
    #[must_use]
    pub fn new(condition: String, evaluator: Arc<dyn GoalEvaluator>) -> Self {
        Self {
            condition,
            evaluator,
        }
    }
}

#[async_trait]
impl IterationGate for GoalGate {
    async fn judge(
        &self,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<GateOutcome, HostError> {
        let verdict = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(HostError::Cancelled),
            verdict = self.evaluator.evaluate(&self.condition, transcript, cancel) => verdict?,
        };
        if verdict.met {
            Ok(GateOutcome::Stop {
                reason: verdict.reason,
            })
        } else {
            Ok(GateOutcome::Continue {
                directive: format!(
                    "{}\n\nThe goal is not yet met: {}\nContinue working toward it.",
                    self.condition, verdict.reason
                ),
            })
        }
    }
}

/// [`IterationExecutor`] that runs one lead turn via [`HostRuntime::turn_runner`]
/// and renders the session transcript from [`HostRuntime::session_store`].
pub struct LeadTurnExecutor {
    runtime: Arc<dyn HostRuntime>,
    session: SessionId,
    agent: Option<AgentName>,
    model: Option<ModelRef>,
}

impl LeadTurnExecutor {
    /// Construct a lead-turn executor bound to `runtime` and `session`.
    #[must_use]
    pub fn new(
        runtime: Arc<dyn HostRuntime>,
        session: SessionId,
        agent: Option<AgentName>,
        model: Option<ModelRef>,
    ) -> Self {
        Self {
            runtime,
            session,
            agent,
            model,
        }
    }
}

#[async_trait]
impl IterationExecutor for LeadTurnExecutor {
    async fn run_iteration(
        &self,
        directive: &str,
        cancel: &CancellationToken,
    ) -> Result<String, HostError> {
        let outcome = self
            .runtime
            .turn_runner()
            .run_turn(
                TurnStartRequest {
                    session: self.session,
                    prompt: Some(directive.to_string()),
                    agent: self.agent.clone(),
                    model: self.model.clone(),
                    system_override: None,
                    metadata: None,
                    actor_claim: None,
                    guidance: None,
                    route: None,
                    start: TurnStart::Always,
                },
                cancel.clone(),
            )
            .await?;
        if let Some(error) = outcome.error {
            return Err(HostError::Internal(error));
        }
        let projection = self
            .runtime
            .session_store()
            .read_projection(self.session)
            .await?;
        Ok(render_transcript(&projection))
    }
}

/// Run goal mode: loop the lead session until the independent evaluator reports
/// the condition met, or a safety cap trips.
///
/// # Errors
/// Propagates non-cancellation host runtime or evaluator errors.
#[allow(clippy::too_many_arguments)]
pub async fn run_goal(
    runtime: Arc<dyn HostRuntime>,
    session: SessionId,
    agent: Option<AgentName>,
    model: Option<ModelRef>,
    condition: String,
    evaluator: Arc<dyn GoalEvaluator>,
    caps: SafetyCaps,
    cancel: CancellationToken,
) -> Result<DriverRunOutcome, HostError> {
    let executor = LeadTurnExecutor::new(runtime, session, agent, model);
    let gate = GoalGate::new(condition.clone(), evaluator);
    IterationDriver::new(caps)
        .with_stall_guard()
        .run(&executor, &gate, condition, cancel)
        .await
}

async fn resolve_evaluator_system_prompt(runtime: &dyn HostRuntime) -> String {
    for bundle_id in [BUNDLE_ID, "hya/goal-loop"] {
        if let Ok(Some(bundle)) = runtime.catalog_reader().get_bundle(bundle_id).await
            && let Some(skill) = bundle
                .skills()
                .iter()
                .find(|skill| skill.local_id == "evaluator-prompt")
        {
            return skill_prompt_body(&skill.content).to_string();
        }
    }
    DEFAULT_EVALUATOR_SYSTEM_PROMPT.to_string()
}

async fn resolve_configured_evaluator_model(runtime: &dyn HostRuntime) -> Option<String> {
    for bundle_id in [BUNDLE_ID, "hya/goal-loop"] {
        if let Ok(config) = runtime.catalog_reader().bundle_config(bundle_id).await
            && let Some(model) = extract_config_string(&config, "evaluator_model")
        {
            return Some(model);
        }
    }
    None
}

/// One goal-mode run.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GoalRunRequest {
    /// Lead session the goal drives.
    pub session: SessionId,
    /// Goal condition.
    pub goal: String,
    /// Iteration cap.
    pub max_iterations: u32,
    /// Wall-clock cap in seconds (`0` uses the default).
    pub max_wall_clock_secs: u64,
    /// Worker agent.
    pub agent: Option<AgentName>,
    /// Worker model.
    pub model: Option<ModelRef>,
    /// `{evaluator_model?, default_model?}`.
    pub config: Value,
}

/// Default `--max-iterations` of `hya -p`.
pub const DEFAULT_MAX_ITERATIONS: u32 = 6;

/// Arguments of the `-p` CLI contribution.
#[derive(serde::Deserialize)]
struct GoalArgs {
    prompt: String,
    #[serde(default)]
    max_iterations: Option<u32>,
    #[serde(default)]
    evaluator_model: Option<String>,
}

/// Bind goal evaluator resources through `runtime` and prepare the cancellable
/// goal driver future.
///
/// # Errors
/// Returns [`HostError::InvalidInput`] if a structured goal condition violates
/// the goal contract.
pub async fn prepare_goal(
    runtime: Arc<dyn HostRuntime>,
    request: GoalRunRequest,
    cancel: CancellationToken,
) -> Result<impl Future<Output = Result<DriverRunOutcome, HostError>> + use<>, HostError> {
    validate_goal_condition(&request.goal)?;

    let cli_model = extract_config_string(&request.config, "evaluator_model");
    let config_model = resolve_configured_evaluator_model(runtime.as_ref()).await;
    let default_model = extract_config_string(&request.config, "default_model")
        .or_else(|| request.model.as_ref().map(|m| m.as_str().to_string()));
    let evaluator_model = resolve_evaluator_model(
        cli_model.as_deref(),
        config_model.as_deref(),
        default_model.as_deref(),
    )
    .map(ModelRef::new);

    let system_prompt = resolve_evaluator_system_prompt(runtime.as_ref()).await;
    let fallback: Arc<dyn GoalEvaluator> = Arc::new(
        ModelGoalEvaluator::new(Arc::clone(&runtime), evaluator_model)
            .with_system_prompt(system_prompt),
    );
    let has_hook = runtime
        .extension_registry()
        .has_hook(Some(request.session), crate::evaluator::EVALUATE_HOOK)
        .await
        .unwrap_or(false);
    let evaluator: Arc<dyn GoalEvaluator> = if has_hook {
        Arc::new(
            PluginGoalEvaluator::new(Arc::clone(&runtime), Some(request.session))
                .with_fallback(Arc::clone(&fallback)),
        )
    } else {
        fallback
    };

    let caps = SafetyCaps {
        max_iterations: request.max_iterations,
        max_wall_clock: if request.max_wall_clock_secs == 0 {
            SafetyCaps::default().max_wall_clock
        } else {
            Duration::from_secs(request.max_wall_clock_secs)
        },
    };

    Ok(run_goal(
        runtime,
        request.session,
        request.agent,
        request.model,
        request.goal,
        evaluator,
        caps,
        cancel,
    ))
}

/// Native ABI v2 driver `hya/goal:goal`, behind `hya -p`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeGoalDriver;

#[async_trait]
impl NativeDriver for NativeGoalDriver {
    fn name(&self) -> &str {
        GOAL_DRIVER_ID
    }

    async fn run(
        &self,
        runtime: Arc<dyn HostRuntime>,
        request: DriverRequest,
        cancel: CancellationToken,
    ) -> Result<DriverReport, HostError> {
        let args: GoalArgs = serde_json::from_value(request.args)
            .map_err(|error| HostError::InvalidInput(format!("goal arguments: {error}")))?;
        let run = GoalRunRequest {
            session: request.session,
            goal: args.prompt,
            max_iterations: args.max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS),
            max_wall_clock_secs: 1800,
            agent: request.agent,
            model: request.model,
            config: serde_json::json!({ "evaluator_model": args.evaluator_model }),
        };
        let outcome = prepare_goal(runtime, run, cancel).await?.await?;
        Ok(DriverReport {
            stdout: format!("goal outcome: {outcome:?}\n"),
            ..DriverReport::default()
        })
    }
}
