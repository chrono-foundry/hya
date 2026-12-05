//! Runtime failures returned by the kernel and by the session engine built on it.

use std::sync::Arc;

use thiserror::Error;

/// Top-level error for session/turn/orchestration paths.
#[derive(Clone, Error, Debug)]
pub enum CoreError {
    /// Bundle catalog or package resolution failed: the engine's
    /// `crate::bundle::BundleError`.
    #[error(transparent)]
    Bundle(Arc<dyn std::error::Error + Send + Sync>),
    /// Model provider transport or protocol failure (shared via `Arc` for clone).
    #[error(transparent)]
    Provider(Arc<crate::provider::ProviderError>),
    /// Tool execution or permission failure (shared via `Arc` for clone).
    #[error(transparent)]
    Tool(Arc<crate::tool::ToolError>),
    /// SQLite store / projection failure.
    #[error(transparent)]
    Store(#[from] crate::store::StoreError),
    /// Runtime candidate publication or refresh failed: the engine's
    /// `RuntimeRefreshError`.
    #[error(transparent)]
    RuntimeRefresh(Arc<dyn std::error::Error + Send + Sync>),
    /// Cooperative cancellation (turn token or takeover).
    #[error("cancelled")]
    Cancelled,
    /// Requested agent id is not present in the bound catalog.
    #[error("AGENT_DEFINITION_MISSING: `{agent_id}`")]
    AgentDefinitionMissing {
        /// Missing agent stable id.
        agent_id: String,
    },
    /// Caller-supplied parameters or preflight checks failed.
    #[error("invalid: {0}")]
    Invalid(String),
    /// One bundle's runtime generation could not be prepared (its process,
    /// MCP server, declarations, or configuration); the refresh that hit it
    /// keeps the previous generation published.
    #[error("bundle `{bundle_id}`: {source}")]
    BundleRuntime {
        /// Stable id of the bundle that failed.
        bundle_id: String,
        /// Why it failed.
        source: Box<CoreError>,
    },
    /// Independent refresh failures, kept as source id / diagnostic pairs
    /// across the single-error catalog-refresh trait boundary.
    #[error("bundle refresh failed: {}", .0.iter().map(|(id, error)| format!("{id}: {error}")).collect::<Vec<_>>().join("; "))]
    BundleRefresh(Vec<(String, String)>),
    /// The session already has an active turn; a session runs at most one
    /// turn at a time (single-active-turn invariant).
    #[error("TURN_ALREADY_ACTIVE: session `{session}` already has an active turn")]
    TurnAlreadyActive {
        /// The busy session.
        session: hya_native_v3_wire::domain::SessionId,
    },
}

impl CoreError {
    /// Wrap a bundle catalog or package error as [`CoreError::Bundle`].
    pub fn bundle(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Bundle(Arc::new(error))
    }

    /// Wrap a runtime refresh error as [`CoreError::RuntimeRefresh`].
    pub fn runtime_refresh(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::RuntimeRefresh(Arc::new(error))
    }
}

impl From<crate::provider::ProviderError> for CoreError {
    fn from(error: crate::provider::ProviderError) -> Self {
        Self::Provider(Arc::new(error))
    }
}

impl From<crate::tool::ToolError> for CoreError {
    fn from(error: crate::tool::ToolError) -> Self {
        Self::Tool(Arc::new(error))
    }
}
