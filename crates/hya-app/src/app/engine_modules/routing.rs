//! Unary routing contracts carry only host-issued candidates and coarse failure data.
use super::{Unary, wire::routing as wire};
use futures::future::BoxFuture;
use hya_engine::modules::{
    CandidateId, FallbackDecision, FallbackFailure, FallbackInput, FallbackPolicy, ModelCandidate,
    ModelSelection, ModelSelectionInput, ModelSelector, ModuleBinding, ModuleError,
};

fn candidates(models: &[ModelCandidate<'_>]) -> Result<Vec<wire::Candidate>, ModuleError> {
    models
        .iter()
        .map(|m| {
            let caps = m.capabilities;
            Ok(wire::Candidate {
                id: m.id.0.to_vec(),
                provider_id: m.provider_id.into(),
                model_id: m.model_id.into(),
                configured_effort: m.configured_effort.map(str::to_owned),
                config_index: u32::try_from(m.config_index)
                    .map_err(|_| ModuleError::Incompatible)?,
                context_tokens: caps.map(|c| c.max_context).filter(|&n| n != 0),
                output_tokens: caps.map(|c| c.max_output).filter(|&n| n != 0),
                image_input: caps.and_then(|c| c.image_input),
                streaming_tool_calls: caps.map(|c| c.streaming_tool_calls),
                reasoning_request: caps.map(|c| c.reasoning_request),
                prompt_caching: caps.map(|c| c.prompt_caching),
                usage_reporting: caps.map(|c| c.usage_reporting),
                price: caps.and_then(|c| c.cost).map(|p| wire::Price {
                    input: p.input,
                    output: p.output,
                    cache_read: p.cache_read,
                    cache_write: p.cache_write,
                }),
            })
        })
        .collect()
}

fn candidate_id(bytes: Vec<u8>) -> Result<CandidateId, ModuleError> {
    bytes
        .try_into()
        .map(CandidateId)
        .map_err(|_| ModuleError::InvalidDecision)
}

impl ModelSelector for Unary {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.binding)
    }
    fn select<'a>(
        &'a self,
        input: &'a ModelSelectionInput<'_>,
    ) -> BoxFuture<'a, Result<ModelSelection, ModuleError>> {
        Box::pin(async move {
            let request = wire::ModelSelectionInput {
                agent_id: input.agent_id.into(),
                role: input.role.into(),
                depth: input.depth,
                candidates: candidates(input.candidates)?,
                default_id: input.default_id.0.to_vec(),
                requires_image: input.requires_image,
            };
            let reply: wire::ModelSelection = self.call(request, None).await?;
            Ok(ModelSelection {
                candidate_id: candidate_id(reply.candidate_id)?,
            })
        })
    }
}

impl FallbackPolicy for Unary {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.binding)
    }
    fn select<'a>(
        &'a self,
        input: &'a FallbackInput<'_>,
    ) -> BoxFuture<'a, Result<FallbackDecision, ModuleError>> {
        use wire::fallback_decision::Decision;
        Box::pin(async move {
            let failure = match input.failure {
                FallbackFailure::Transport => wire::FailureClass::Transport,
                FallbackFailure::RateLimited => wire::FailureClass::RateLimited,
                FallbackFailure::Server => wire::FailureClass::Server,
                FallbackFailure::UnknownModel => wire::FailureClass::UnknownModel,
            };
            let request = wire::FallbackInput {
                agent_id: input.agent_id.into(),
                role: input.role.map(str::to_owned),
                depth: input.depth,
                tried: candidates(input.tried)?,
                available: candidates(input.available)?,
                failure: failure as i32,
                http_status: input.http_status.map(u32::from),
                remaining_attempts: u32::try_from(input.remaining_attempts)
                    .map_err(|_| ModuleError::Incompatible)?,
            };
            let reply: wire::FallbackDecision = self.call(request, None).await?;
            match reply.decision.ok_or(ModuleError::InvalidDecision)? {
                Decision::Stop(_) => Ok(FallbackDecision::Stop),
                Decision::CandidateId(id) => Ok(FallbackDecision::Select(candidate_id(id)?)),
            }
        })
    }
}
