//! Authorized reasoning levels for one actual model candidate.
use super::error::{ModuleBinding, ModuleError};
use crate::provider::ReasoningEffort;
use futures::future::BoxFuture;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReasoningTarget {
    PrimaryAgent,
    ChildAgent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReasoningSource {
    NoDefault,
    GlobalDefault,
    ModelDefault,
    AgentDefault,
    InheritedRequest,
}

pub struct ReasoningInput<'a> {
    pub provider_id: &'a str,
    pub model_id: &'a str,
    pub agent_id: &'a str,
    pub target: ReasoningTarget,
    pub source: ReasoningSource,
    pub suggested_effort: Option<ReasoningEffort>,
    pub supported: &'a [ReasoningEffort],
    pub unknown_support: &'a [ReasoningEffort],
    pub refused: &'a [ReasoningEffort],
    pub allowed: &'a [ReasoningEffort],
    pub allow_omit: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReasoningDecision {
    Use(ReasoningEffort),
    /// Leave the provider's default in effect. Off explicitly requests no thinking.
    Omit,
}

pub trait ReasoningPolicy: Send + Sync {
    fn binding(&self) -> Option<&ModuleBinding> {
        None
    }
    fn resolve<'a>(
        &'a self,
        input: &'a ReasoningInput<'_>,
    ) -> BoxFuture<'a, Result<ReasoningDecision, ModuleError>>;
}
