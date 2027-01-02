//! Decision interfaces of the built-in engine. The host owns all execution.
mod context;
mod error;
mod retry;

pub use context::{
    ContextBudget, ContextBuilder, ContextInput, ContextItem, ContextKind, ContextMessage,
    ContextOrigin, ContextPart, ContextPlan, ContextTransfer, ContextUnit, ResultLimit,
};
pub use error::{ModuleBinding, ModuleError, module_fallback_summary};

pub use retry::{
    BuiltinRetry, NoRetry, RetryDecision, RetryFailure, RetryFailureClass, RetryInput, RetryPhase,
    RetryPolicy,
};

use std::sync::Arc;

/// Fixed slots. An absent override takes the built-in path.
#[derive(Clone, Default)]
pub struct EngineModules {
    pub context: Option<Arc<dyn ContextBuilder>>,
    pub retry: Option<Arc<dyn RetryPolicy>>,
}

/// The host resolves all selected implementations in a single publication.
/// Called only on first use in a session tree. A failed bind publishes nothing.
pub trait ModuleSource: Send + Sync {
    fn bind<'a>(
        &'a self,
        root: hya_domain::domain::SessionId,
        defaults: &'a Arc<EngineModules>,
    ) -> futures::future::BoxFuture<'a, Result<Arc<EngineModules>, String>>;
}
