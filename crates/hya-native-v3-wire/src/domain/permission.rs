//! Durable permission audit payloads for the native event log.

use serde::{Deserialize, Serialize};

use crate::domain::{SessionId, ToolCallId};

/// Normalized approval group and its identity within the session log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionGroup {
    /// Group key.
    pub key: String,
    /// Normalized selector.
    pub pattern: String,
}

/// Source of permission authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionSource {
    /// User approval.
    User,
    /// Active permission mode.
    Mode,
    /// Configured permission rule.
    Rule,
}

/// Grant lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionGrantScope {
    /// One invocation.
    Call,
    /// One tool step.
    Step,
    /// One assistant turn.
    Turn,
    /// Issuing session.
    Session,
    /// Remembered rule.
    Always,
}

/// Recorded grant with issuing policy generation and budget.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionGrant {
    /// Durable grant identifier.
    pub id: String,
    /// Issuing authority.
    pub source: PermissionSource,
    /// Grant lifetime.
    pub scope: PermissionGrantScope,
    /// Normalized selector.
    pub pattern: String,
    /// Permission snapshot generation.
    pub snapshot_generation: u64,
    /// Remaining uses, or unlimited when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<u32>,
    /// Selector and inheritance boundary for a durable session grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<PermissionGrantBinding>,
}

/// Binding used to restore a session grant's live authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionGrantBinding {
    /// Serialized host approval key.
    pub selector: serde_json::Value,
    /// Project roots at issuance.
    pub roots: Vec<serde_json::Value>,
    /// Owning project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<crate::domain::ProjectId>,
}

/// Grant reference by issuing session and durable ID.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PermissionGrantRef {
    /// Issuing session.
    pub session: SessionId,
    /// Durable grant ID.
    pub id: String,
}

/// Permission decision recorded for an invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOutcome {
    /// Permitted.
    Allowed,
    /// Refused.
    Denied,
    /// Waiting on approval.
    Pending,
}

/// Identical permission authority across one or more request runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionAttribution {
    /// First covered ordinal.
    pub start: usize,
    /// Number of covered calls in first run (or bitmap population).
    pub count: usize,
    /// Distance between adjacent covered ordinals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stride: Option<usize>,
    /// Additional ordinal runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_runs: Vec<PermissionOrdinalRun>,
    /// Optional unpadded standard Base64 bitmap rooted at `start`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitset_b64: Option<String>,
    /// Recorded outcome.
    pub outcome: PermissionOutcome,
    /// Groups waiting on approval.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// Matched rule selectors.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rule_ids: Vec<String>,
    /// Selected scoped grants.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<PermissionGrantRef>,
    /// Issuing authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PermissionSource>,
    /// Newer recheck generation override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

/// Arithmetic run of request ordinals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOrdinalRun {
    /// First request ordinal.
    pub start: usize,
    /// Number of requests.
    pub count: usize,
    /// Stride between adjacent ordinals.
    pub stride: usize,
}

impl PermissionAttribution {
    /// Whether this decision applies at a request ordinal.
    pub fn covers(&self, ordinal: usize) -> bool {
        if let Some(bitmap) = &self.bitset_b64 {
            use base64::Engine as _;
            return ordinal.checked_sub(self.start).is_some_and(|off| {
                base64::engine::general_purpose::STANDARD_NO_PAD
                    .decode(bitmap)
                    .ok()
                    .and_then(|b| b.get(off / 8).copied())
                    .is_some_and(|byte| byte & (1 << (off % 8)) != 0)
            });
        }
        let hit = |s: usize, c, k: usize| {
            ordinal
                .checked_sub(s)
                .is_some_and(|o| k != 0 && o % k == 0 && o / k < c)
        };
        hit(self.start, self.count, self.stride.unwrap_or(1))
            || self
                .additional_runs
                .iter()
                .any(|r| hit(r.start, r.count, r.stride))
    }
}

/// Final authority recorded atomically with a tool result.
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

/// Compact record for a tool batch or mixed assistant step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionBatch {
    /// Permission snapshot generation.
    pub snapshot_generation: u64,
    /// Zero-based model round.
    pub step: u32,
    /// Anchor in original request order.
    pub first_call: ToolCallId,
    /// Whether this overlays an earlier batch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settled: bool,
    /// Whether this closes the step and expires Step/Call grants.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closes_step: bool,
    /// Allowed calls.
    pub allowed_count: usize,
    /// Denied calls.
    pub denied_count: usize,
    /// Pending calls.
    pub pending_count: usize,
    /// Explicit IDs for singleton denied runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denied_calls: Vec<ToolCallId>,
    /// Attribution runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attribution: Vec<PermissionAttribution>,
    /// Opened or joined groups.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<PermissionGroup>,
    /// Settled group keys.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_groups: Vec<String>,
}

/// Why a grant left the active projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRevocation {
    /// Explicitly revoked.
    Revoked,
    /// Budget exhausted.
    Exhausted,
    /// Temporary grant expired.
    Expired,
}
