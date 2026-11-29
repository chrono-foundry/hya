//! Bounded subagent orchestration primitives (ADR-0002, ADR-0015).
//!
//! [`SubagentGovernor`] bounds concurrent provider streams across general and
//! reserved stream classes while enforcing the fixed two-layer subagent depth
//! ceiling ([`MAX_SUBAGENT_DEPTH`]).

use std::sync::Arc;

use hya_runtime_abi::HostError;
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

/// File shape of the `subagents` block; an omitted field keeps the default.
#[derive(Debug, Default, serde::Deserialize)]
struct LimitsFile {
    max_concurrency: Option<usize>,
    per_run_budget: Option<u64>,
    per_team_turn_budget: Option<u64>,
    per_team_message_budget: Option<u64>,
}

/// Limits from the bundle config (`subagents` section or top level), then
/// the `HYA_SUBAGENT_*` overrides read through `env` (env wins; an
/// unparseable value keeps the configured one).
///
/// # Errors
/// [`HostError::InvalidInput`] when a configured limit is not a
/// non-negative integer.
pub fn limits_from(
    config: &serde_json::Value,
    env: impl Fn(&str) -> Option<String>,
) -> Result<SubagentLimits, HostError> {
    let section = config.get("subagents").unwrap_or(config);
    let file: LimitsFile = if section.is_null() {
        LimitsFile::default()
    } else {
        serde_json::from_value(section.clone()).map_err(|error| {
            HostError::InvalidInput(format!("hya/multi-agent `subagents` config: {error}"))
        })?
    };
    let override_with = |name: &str| env(name).and_then(|value| value.trim().parse::<u64>().ok());
    let defaults = SubagentLimits::default();
    let mut limits = SubagentLimits {
        max_concurrency: file.max_concurrency.unwrap_or(defaults.max_concurrency),
        per_run_budget: file.per_run_budget.unwrap_or(defaults.per_run_budget),
        per_team_turn_budget: file
            .per_team_turn_budget
            .unwrap_or(defaults.per_team_turn_budget),
        per_team_message_budget: file
            .per_team_message_budget
            .unwrap_or(defaults.per_team_message_budget),
    };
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
    Ok(limits)
}

#[cfg(test)]
mod limit_tests {
    #![allow(clippy::unwrap_used)]

    #[test]
    fn config_sets_limits_and_env_overrides_win() {
        let config =
            serde_json::json!({ "subagents": { "per_run_budget": 7, "per_team_turn_budget": 9 } });
        let env = |name: &str| match name {
            "HYA_SUBAGENT_TURN_BUDGET" => Some("3".to_owned()),
            "HYA_SUBAGENT_MESSAGE_BUDGET" => Some("not a number".to_owned()),
            _ => None,
        };
        let limits = super::limits_from(&config, env).unwrap();
        assert_eq!(limits.per_run_budget, 7);
        assert_eq!(limits.per_team_turn_budget, 3);
        assert_eq!(
            limits.per_team_message_budget,
            super::SubagentLimits::default().per_team_message_budget
        );
    }

    #[test]
    fn a_malformed_limit_is_refused() {
        for config in [
            serde_json::json!({ "subagents": { "per_run_budget": -1 } }),
            serde_json::json!({ "subagents": { "max_concurrency": "many" } }),
        ] {
            let error = super::limits_from(&config, |_| None).unwrap_err();
            assert!(
                matches!(&error, super::HostError::InvalidInput(message) if message.contains("subagents")),
                "{error:?}"
            );
        }
        assert_eq!(
            super::limits_from(&serde_json::Value::Null, |_| None).unwrap(),
            super::SubagentLimits::default()
        );
    }
}
