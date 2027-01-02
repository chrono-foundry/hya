//! Decision interfaces of the built-in engine. The host owns all execution.
pub(crate) mod compaction;
mod context;
mod continuation;
mod ending;
mod error;
mod reasoning;
mod retry;
mod routing;
mod tools;

pub use compaction::{
    BuiltinCompaction, Compaction, CompactionDecision, CompactionInput, CompactionModule,
    CompactionWindow, ExternalCompaction, FoldAccess, FoldAttempt, FoldContent, FoldCut,
    FoldDecision, FoldExchange, FoldFile, FoldInput, FoldMessage, FoldPart, FoldPartKind,
    FoldResult, FoldSummary, FoldTrigger,
};
pub use context::{
    ContextBudget, ContextBuilder, ContextInput, ContextItem, ContextKind, ContextMessage,
    ContextOrigin, ContextPart, ContextPlan, ContextTransfer, ContextUnit, ResultLimit,
};
pub use continuation::{
    Continuation, ContinuationPolicy, EndBudget, EndContext, EndSignal, RoundDecision,
    RoundEndInput, TurnDecision, TurnEndInput,
};
pub(crate) use ending::answer_tail;
pub use ending::{Narration, classify_ending};
pub use error::{ModuleBinding, ModuleError, engine_notice_summary};

pub use reasoning::{
    ReasoningDecision, ReasoningInput, ReasoningPolicy, ReasoningSource, ReasoningTarget,
};
pub use retry::{
    BuiltinRetry, NoRetry, RetryDecision, RetryFailure, RetryFailureClass, RetryInput, RetryPhase,
    RetryPolicy,
};

pub use tools::{
    ToolCandidate, ToolCodeMode, ToolRef, ToolSelection, ToolSelectionInput, ToolSelector,
};

pub use routing::{
    CandidateId, FallbackDecision, FallbackFailure, FallbackInput, FallbackPolicy, ModelCandidate,
    ModelSelection, ModelSelectionInput, ModelSelector,
};

use std::sync::Arc;

/// Fixed slots. An absent override takes the built-in path.
#[derive(Clone, Default)]
pub struct EngineModules {
    pub compaction: Option<CompactionModule>,
    pub context: Option<Arc<dyn ContextBuilder>>,
    pub reasoning: Option<Arc<dyn ReasoningPolicy>>,
    pub retry: Option<Arc<dyn RetryPolicy>>,
    pub model: Option<Arc<dyn ModelSelector>>,
    pub fallback: Option<Arc<dyn FallbackPolicy>>,
    pub tools: Option<Arc<dyn ToolSelector>>,
    pub continuation: Option<Continuation>,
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
