//! Shared iteration-driver primitives used by iterative native bundles
//! (`hya/goal` and `hya/loop`).

use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hya_proto::{PartProjection, Projection};
use hya_runtime_abi::{DriverRunOutcome, HostError};
use tokio_util::sync::CancellationToken;

/// Default wall-clock safety cap in seconds (30 minutes).
pub const DEFAULT_MAX_WALL_CLOCK_SECS: u64 = 1800;

/// Hard stops for iteration drivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SafetyCaps {
    /// Maximum worker iterations before capping / budget-limited wrap-up.
    pub max_iterations: u32,
    /// Wall-clock budget for the whole run.
    pub max_wall_clock: Duration,
}

impl Default for SafetyCaps {
    fn default() -> Self {
        Self {
            max_iterations: 50,
            max_wall_clock: Duration::from_secs(DEFAULT_MAX_WALL_CLOCK_SECS),
        }
    }
}

/// Decision from an [`IterationGate`] after one transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateOutcome {
    /// Stop the driver successfully.
    Stop {
        /// Reason recorded on [`DriverRunOutcome::Achieved`].
        reason: String,
    },
    /// Stop without achieving the target.
    Stalled,
    /// Stop because a deterministic condition is unusable.
    InvalidCondition {
        /// Condition failure description.
        reason: String,
    },
    /// Run another worker iteration with this directive.
    Continue {
        /// Next prompt/directive for the executor.
        directive: String,
    },
}

/// Independent stop authority for iterative runs.
#[async_trait]
pub trait IterationGate: Send + Sync {
    /// Judge whether to stop or continue.
    ///
    /// # Errors
    /// Return [`HostError`] to fail the run.
    async fn judge(
        &self,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<GateOutcome, HostError>;
}

/// Runs one worker iteration given a directive string.
#[async_trait]
pub trait IterationExecutor: Send + Sync {
    /// Execute one iteration and return a transcript for judging.
    ///
    /// # Errors
    /// Propagates turn/store failures.
    async fn run_iteration(
        &self,
        directive: &str,
        cancel: &CancellationToken,
    ) -> Result<String, HostError>;
}

/// Drives executor/gate pairs under [`SafetyCaps`].
pub struct IterationDriver {
    /// Caps applied each iteration.
    pub caps: SafetyCaps,
    /// Behavioral stall guard: stop as [`DriverRunOutcome::Stalled`] when two
    /// consecutive iterations render identical activity.
    stall_guard: bool,
}

impl IterationDriver {
    /// Create a driver with the given caps.
    #[must_use]
    pub fn new(caps: SafetyCaps) -> Self {
        Self {
            caps,
            stall_guard: false,
        }
    }

    /// Enable the behavioral stall guard (goal mode).
    #[must_use]
    pub fn with_stall_guard(mut self) -> Self {
        self.stall_guard = true;
        self
    }

    /// Run until the gate stops, a cap trips, or cancel fires.
    ///
    /// # Errors
    /// Propagates non-cancellation executor/gate errors.
    pub async fn run(
        &self,
        executor: &dyn IterationExecutor,
        gate: &dyn IterationGate,
        initial_directive: String,
        cancel: CancellationToken,
    ) -> Result<DriverRunOutcome, HostError> {
        let start = Instant::now();
        let mut directive = initial_directive;
        let mut iterations = 0u32;
        let mut previous_transcript: Option<String> = None;
        let mut previous_activity: Option<u64> = None;
        loop {
            if cancel.is_cancelled() {
                return Ok(DriverRunOutcome::Cancelled);
            }
            let which = if iterations >= self.caps.max_iterations {
                Some("max_iterations")
            } else if start.elapsed() >= self.caps.max_wall_clock {
                Some("max_wall_clock")
            } else {
                None
            };
            if let Some(which) = which {
                if iterations == 0 {
                    return Ok(DriverRunOutcome::Capped {
                        iterations,
                        which: which.to_string(),
                    });
                }
                // Budget exhaustion is not completion: run exactly one wrap-up
                // pass that demands a handoff summary, then report
                // `BudgetLimited` instead of forging an `Achieved`.
                match executor
                    .run_iteration(&wrap_up_directive(which), &cancel)
                    .await
                {
                    Err(HostError::Cancelled) => return Ok(DriverRunOutcome::Cancelled),
                    result => {
                        result?;
                    }
                }
                if cancel.is_cancelled() {
                    return Ok(DriverRunOutcome::Cancelled);
                }
                return Ok(DriverRunOutcome::BudgetLimited {
                    iterations,
                    which: which.to_string(),
                });
            }
            iterations += 1;
            let transcript = match executor.run_iteration(&directive, &cancel).await {
                Err(HostError::Cancelled) => return Ok(DriverRunOutcome::Cancelled),
                result => result?,
            };
            if cancel.is_cancelled() {
                return Ok(DriverRunOutcome::Cancelled);
            }
            if self.stall_guard {
                // Stall guard (behavioral tripwire): fingerprint this iteration's
                // own activity — the transcript suffix appended over the previous
                // one. Two identical consecutive contributions mean the run is
                // repeating itself; stop instead of burning the budget.
                let activity = previous_transcript
                    .as_ref()
                    .and_then(|previous| transcript.strip_prefix(previous.as_str()))
                    .unwrap_or(transcript.as_str());
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                activity.hash(&mut hasher);
                let activity_fp = hasher.finish();
                if previous_activity == Some(activity_fp) {
                    return Ok(DriverRunOutcome::Stalled { iterations });
                }
                previous_activity = Some(activity_fp);
                previous_transcript = Some(transcript.clone());
            }
            let judgment = match gate.judge(&transcript, &cancel).await {
                Err(HostError::Cancelled) => return Ok(DriverRunOutcome::Cancelled),
                result => result?,
            };
            if cancel.is_cancelled() {
                return Ok(DriverRunOutcome::Cancelled);
            }
            match judgment {
                GateOutcome::Stop { reason } => {
                    return Ok(DriverRunOutcome::Achieved { iterations, reason });
                }
                GateOutcome::Stalled => return Ok(DriverRunOutcome::Stalled { iterations }),
                GateOutcome::InvalidCondition { reason } => {
                    return Ok(DriverRunOutcome::InvalidCondition { iterations, reason });
                }
                GateOutcome::Continue { directive: next } => directive = next,
            }
        }
    }
}

/// Wrap-up directive for the [`DriverRunOutcome::BudgetLimited`] pass: no new
/// substantive work, hand off verifiable state instead.
#[must_use]
pub fn wrap_up_directive(which: &str) -> String {
    format!(
        "BUDGET LIMIT REACHED ({which}). Do not start any new substantive work. \
         Wrap up now: report what was completed, the current verifiable state, \
         and the remaining work as a handoff. Budget exhaustion is not completion."
    )
}

/// Render a simple role-tagged transcript string from a session projection.
#[must_use]
pub fn render_transcript(projection: &Projection) -> String {
    let mut out = String::new();
    for message in &projection.session.messages {
        let mut text = String::new();
        for part in &message.parts {
            match part {
                PartProjection::Text { text: chunk, .. } => text.push_str(chunk),
                // Tool activity is part of the iteration fingerprint: two
                // rounds running the identical tools with identical inputs
                // must render identical transcripts (stall guard).
                PartProjection::Tool { name, state, .. } => {
                    text.push_str(&format!("[tool:{name}:{state:?}]"));
                }
                PartProjection::Reasoning { .. } => {}
            }
        }
        out.push_str(&format!("[{:?}] {}\n", message.role, text));
    }
    out
}

/// Strip YAML frontmatter (`---\n...\n---\n`) from a `SKILL.md` document,
/// returning its trimmed body.
#[must_use]
pub fn skill_prompt_body(content: &str) -> &str {
    content
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n").map(|(_, body)| body.trim()))
        .unwrap_or(content)
}
