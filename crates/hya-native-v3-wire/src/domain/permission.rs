//! Durable permission audit payloads for the native event log.

use serde::{Deserialize, Serialize};

use crate::domain::{SessionId, ToolCallId};

/// A normalized approval group and its identity within the session log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionGroup {
    /// Group key, scoped to this session log.
    pub key: String,
    /// Verbatim normalized selector.
    pub pattern: String,
}

/// The source of permission authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionSource {
    /// A user approval.
    User,
    /// The active permission mode.
    Mode,
    /// A configured permission rule.
    Rule,
}

/// A grant's lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionGrantScope {
    /// One invocation.
    Call,
    /// One tool step.
    Step,
    /// One assistant turn.
    Turn,
    /// The issuing session.
    Session,
    /// A remembered permission rule.
    Always,
}

/// Recorded grant, with the issuing policy generation and budget at the transition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionGrant {
    /// Durable grant identifier.
    pub id: String,
    /// Authority that issued or approved the decision.
    pub source: PermissionSource,
    /// Grant lifetime.
    pub scope: PermissionGrantScope,
    /// Verbatim normalized selector.
    pub pattern: String,
    /// Permission snapshot generation.
    pub snapshot_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Uses remaining at the recorded transition, or unlimited when absent.
    pub budget: Option<u32>,
    /// Exact selector and original inheritance boundary for a durable session grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<PermissionGrantBinding>,
}

/// Binding used to restore a session grant's live authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionGrantBinding {
    /// Serialized host approval key, including comparison kind and effect.
    pub selector: serde_json::Value,
    /// Project roots at issuance as serde-encoded OS strings, in their original order.
    pub roots: Vec<serde_json::Value>,
    /// Project that supplied the inheritance boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<crate::domain::ProjectId>,
}

/// A grant is identified by its issuing session and durable ID.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PermissionGrantRef {
    /// Session that issued the grant.
    pub session: SessionId,
    /// Durable grant ID from the issuing session's log.
    pub id: String,
}

/// A permission decision recorded for an invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOutcome {
    /// The policy permits execution.
    Allowed,
    /// The policy or approving actor refused execution.
    Denied,
    /// Execution is waiting on a reply.
    Pending,
}

/// Identical permission authority across one or more request runs.
/// The ordinal is relative to the batch's first requested call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionAttribution {
    /// Zero-based ordinal of the first covered call.
    pub start: usize,
    /// Number of covered calls in the first run.
    pub count: usize,
    /// Distance between adjacent covered ordinals, defaulting to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stride: Option<usize>,
    /// Other ordinal runs sharing this authority.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_runs: Vec<PermissionOrdinalRun>,
    /// Unpadded standard Base64 bitmap, with bit 0 at `start`, in least-significant-bit order.
    /// When present it replaces all runs, and `count` is its population.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitset_b64: Option<String>,
    /// Recorded outcome for the run.
    pub outcome: PermissionOutcome,
    /// Groups this run is waiting on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Matched rule selectors, qualified by decision tier.
    pub rule_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Scoped authority selected for these calls.
    pub grants: Vec<PermissionGrantRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Authority that issued or approved the decision.
    pub source: Option<PermissionSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Override when a live recheck used a newer generation.
    pub generation: Option<u64>,
}

/// Arithmetic run of request ordinals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOrdinalRun {
    /// First request ordinal.
    pub start: usize,
    /// Number of requests.
    pub count: usize,
    /// Distance between adjacent ordinals.
    pub stride: usize,
}

impl PermissionAttribution {
    /// Whether this decision applies at a request ordinal.
    pub fn covers(&self, ordinal: usize) -> bool {
        if let Some(bitmap) = &self.bitset_b64 {
            use base64::Engine as _;
            return ordinal.checked_sub(self.start).is_some_and(|offset| {
                base64::engine::general_purpose::STANDARD_NO_PAD
                    .decode(bitmap)
                    .ok()
                    .and_then(|bytes| bytes.get(offset / 8).copied())
                    .is_some_and(|byte| byte & (1 << (offset % 8)) != 0)
            });
        }
        let covers = |start: usize, count, stride: usize| {
            ordinal.checked_sub(start).is_some_and(|offset| {
                stride != 0 && offset % stride == 0 && offset / stride < count
            })
        };
        covers(self.start, self.count, self.stride.unwrap_or(1))
            || self
                .additional_runs
                .iter()
                .any(|run| covers(run.start, run.count, run.stride))
    }
}

/// Final authority recorded atomically with a tool result when it overrides
/// the pre-dispatch batch, or when a mixed step's summary is still being built.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolAuthorization {
    /// Policy generation fenced at dispatch.
    pub snapshot_generation: u64,
    /// Final permission outcome.
    pub outcome: PermissionOutcome,
    /// Governing authority.
    pub source: PermissionSource,
    /// Matched rule selectors.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rule_ids: Vec<String>,
    /// Grants selected for the call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<PermissionGrantRef>,
}

/// A compact record for a tool batch or mixed assistant step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionBatch {
    /// Permission snapshot generation.
    pub snapshot_generation: u64,
    /// Zero-based model round.
    pub step: u32,
    /// Anchor in the original request order.
    pub first_call: ToolCallId,
    /// Settlements overlay the initial batch at matching request ordinals.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settled: bool,
    /// This is the final delegated batch, so its Step and Call grants expire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closes_step: bool,
    /// Calls allowed by this decision.
    pub allowed_count: usize,
    /// Calls denied by this decision.
    pub denied_count: usize,
    /// Calls waiting for approval.
    pub pending_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Explicit IDs for singleton denied runs. Longer runs resolve against request order.
    pub denied_calls: Vec<ToolCallId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Runs of calls sharing permission authority.
    pub attribution: Vec<PermissionAttribution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Groups opened or joined by this decision.
    pub groups: Vec<PermissionGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Group keys settled by the batch.
    pub closed_groups: Vec<String>,
}

/// Why a grant left the active projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRevocation {
    /// Explicitly revoked.
    Revoked,
    /// No remaining authorized executions.
    Exhausted,
    /// Temporary grant left over from a stopped runtime.
    Expired,
}
