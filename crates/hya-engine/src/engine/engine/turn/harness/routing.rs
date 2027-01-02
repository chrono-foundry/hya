//! Model eligibility and ordinary failover, before model.fallback takes over.
use super::super::model_selection::{candidate, distinct};
use super::super::routes::{can_advance, check_request, sanitized_provider_error_summary};
use super::EngineHarness;
use crate::core_kernel::CoreError;
use crate::engine::hooks::{ModelFailureClass, NativeModelFallbackInput};
use crate::modules::{FallbackDecision, FallbackFailure, FallbackInput, ModuleError};
use crate::provider::{CompletionRequest, ProviderError, router::BatchEventStream};
use hya_domain::domain::{AgentName, ModelRef};

const MODEL_FALLBACK_MAX_ATTEMPTS: usize = 8;

enum Next {
    Exhausted,
    Stop,
    Model(ModelRef),
}

impl EngineHarness<'_> {
    fn ordinary_chain(&self, target: &ModelRef) -> Vec<ModelRef> {
        let scoped = self.modules.model.is_some() || self.modules.fallback.is_some();
        if let Some(role) = &self.selection.role {
            if role.fallback_chain.contains(target) {
                return role.fallback_chain.clone();
            }
            if scoped {
                return Vec::new();
            }
        }
        if !scoped {
            return self.fallback_candidates(target);
        }
        let chain = self.fallback_candidates(&self.selection.model);
        if chain.contains(target) {
            chain
        } else {
            Vec::new()
        }
    }

    async fn next_model(
        &mut self,
        req: &CompletionRequest,
        chain: &[ModelRef],
        tried: &[ModelRef],
        error: &ProviderError,
    ) -> Result<Next, CoreError> {
        if chain.len() <= tried.len() {
            return Ok(Next::Exhausted);
        }
        let remaining = distinct(chain).filter(|(_, m)| !tried.contains(m));
        let policy = self.tc.modules.fallback.as_deref();
        if policy.is_none() && self.selection.role.is_none() {
            return Ok(remaining
                .map(|(_, m)| Next::Model(m.clone()))
                .next()
                .unwrap_or(Next::Exhausted));
        }
        let router = self.routes.router();
        let mut eligible = remaining.filter_map(|(index, m)| {
            let r = router.route(m)?;
            self.tc.check_offered(m, &req.tools).ok()?;
            check_request(
                &mut self.s.request_tokens,
                req,
                m,
                &r,
                self.selection.requires_image,
            )
            .ok()?;
            Some((index, m, r))
        });
        let Some(first) = eligible.next() else {
            return Ok(Next::Exhausted);
        };
        let Some(policy) = policy else {
            return Ok(Next::Model(first.1.clone()));
        };
        let routes: Vec<_> = std::iter::once(first).chain(eligible).collect();
        let available = routes
            .iter()
            .map(|(i, m, r)| candidate(*i, m, Some(r)))
            .collect::<Vec<_>>();
        let tried: Vec<_> = tried
            .iter()
            .map(|m| {
                let index = chain
                    .iter()
                    .position(|v| m == v)
                    .ok_or_else(|| CoreError::Invalid("attempt outside fallback chain".into()))?;
                Ok(candidate(index, m, self.routes.cached(m)))
            })
            .collect::<Result<_, CoreError>>()?;
        let (failure, http_status) = match error {
            ProviderError::UnknownModel(_) => (FallbackFailure::UnknownModel, None),
            ProviderError::Transport(_) => (FallbackFailure::Transport, None),
            ProviderError::HttpStatus { status: 429, .. } => {
                (FallbackFailure::RateLimited, Some(429))
            }
            ProviderError::HttpStatus { status, .. } => (FallbackFailure::Server, Some(*status)),
            _ => return Ok(Next::Exhausted),
        };
        let input = FallbackInput {
            agent_id: &self.stable_id,
            role: self.selection.role.as_ref().map(|r| r.category.as_str()),
            depth: self.depth,
            tried: &tried,
            available: &available,
            failure,
            http_status,
            remaining_attempts: available.len(),
        };
        let decision = self
            .tc
            .decide(
                "fallback",
                policy.binding(),
                async { policy.select(&input).await },
                || FallbackDecision::Select(available[0].id),
            )
            .await?;
        self.s.used_fallback = true;
        match decision {
            FallbackDecision::Stop => Ok(Next::Stop),
            FallbackDecision::Select(id) => {
                let selected = available.iter().find(|m| m.id == id).ok_or_else(|| {
                    CoreError::Invalid(format!("fallback policy: {}", ModuleError::InvalidDecision))
                })?;
                Ok(Next::Model(chain[selected.config_index].clone()))
            }
        }
    }
    pub(super) async fn open_fallback(
        &mut self,
        req: &mut CompletionRequest,
    ) -> Result<(BatchEventStream, ModelRef), CoreError> {
        if let Some(cm) = self.s.serving_model.clone() {
            let r = self.reasoning_for_candidate(req, &cm, None).await?;
            return Ok((self.stream_model(req, &cm, r).await?, cm));
        }
        let mut failed = req.model.clone();
        let r = self.reasoning_for_candidate(req, &failed, None).await?;
        let mut error = match self.stream_model(req, &failed, r).await {
            Ok(st) => return Ok((st, failed)),
            Err(e) => e,
        };
        let mut tried = vec![failed.clone()];
        if can_advance(&error) {
            let chain = self.ordinary_chain(&failed);
            loop {
                let next = match self.next_model(req, &chain, &tried, &error).await? {
                    Next::Exhausted => break,
                    Next::Stop => return Err(error.into()),
                    Next::Model(m) => m,
                };
                tracing::warn!(from = %failed, to = %next, error = %error, "pre-stream provider failure; advancing cross-model fallback chain");
                tried.push(next.clone());
                let r = self.reasoning_for_candidate(req, &next, None).await?;
                match self.stream_model(req, &next, r).await {
                    Ok(st) => return Ok((st, next)),
                    Err(e) => (failed, error) = (next, e),
                }
                if !can_advance(&error) {
                    break;
                }
            }
        }
        let Some(hooks) = self.engine.active_hook_dispatcher(self.session) else {
            return Err(error.into());
        };
        while tried.len() < MODEL_FALLBACK_MAX_ATTEMPTS {
            let root_session = self.root_session().await;
            let Some(next) = hooks
                .model_fallback(NativeModelFallbackInput {
                    session: self.session,
                    root_session,
                    agent: Some(AgentName::new(self.stable_id.as_str())),
                    message: self.message,
                    model: failed.clone(),
                    error_class: ModelFailureClass::of(&error).as_str().to_string(),
                    error_message: sanitized_provider_error_summary(&error),
                    attempt: u32::try_from(tried.len()).unwrap_or(u32::MAX),
                    tried: tried.clone(),
                })
                .await
            else {
                break;
            };
            let next = if self.guard_reasoning()
                && let Some((base, _)) = next.as_str().rsplit_once('#')
            {
                ModelRef::new(base)
            } else {
                next
            };
            if tried.contains(&next) {
                tracing::warn!(model = %next, "model.fallback chose a model already tried this round; giving up");
                break;
            }
            tracing::warn!(from = %failed, to = %next, %error, "pre-stream provider failure; model.fallback hook chose the next model");
            tried.push(next.clone());
            let r = self.reasoning_for_candidate(req, &next, None).await?;
            match self.stream_model(req, &next, r).await {
                Ok(st) => return Ok((st, next)),
                Err(e) => (failed, error) = (next, e),
            }
        }
        Err(error.into())
    }
}
