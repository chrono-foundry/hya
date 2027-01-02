//! Choices within a host-owned route. An identifier belongs to one decision only.
use super::error::{ModuleBinding, ModuleError};
use crate::provider::Capabilities;
use futures::future::BoxFuture;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CandidateId(pub [u8; 16]);

pub struct ModelCandidate<'a> {
    pub id: CandidateId,
    pub provider_id: &'a str,
    pub model_id: &'a str,
    pub configured_effort: Option<&'a str>,
    pub config_index: usize,
    /// An attempted model that failed resolution can have no known capabilities.
    pub capabilities: Option<&'a Capabilities>,
}

pub struct ModelSelectionInput<'a> {
    pub agent_id: &'a str,
    pub role: &'a str,
    pub depth: u32,
    pub candidates: &'a [ModelCandidate<'a>],
    pub default_id: CandidateId,
    pub requires_image: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModelSelection {
    pub candidate_id: CandidateId,
}

/// Called only when a role has at least two eligible candidates.
pub trait ModelSelector: Send + Sync {
    fn binding(&self) -> Option<&ModuleBinding> {
        None
    }

    fn select<'a>(
        &'a self,
        input: &'a ModelSelectionInput<'_>,
    ) -> BoxFuture<'a, Result<ModelSelection, ModuleError>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FallbackFailure {
    Transport,
    RateLimited,
    Server,
    UnknownModel,
}

pub struct FallbackInput<'a> {
    pub agent_id: &'a str,
    pub role: Option<&'a str>,
    pub depth: u32,
    pub tried: &'a [ModelCandidate<'a>],
    pub available: &'a [ModelCandidate<'a>],
    pub failure: FallbackFailure,
    pub http_status: Option<u16>,
    pub remaining_attempts: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FallbackDecision {
    Stop,
    Select(CandidateId),
}

/// Called only after an eligible pre-stream failure and before the fallback hook.
pub trait FallbackPolicy: Send + Sync {
    fn binding(&self) -> Option<&ModuleBinding> {
        None
    }

    fn select<'a>(
        &'a self,
        input: &'a FallbackInput<'_>,
    ) -> BoxFuture<'a, Result<FallbackDecision, ModuleError>>;
}
