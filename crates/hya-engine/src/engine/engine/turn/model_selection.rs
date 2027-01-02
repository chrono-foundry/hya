//! Resolve session and agent model choices before starting any provider stream.
use super::super::{AgentSpec, SessionEngine, lineage::session_workdir};
use super::{invocation::TurnContext, routes::ExplicitTurnRoute};
use crate::core_kernel::CoreError;
use crate::engine::{ResolvedCategory, RuntimeGeneration, TurnBinding};
use crate::modules::{
    CandidateId, ModelCandidate, ModelSelection, ModelSelectionInput, ModuleError,
};
use crate::provider::Capabilities;
use crate::provider::router::ResolvedRoute;
use hya_domain::domain::{ModelRef, Projection, SessionId};

/// Where a turn's model was read from, and so whether the session can change it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ModelSource {
    /// The session's override for the agent, stored on the root session.
    SessionAgent,
    /// The session's own model, also when the request names the same one.
    Session,
    /// The request, configuration or a category. Not the session's to change.
    Fixed,
}

/// Keep the complete role even if the selector starts in the middle of it.
pub(super) struct TurnModel {
    pub model: ModelRef,
    pub source: ModelSource,
    pub role: Option<ResolvedCategory>,
    pub requires_image: bool,
    pub protected: bool,
    pub(super) used_selector: bool,
}

impl TurnModel {
    pub(super) fn revoked(&self, tc: &TurnContext) -> bool {
        self.used_selector
            && tc
                .modules
                .model
                .as_ref()
                .and_then(|m| m.binding())
                .is_some_and(|b| b.revoked.is_cancelled())
    }

    fn resolve(
        gen_: &RuntimeGeneration,
        binding: &TurnBinding,
        overlays: bool,
        explicit: Option<&ModelRef>,
        proj: &Projection,
        agent: &AgentSpec,
        requires_image: bool,
    ) -> Self {
        let session = &proj.session;
        let id = session.agent.as_ref().unwrap_or(&agent.name).as_str();
        let plain = |m: &ModelRef, source, protected| Self {
            model: m.clone(),
            source,
            role: None,
            requires_image,
            protected,
            used_selector: false,
        };
        if let Some(m) = explicit {
            // A command turn first stores its model in the session.
            let source = if session.model.as_ref() == Some(m) {
                ModelSource::Session
            } else {
                ModelSource::Fixed
            };
            return plain(m, source, true);
        }
        let eligible = |m: &ModelRef| {
            gen_.provider_router()
                .route(m)
                .is_some_and(|r| accepts_images(&r, requires_image))
        };
        let named = |role: ResolvedCategory| Self {
            model: role.model.clone(),
            source: ModelSource::Fixed,
            role: Some(role),
            requires_image,
            protected: false,
            used_selector: false,
        };
        if overlays {
            if let Some(m) = binding.session_agent_model(id) {
                return plain(m, ModelSource::SessionAgent, true);
            }
            if let Some(agent) = binding.resolve_agent(id) {
                let p = &agent.model_policy;
                if let Some(m) = p.model.as_deref() {
                    return plain(&ModelRef::new(m), ModelSource::Fixed, true);
                }
                if let Some(role) = p
                    .category
                    .as_deref()
                    .and_then(|r| gen_.model_categories().resolve_servable(r, eligible))
                {
                    return named(role);
                }
            }
        }
        if let Some(m) = &session.model {
            if let Some(name) = session.model_role.as_deref() {
                if let Some(defaults) = binding.scope_defaults()
                    && defaults.model_role.as_deref() == Some(name)
                {
                    let first = defaults.models.iter().find(|m| eligible(m)).unwrap_or(m);
                    return named(ResolvedCategory {
                        category: name.into(),
                        model: first.clone(),
                        fallback_chain: defaults.models.clone(),
                    });
                }
                if let Some(role) = gen_.model_categories().resolve_servable(name, eligible) {
                    return named(role);
                }
            }
            return plain(m, ModelSource::Session, false);
        }
        plain(&agent.model, ModelSource::Fixed, false)
    }
}

pub(super) fn accepts_images(route: &ResolvedRoute, required: bool) -> bool {
    !required || route.capabilities().image_input != Some(false)
}

pub(super) fn candidate<'a>(
    index: usize,
    model: &'a ModelRef,
    route: Option<&'a ResolvedRoute>,
) -> ModelCandidate<'a> {
    let m = model.as_str();
    let (base, configured_effort) = m.rsplit_once('#').map_or((m, None), |(m, e)| (m, Some(e)));
    let (provider_id, model_id) = base
        .split_once('/')
        .unwrap_or_else(|| (route.map_or("", ResolvedRoute::provider_id), base));
    ModelCandidate {
        id: CandidateId(*uuid::Uuid::new_v4().as_bytes()),
        provider_id,
        model_id,
        configured_effort,
        config_index: index,
        capabilities: route.map(ResolvedRoute::capabilities),
    }
}

/// Keep the first position of an exact reference, including its effort suffix.
pub(super) fn distinct(chain: &[ModelRef]) -> impl Iterator<Item = (usize, &ModelRef)> {
    let mut seen = std::collections::HashSet::new();
    chain
        .iter()
        .enumerate()
        .filter(move |(_, m)| seen.insert(*m))
}

impl TurnContext {
    pub(super) async fn select_model(
        &self,
        gen_: &RuntimeGeneration,
        explicit: Option<&ModelRef>,
        route: Option<&ExplicitTurnRoute>,
        proj: &Projection,
        requires_image: bool,
    ) -> Result<TurnModel, CoreError> {
        let explicit = match route {
            Some(r) => Some(
                &r.plan()
                    .candidates
                    .get(r.plan().selected_index)
                    .ok_or_else(|| {
                        CoreError::Invalid("explicit route has no selected candidate".into())
                    })?
                    .model,
            ),
            None => explicit,
        };
        let mut selected = TurnModel::resolve(
            gen_,
            &self.binding,
            self.engine.visitor.is_none(),
            explicit,
            proj,
            &self.agent,
            requires_image,
        );
        if route.is_none() && self.child.is_some_and(|c| c.inherited_model) {
            selected.protected = false;
        }
        let (Some(role), Some(selector)) = (&selected.role, &self.modules.model) else {
            return Ok(selected);
        };
        let router = gen_.provider_router();
        let eligible: Vec<_> = distinct(&role.fallback_chain)
            .filter_map(|(index, m)| {
                let r = router.route(m)?;
                accepts_images(&r, requires_image).then_some((index, m, r))
            })
            .collect();
        if eligible.len() < 2 {
            return Ok(selected);
        }
        let candidates = eligible
            .iter()
            .map(|(index, m, r)| candidate(*index, m, Some(r)))
            .collect::<Vec<_>>();
        let input = ModelSelectionInput {
            agent_id: proj
                .session
                .agent
                .as_ref()
                .unwrap_or(&self.agent.name)
                .as_str(),
            role: &role.category,
            depth: self.depth,
            default_id: candidates[0].id,
            candidates: &candidates,
            requires_image,
        };
        let choice = self
            .decide(
                "model",
                selector.binding(),
                async { selector.select(&input).await },
                || ModelSelection {
                    candidate_id: input.default_id,
                },
            )
            .await?;
        let chosen = candidates
            .iter()
            .find(|m| m.id == choice.candidate_id)
            .ok_or_else(|| {
                CoreError::Invalid(format!("model policy: {}", ModuleError::InvalidDecision))
            })?;
        let m = &role.fallback_chain[chosen.config_index];
        if !router
            .route(m)
            .is_some_and(|r| accepts_images(&r, requires_image))
        {
            return Err(CoreError::Invalid(
                "selected model no longer available".into(),
            ));
        }
        selected.model.clone_from(m);
        selected.used_selector = true;
        Ok(selected)
    }
}

impl SessionEngine {
    pub async fn root_turn_model_with_capabilities(
        &self,
        s: SessionId,
        agent: &AgentSpec,
    ) -> Result<(ModelRef, Option<Capabilities>), CoreError> {
        let gen_ = self.generation_for_session(Some(s));
        let router = gen_.provider_router();
        let proj = self.store.read_projection_core(s).await?;
        let binding = match self.active_turn_binding(s) {
            Some(b) => b,
            None => {
                self.bind_session_runtime_with_router(
                    s,
                    &session_workdir(agent, &proj),
                    router.as_ref(),
                )
                .await?
            }
        };
        let selected = TurnModel::resolve(&gen_, &binding, true, None, &proj, agent, true);
        let model = selected.model;
        Ok((model.clone(), router.capabilities(&model)))
    }
}
