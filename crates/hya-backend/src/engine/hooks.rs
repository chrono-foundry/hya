//! One ordered hook chain per dispatch site (ADR-0040).
//!
//! Every hook source (a native bundle, a JS bundle through the plugin host,
//! or a core built-in) is an [`hya_tool::host_runtime::NativeHook`]. A [`HookChain`]
//! holds [`HookEntry`] values in dispatch order; an entry adds the scope (which
//! hook names it admits, whether it sees events) and keeps its source alive.
//! Tool hooks share immutable payloads through the host dispatch model.

use hya_provider::ProviderError;

mod activation;
mod chain;
mod tool;
pub(crate) use hya_native_v3_wire::domain::hook_matcher::{HookMatcher, HookMode};
pub(crate) use tool::TurnHookGrants;
pub(crate) use tool::{BeforeHookOutcome, HostHook, HostToolHook};

pub(crate) use activation::{
    activation_hook_for, activation_hook_generation, replace_activation_hooks,
    scope_activation_hooks, scope_optional_activation_hooks,
};
pub use chain::HookChain;
pub use chain::HookEntry;
pub(crate) use chain::ScopedHook;
pub use hya_tool::host_runtime::{
    HeadlessRunPhase, HookPoint, NativeChatParamsInput, NativeCommandBeforeInput,
    NativeCommandBeforeOutcome, NativeCompactionAfterInput, NativeCompactionBeforeInput,
    NativeCompactionDecision, NativeCompactionTrigger, NativeHeadlessRunInput, NativeHook,
    NativeMessageUserBeforeInput, NativeModelFallbackInput, NativePermissionApproveInput,
    NativeSessionCloseInput, NativeSessionLifecycleInput, NativeSessionRestoreInput,
    NativeStreamPermit, NativeStreamPermitInput, NativeTextCompleteInput, NativeToolAfterInput,
    NativeToolAfterOutcome, NativeToolBeforeInput, NativeToolBeforeOutcome, NativeToolResult,
    NativeTurnStopInput, ToolVisibilityInput, ToolVisibilityOutcome,
};

/// Classification of a pre-stream provider failure, carried to
/// `model.fallback` hooks as [`NativeModelFallbackInput::error_class`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelFailureClass {
    /// Transient: transport, rate limit, or server error.
    Retryable,
    /// The provider does not know the model.
    UnknownModel,
    /// Credentials expired or were rejected.
    Auth,
    /// The request was rejected as invalid.
    InvalidRequest,
    /// Anything else.
    Other,
}

impl ModelFailureClass {
    /// Classify a provider error.
    #[must_use]
    pub fn of(error: &ProviderError) -> Self {
        if error.is_retryable_before_stream() {
            return Self::Retryable;
        }
        match error {
            ProviderError::UnknownModel(_) => Self::UnknownModel,
            ProviderError::AuthExpired { .. }
            | ProviderError::HttpStatus {
                status: 401 | 403, ..
            } => Self::Auth,
            ProviderError::HttpStatus { status, .. } if (400..500).contains(status) => {
                Self::InvalidRequest
            }
            ProviderError::Incompatible(_) => Self::InvalidRequest,
            _ => Self::Other,
        }
    }

    /// Wire spelling (`retryable`, `unknown_model`, `auth`, `invalid_request`, `other`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::UnknownModel => "unknown_model",
            Self::Auth => "auth",
            Self::InvalidRequest => "invalid_request",
            Self::Other => "other",
        }
    }
}

pub(crate) mod chat_params;
pub use chat_params::{
    ChatParamsContext, ChatParamsHook, ChatParamsScalarPatch, ChatParamsScope, ChatParamsState,
};
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

#[cfg(test)]
pub(crate) mod publish_counts {
    use std::cell::Cell;

    thread_local! {
        pub(crate) static PLUGIN_LOCKS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static ACTIVATION_LOCKS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static CAPTURE_LOCKS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static CHAIN_BUILDS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static LIVE_CLOCKS: Cell<usize> = const { Cell::new(0) };
    }
}
