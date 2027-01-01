/// Module failures never carry provider bodies, prompts or bundle diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ModuleError {
    #[error("module unavailable")]
    Unavailable,
    #[error("module deadline exceeded")]
    Timeout,
    #[error("module cancelled")]
    Cancelled,
    #[error("incompatible module")]
    Incompatible,
    #[error("invalid module decision")]
    InvalidDecision,
    #[error("module execution failed")]
    ExecutionFailed,
}
