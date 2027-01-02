//! Canonical effort labels and an explicit omission arm on the wire.
use super::{Unary, wire::reasoning as wire};
use crate::provider::ReasoningEffort;
use futures::future::BoxFuture;
use hya_engine::modules::{
    ModuleBinding, ModuleError, ReasoningDecision, ReasoningInput, ReasoningPolicy,
    ReasoningSource, ReasoningTarget,
};

impl ReasoningPolicy for Unary {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.binding)
    }

    fn resolve<'a>(
        &'a self,
        input: &'a ReasoningInput<'_>,
    ) -> BoxFuture<'a, Result<ReasoningDecision, ModuleError>> {
        use wire::reasoning_decision::Decision;
        Box::pin(async move {
            let source = match input.source {
                ReasoningSource::NoDefault => wire::Source::NoDefault,
                ReasoningSource::GlobalDefault => wire::Source::GlobalDefault,
                ReasoningSource::ModelDefault => wire::Source::ModelDefault,
                ReasoningSource::AgentDefault => wire::Source::AgentDefault,
                ReasoningSource::InheritedRequest => wire::Source::InheritedRequest,
            };
            let target = match input.target {
                ReasoningTarget::PrimaryAgent => wire::Target::PrimaryAgent,
                ReasoningTarget::ChildAgent => wire::Target::ChildAgent,
            };
            let labels =
                |levels: &[ReasoningEffort]| levels.iter().map(|e| e.as_str().to_owned()).collect();
            let request = wire::ReasoningInput {
                provider_id: input.provider_id.into(),
                model_id: input.model_id.into(),
                agent_id: input.agent_id.into(),
                target: target as i32,
                source: source as i32,
                suggested_effort: input.suggested_effort.map(|e| e.as_str().to_owned()),
                supported: labels(input.supported),
                unknown_support: labels(input.unknown_support),
                refused: labels(input.refused),
                allowed: labels(input.allowed),
                allow_omit: input.allow_omit,
            };
            let reply: wire::ReasoningDecision = self.call(request, None).await?;
            match reply.decision {
                Some(Decision::UseEffort(label)) => input
                    .allowed
                    .iter()
                    .copied()
                    .find(|e| e.as_str() == label)
                    .map(ReasoningDecision::Use)
                    .ok_or(ModuleError::InvalidDecision),
                Some(Decision::Omit(_)) if input.allow_omit => Ok(ReasoningDecision::Omit),
                _ => Err(ModuleError::InvalidDecision),
            }
        })
    }
}
