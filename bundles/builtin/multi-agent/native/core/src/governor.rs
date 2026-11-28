//! Bounded subagent orchestration primitives (ADR-0002, ADR-0015).
//!
//! [`SubagentGovernor`] bounds concurrent provider streams across general and
//! reserved stream classes while enforcing the fixed two-layer subagent depth
//! ceiling ([`MAX_SUBAGENT_DEPTH`]).

use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Hardcoded subagent recursion depth limit (ADR-0015): root -> child -> grandchild.
pub const MAX_SUBAGENT_DEPTH: u32 = 2;

const DEFAULT_GENERAL_STREAM_PERMITS: usize = 100;
const MAX_GENERAL_STREAM_PERMITS: usize = DEFAULT_GENERAL_STREAM_PERMITS;
const RESERVED_STREAM_PERMITS: usize = 28;

/// Configurable caps for nested/parallel subagent execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubagentLimits {
    /// Concurrent general streaming slots (clamped to `1..=100`).
    pub max_concurrency: usize,
    /// Maximum live members per team root (including parked workflow actors).
    pub per_run_budget: u64,
    /// Maximum resident turns per team root.
    pub per_team_turn_budget: u64,
    /// Maximum `MailSent` events per team root.
    pub per_team_message_budget: u64,
}

impl Default for SubagentLimits {
    fn default() -> Self {
        Self {
            max_concurrency: DEFAULT_GENERAL_STREAM_PERMITS,
            per_run_budget: 1024,
            per_team_turn_budget: 1024,
            per_team_message_budget: 1024,
        }
    }
}

/// Enforces [`SubagentLimits`] at runtime using independent general and
/// reserved provider-stream semaphores.
#[derive(Clone, Debug)]
pub struct SubagentGovernor {
    limits: SubagentLimits,
    general_stream_sem: Arc<Semaphore>,
    reserved_stream_sem: Arc<Semaphore>,
}

impl SubagentGovernor {
    /// Create a governor enforcing `limits` (`max_concurrency` clamped to `1..=100`).
    #[must_use]
    pub fn new(limits: SubagentLimits) -> Self {
        let mut limits = limits;
        limits.max_concurrency = limits.max_concurrency.clamp(1, MAX_GENERAL_STREAM_PERMITS);
        Self {
            limits,
            general_stream_sem: Arc::new(Semaphore::new(limits.max_concurrency)),
            reserved_stream_sem: Arc::new(Semaphore::new(RESERVED_STREAM_PERMITS)),
        }
    }

    /// Return the configured limits.
    #[must_use]
    pub fn limits(&self) -> SubagentLimits {
        self.limits
    }

    /// Maximum subagent recursion depth: hardcoded [`MAX_SUBAGENT_DEPTH`].
    #[must_use]
    pub fn max_depth(&self) -> u32 {
        MAX_SUBAGENT_DEPTH
    }

    /// Acquire one general provider-stream permit.
    pub async fn acquire_general_stream(&self) -> Option<OwnedSemaphorePermit> {
        self.general_stream_sem.clone().acquire_owned().await.ok()
    }

    /// Acquire one reserved provider-stream permit.
    pub async fn acquire_reserved_stream(&self) -> Option<OwnedSemaphorePermit> {
        self.reserved_stream_sem.clone().acquire_owned().await.ok()
    }

    /// Number of general provider-stream permits currently available.
    #[must_use]
    pub fn available_general_stream_permits(&self) -> usize {
        self.general_stream_sem.available_permits()
    }

    /// Number of reserved provider-stream permits currently available.
    #[must_use]
    pub fn available_reserved_stream_permits(&self) -> usize {
        self.reserved_stream_sem.available_permits()
    }
}

/// Limits from the bundle config (`subagents` section or top level), then
/// the `HYA_SUBAGENT_*` overrides read through `env` (env wins; an
/// unparseable value keeps the configured one).
#[must_use]
pub fn limits_from(
    config: &serde_json::Value,
    env: impl Fn(&str) -> Option<String>,
) -> SubagentLimits {
    let section = config.get("subagents").unwrap_or(config);
    let field = |name: &str| section.get(name).and_then(serde_json::Value::as_u64);
    let override_with = |name: &str| env(name).and_then(|value| value.trim().parse::<u64>().ok());
    let mut limits = SubagentLimits::default();
    if let Some(value) = field("max_concurrency").and_then(|value| usize::try_from(value).ok()) {
        limits.max_concurrency = value;
    }
    if let Some(value) = field("per_run_budget") {
        limits.per_run_budget = value;
    }
    if let Some(value) = field("per_team_turn_budget") {
        limits.per_team_turn_budget = value;
    }
    if let Some(value) = field("per_team_message_budget") {
        limits.per_team_message_budget = value;
    }
    if let Some(value) =
        override_with("HYA_SUBAGENT_MAX_CONCURRENCY").and_then(|value| usize::try_from(value).ok())
    {
        limits.max_concurrency = value;
    }
    if let Some(value) = override_with("HYA_SUBAGENT_BUDGET") {
        limits.per_run_budget = value;
    }
    if let Some(value) = override_with("HYA_SUBAGENT_TURN_BUDGET") {
        limits.per_team_turn_budget = value;
    }
    if let Some(value) = override_with("HYA_SUBAGENT_MESSAGE_BUDGET") {
        limits.per_team_message_budget = value;
    }
    limits
}

#[cfg(test)]
mod limit_tests {
    #[test]
    fn config_sets_limits_and_env_overrides_win() {
        let config =
            serde_json::json!({ "subagents": { "per_run_budget": 7, "per_team_turn_budget": 9 } });
        let env = |name: &str| match name {
            "HYA_SUBAGENT_TURN_BUDGET" => Some("3".to_owned()),
            "HYA_SUBAGENT_MESSAGE_BUDGET" => Some("not a number".to_owned()),
            _ => None,
        };
        let limits = super::limits_from(&config, env);
        assert_eq!(limits.per_run_budget, 7);
        assert_eq!(limits.per_team_turn_budget, 3);
        assert_eq!(
            limits.per_team_message_budget,
            super::SubagentLimits::default().per_team_message_budget
        );
    }
}
