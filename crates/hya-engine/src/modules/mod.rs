//! Decision interfaces of the built-in engine. The host owns all execution.
mod error;
mod retry;

pub use error::ModuleError;

pub use retry::{
    BuiltinRetry, NoRetry, RetryDecision, RetryFailure, RetryFailureClass, RetryInput, RetryPhase,
    RetryPolicy,
};

use std::sync::Arc;

/// Fixed slots. An absent override takes the built-in path.
#[derive(Clone, Default)]
pub(crate) struct EngineModules {
    pub retry: Option<Arc<dyn RetryPolicy>>,
}
