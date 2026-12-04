//! Error types for host capabilities.

use std::fmt;

use hya_native_v3_wire::domain::tool_error::ToolError;
use serde::{Deserialize, Serialize};

/// Typed errors returned by [`super::HostRuntime`] services and native
/// extension traits.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "detail", rename_all = "snake_case")]
pub enum HostError {
    /// Requested session, state entry, agent, skill, or bundle was not found.
    NotFound(String),
    /// Optimistic concurrency or claim ownership conflict.
    Conflict(String),
    /// Claim epoch or lease has expired or been superseded.
    StaleClaim(String),
    /// Caller supplied malformed or out-of-range arguments.
    InvalidInput(String),
    /// Caller lacks permission for the requested operation.
    PermissionDenied(String),
    /// Backing service, transport, or model route is unavailable.
    Unavailable(String),
    /// Cooperative cancellation triggered.
    Cancelled,
    /// Persistence or state storage error.
    Storage(String),
    /// Uncategorized internal error.
    Internal(String),
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::Conflict(msg) => write!(f, "conflict: {msg}"),
            Self::StaleClaim(msg) => write!(f, "stale claim: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Self::Unavailable(msg) => write!(f, "unavailable: {msg}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
            Self::Internal(msg) => write!(f, "internal host error: {msg}"),
        }
    }
}

impl std::error::Error for HostError {}

impl From<ToolError> for HostError {
    fn from(error: ToolError) -> Self {
        match error {
            ToolError::Input(msg) => Self::InvalidInput(msg),
            ToolError::Permission(err) => Self::PermissionDenied(err.to_string()),
            ToolError::Cancelled => Self::Cancelled,
            ToolError::Overloaded(msg) => Self::Unavailable(msg),
            ToolError::Io(err) => Self::Storage(err.to_string()),
            ToolError::Json(err) => Self::InvalidInput(err.to_string()),
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<HostError> for ToolError {
    fn from(error: HostError) -> Self {
        match error {
            HostError::InvalidInput(msg) => Self::Input(msg),
            HostError::Cancelled => Self::Cancelled,
            HostError::Unavailable(msg) => Self::Overloaded(msg),
            other => Self::Other(other.to_string()),
        }
    }
}
