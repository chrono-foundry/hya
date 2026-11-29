use std::collections::HashMap;

use hya_bundle::ModelPolicy;
use hya_proto::ModelRef;
use hya_provider::{ProviderCatalogSnapshot, ReasoningEffort};
use hya_tool::AgentDef;

use crate::agent_catalog::AgentDefinition;
use crate::engine::AgentSpec;
use crate::{SessionEngine, SidecarEnvironment, TurnBinding};

/// The `task` inputs that choose a spawned child's model.
#[derive(Clone, Debug, Default)]
pub struct SpawnModelRequest {
    /// Agent the child runs; empty means the default task agent.
    pub agent: String,
    /// Model the caller named, matched against the provider catalog.
    pub model: Option<String>,
    /// Model category the caller named.
    pub category: Option<String>,
    /// Reasoning effort the caller named; a `#effort` suffix on `model`
    /// applies when this is absent.
    pub effort: Option<String>,
}

/// Why [`resolve_spawn_model`] refused a request.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SpawnModelError {
    /// The catalog or the agent's sidecar could not be resolved.
    #[error("agent runtime unavailable")]
    Unavailable,
    /// The agent is not in the catalog.
    #[error("UNKNOWN_AGENT_ID: `{agent_id}`")]
    UnknownAgentId {
        /// Requested agent id.
        agent_id: String,
    },
    /// The caller's roster does not allow the agent.
    #[error("AGENT_SPAWN_NOT_ALLOWED: `{caller}` cannot spawn `{agent_id}`")]
    AgentSpawnNotAllowed {
        /// Calling agent id.
        caller: String,
        /// Target agent id.
        agent_id: String,
    },
    /// `effort` is not a known label, or the child's model does not advertise it.
    #[error("INVALID_EFFORT: `{effort}` for `{model}`")]
    InvalidEffort {
        /// Requested effort label.
        effort: String,
        /// The child's resolved model.
        model: String,
    },
}

/// The caller's configuration a spawned child's model is resolved under.
pub struct SpawnModelContext<'a> {
    /// Runtime supplying agent specs and the provider catalog.
    pub engine: &'a SessionEngine,
    /// The caller's runtime binding.
    pub binding: &'a TurnBinding,
    /// Process base specification.
    pub base: &'a AgentSpec,
    /// Stable caller identity.
    pub caller: &'a str,
    /// Caller-visible spawn targets.
    pub allowed_agents: &'a [AgentDef],
    /// Configured model categories.
    pub categories: &'a CategoryRegistry,
    /// Whether a model is currently servable.
    pub is_servable: &'a dyn Fn(&ModelRef) -> bool,
    /// Resolver of the child's sidecar, checked before the child exists.
    pub sidecar_environment: &'a dyn SidecarEnvironment,
}

/// Resolve the model (with any `#effort` suffix) of a child the caller may
/// spawn. From lowest to highest precedence: the base model, the agent's
/// remembered preference, its category, its model, the request's category,
/// and the request's model matched against the provider catalog.
///
/// # Errors
/// [`SpawnModelError`] when the caller may not spawn the agent, the agent or
/// its sidecar cannot be resolved, or the effort is not available.
pub fn resolve_spawn_model(
    ctx: &SpawnModelContext<'_>,
    request: SpawnModelRequest,
) -> Result<ModelRef, SpawnModelError> {
    let providers = ctx.engine.provider_snapshot();
    let definition = authorize_spawn_target(ctx, &request.agent)?;
    ctx.sidecar_environment
        .factory_for(ctx.binding, definition.stable_id)
        .map_err(|_| SpawnModelError::Unavailable)?;
    let agent = ctx
        .engine
        .agent_spec_for_binding(ctx.binding, ctx.base, definition.stable_id)
        .map_err(|_| SpawnModelError::Unavailable)?;
    let agent = apply_agent_model_preference(
        agent,
        &definition,
        ctx.binding.agent_model_preference(definition.stable_id),
        ctx.is_servable,
    );
    let request = resolve_request_model(providers.catalog(), request);
    let agent = apply_spawn_model_policy(
        agent,
        &definition,
        &request,
        ctx.categories,
        ctx.is_servable,
    );
    apply_spawn_effort(providers.catalog(), agent.model, request.effort.as_deref())
}

fn authorize_spawn_target<'a>(
    ctx: &SpawnModelContext<'a>,
    requested: &str,
) -> Result<AgentDefinition<'a>, SpawnModelError> {
    let requested = match requested.trim() {
        "" => crate::TASK_AGENT_ID,
        requested => requested,
    };
    let definition =
        ctx.binding
            .resolve_agent(requested)
            .ok_or_else(|| SpawnModelError::UnknownAgentId {
                agent_id: requested.to_string(),
            })?;
    if !ctx
        .allowed_agents
        .iter()
        .any(|allowed| allowed.name == definition.stable_id)
    {
        return Err(SpawnModelError::AgentSpawnNotAllowed {
            caller: ctx.caller.to_string(),
            agent_id: definition.stable_id.to_string(),
        });
    }
    Ok(definition)
}

/// Match the request's model against the live catalog.
///
/// An exact valid id or the first substring match (bare vendor ids
/// excluded) replaces the request; anything else clears it so the
/// definition and preference chain applies. A `#effort` suffix is split off
/// before matching and becomes the request's `effort` unless it named one.
fn resolve_request_model(
    catalog: &ProviderCatalogSnapshot,
    mut request: SpawnModelRequest,
) -> SpawnModelRequest {
    let Some(requested) = request
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        request.model = None;
        return request;
    };
    let model_ids: Vec<String> = catalog
        .models()
        .iter()
        .map(|row| format!("{}/{}", row.provider_id, row.model_id))
        .collect();
    let provider_ids: Vec<String> = catalog
        .providers()
        .iter()
        .map(|state| state.provider_id.clone())
        .collect();
    let (requested, suffix) = match requested.rsplit_once('#') {
        Some((base, effort)) => (base.to_owned(), Some(effort.to_owned())),
        None => (requested, None),
    };
    if request
        .effort
        .as_deref()
        .is_none_or(|effort| effort.trim().is_empty())
    {
        request.effort = suffix.filter(|effort| !effort.trim().is_empty());
    }
    request.model = resolve_dispatch_model(&requested, &model_ids, &provider_ids)
        .map(|model| model.to_string());
    request
}

/// Apply a spawn-time `effort` as the model's `#effort` suffix, the effort
/// resolver's highest layer. An unknown label, or one the model's catalog
/// row does not advertise, is refused (`none` is always allowed).
fn apply_spawn_effort(
    catalog: &ProviderCatalogSnapshot,
    model: ModelRef,
    effort: Option<&str>,
) -> Result<ModelRef, SpawnModelError> {
    let Some(label) = effort.map(str::trim).filter(|label| !label.is_empty()) else {
        return Ok(model);
    };
    let base = model
        .as_str()
        .rsplit_once('#')
        .map_or(model.as_str(), |(base, _)| base)
        .to_owned();
    let invalid = || SpawnModelError::InvalidEffort {
        effort: label.to_owned(),
        model: base.clone(),
    };
    let parsed = ReasoningEffort::parse(label).ok_or_else(invalid)?;
    if parsed != ReasoningEffort::Off {
        let advertised = catalog
            .models()
            .iter()
            .find(|row| {
                base == format!("{}/{}", row.provider_id, row.model_id) || base == row.model_id
            })
            .map(|row| &row.reasoning_variants)
            .filter(|variants| !variants.is_empty());
        if let Some(variants) = advertised
            && !variants
                .iter()
                .any(|variant| ReasoningEffort::parse(variant) == Some(parsed))
        {
            return Err(invalid());
        }
    }
    Ok(ModelRef::new(format!("{base}#{label}")))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Apply the spawn model/category precedence to an already-resolved Agent:
/// from lowest to highest, the current model, the Bundle category, the
/// Bundle model, the request's category, and the request's model. Category
/// resolution keeps first-match servability.
fn apply_spawn_model_policy(
    mut agent: AgentSpec,
    definition: &AgentDefinition<'_>,
    request: &SpawnModelRequest,
    categories: &CategoryRegistry,
    is_servable: &dyn Fn(&ModelRef) -> bool,
) -> AgentSpec {
    let resolve_category = |name: &str| {
        categories
            .resolve_servable(name, is_servable)
            .map(|resolved| resolved.model)
    };
    if let Some(model) = definition
        .model_policy
        .category
        .as_deref()
        .and_then(resolve_category)
    {
        agent.model = model;
    }
    if let Some(model) = definition.model_policy.model.as_deref() {
        agent.model = ModelRef::new(model);
    }
    if let Some(model) = non_empty(request.category.as_deref()).and_then(resolve_category) {
        agent.model = model;
    }
    if let Some(model) = non_empty(request.model.as_deref()) {
        agent.model = ModelRef::new(model);
    }
    agent
}

/// Resolve explicit direct/category Agent policy against the current providers.
///
/// A direct model wins without a servability check. A category uses the
/// registry's ordered servability selection, including its existing
/// first-candidate fallback when no provider is currently available.
///
/// # Arguments
///
/// * `policy` - Agent model policy to resolve.
/// * `categories` - Configured category registry.
/// * `is_servable` - Predicate for current exact-model availability.
///
/// # Returns
///
/// The configured model, or `None` when the policy has no resolvable direct or
/// category route.
#[must_use]
pub fn resolve_configured_agent_model(
    policy: &ModelPolicy,
    categories: &CategoryRegistry,
    is_servable: &dyn Fn(&ModelRef) -> bool,
) -> Option<ModelRef> {
    policy.model.as_deref().map(ModelRef::new).or_else(|| {
        policy
            .category
            .as_deref()
            .and_then(|category| categories.resolve_servable(category, is_servable))
            .map(|resolved| resolved.model)
    })
}

/// Return the eligible remembered model for one Agent without allocating.
///
/// Direct model or category configuration suppresses remembered state. A
/// reasoning-only policy does not. The exact remembered model must still be
/// accepted by `is_servable`.
///
/// # Arguments
///
/// * `definition` - Catalog definition that owns explicit routing policy.
/// * `preference` - Optional model captured for the Agent's stable id.
/// * `is_servable` - Predicate for current exact-model availability.
///
/// # Returns
///
/// The borrowed remembered model only when it is eligible and servable.
#[must_use]
pub fn eligible_agent_model_preference<'a>(
    definition: &AgentDefinition<'_>,
    preference: Option<&'a ModelRef>,
    is_servable: &dyn Fn(&ModelRef) -> bool,
) -> Option<&'a ModelRef> {
    if definition.model_policy.model.is_some() || definition.model_policy.category.is_some() {
        return None;
    }
    preference.filter(|model| is_servable(model))
}

/// Apply a remembered model as the lowest-precedence default for one Agent.
///
/// A remembered model is eligible only when the Agent definition has neither a
/// direct model nor a category policy, and when `is_servable` accepts the exact
/// model reference. A reasoning-only policy does not suppress the preference.
///
/// # Arguments
///
/// * `agent` - Base specification whose model may receive the remembered value.
/// * `definition` - Catalog definition that supplies explicit model policy.
/// * `preference` - Optional remembered model captured for this Agent.
/// * `is_servable` - Predicate for whether the exact model is currently usable.
///
/// # Returns
///
/// The supplied `agent`, with its model replaced only when the remembered value
/// is eligible and servable.
#[must_use]
pub fn apply_agent_model_preference(
    mut agent: AgentSpec,
    definition: &AgentDefinition<'_>,
    preference: Option<&ModelRef>,
    is_servable: &dyn Fn(&ModelRef) -> bool,
) -> AgentSpec {
    if let Some(model) = eligible_agent_model_preference(definition, preference, is_servable) {
        agent.model = model.clone();
    }
    agent
}

/// One logical model category: an ordered list of concrete `provider/model`
/// candidates (`model` = first preference, `fallback` = the rest, tried in
/// order on unavailability), plus optional prompt/token shaping.
#[derive(Clone, Debug)]
pub struct CategoryEntry {
    /// Preferred concrete model.
    pub model: ModelRef,
    /// Ordered failover models after `model`.
    pub fallback: Vec<ModelRef>,
}

impl CategoryEntry {
    /// Build an entry from an ordered candidate list (first = preferred model,
    /// rest = failover chain). Returns `None` when the list is empty, since a
    /// category with no concrete refs cannot resolve to anything servable.
    #[must_use]
    pub fn from_candidates(candidates: &[String]) -> Option<Self> {
        let mut refs = candidates
            .iter()
            .map(|candidate| candidate.trim())
            .filter(|candidate| !candidate.is_empty())
            .map(ModelRef::new);
        let model = refs.next()?;
        Some(Self {
            model,
            fallback: refs.collect(),
        })
    }
}

/// Concrete resolution of a named category for spawn/model selection.
#[derive(Clone, Debug)]
pub struct ResolvedCategory {
    /// Category key from config.
    pub category: String,
    /// Preferred model after resolution.
    pub model: ModelRef,
    /// Full ordered failover chain including preferred.
    pub fallback_chain: Vec<ModelRef>,
}

/// A directory of logical categories → ordered candidate lists. Empty by
/// default; entries come from config (`categories:` in `config.yaml`). There are
/// no built-in placeholder tiers — an unknown category simply fails to resolve
/// and the caller falls back down the precedence chain to the global default.
#[derive(Clone, Debug, Default)]
pub struct CategoryRegistry {
    entries: HashMap<String, CategoryEntry>,
}

impl CategoryRegistry {
    /// Empty registry (no categories resolve).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a registry directly from a set of concrete, config-driven entries.
    #[must_use]
    pub fn from_entries(entries: HashMap<String, CategoryEntry>) -> Self {
        Self { entries }
    }

    /// Return each category's exact ordered model candidates in canonical key
    /// order.
    #[must_use]
    pub fn resolution_candidates(&self) -> Vec<(String, Vec<ModelRef>)> {
        let mut entries = self
            .entries
            .iter()
            .map(|(category, entry)| {
                let mut candidates = Vec::with_capacity(1 + entry.fallback.len());
                candidates.push(entry.model.clone());
                candidates.extend(entry.fallback.iter().cloned());
                (category.clone(), candidates)
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
    }

    /// Resolve a category to its full ordered chain without a servability check
    /// (`model` = the first candidate). Prefer [`Self::resolve_servable`] on the
    /// live spawn path so failover picks the first *configured* provider.
    #[must_use]
    pub fn resolve(&self, category: &str) -> Option<ResolvedCategory> {
        let entry = self.entries.get(category)?;
        let mut fallback_chain = vec![entry.model.clone()];
        fallback_chain.extend(entry.fallback.clone());
        Some(ResolvedCategory {
            category: category.to_string(),
            model: entry.model.clone(),
            fallback_chain,
        })
    }

    /// Resolve a category, selecting the first candidate whose provider is
    /// servable per `is_servable` (ordered preference + failover, decision 8).
    /// When no candidate is servable the first candidate is returned as a
    /// best-effort model so the stream fails with a real provider error rather
    /// than a silent misroute. `fallback_chain` always carries the full order.
    #[must_use]
    pub fn resolve_servable(
        &self,
        category: &str,
        is_servable: impl Fn(&ModelRef) -> bool,
    ) -> Option<ResolvedCategory> {
        let entry = self.entries.get(category)?;
        let mut fallback_chain = vec![entry.model.clone()];
        fallback_chain.extend(entry.fallback.clone());
        let model = fallback_chain
            .iter()
            .find(|candidate| is_servable(candidate))
            .cloned()
            .unwrap_or_else(|| entry.model.clone());
        Some(ResolvedCategory {
            category: category.to_string(),
            model,
            fallback_chain,
        })
    }
}

/// Resolve a dispatch-time model request against the current catalog.
///
/// Selection branches, in order:
///
/// 1. **Exact override** — the request is a full, valid model id
///    (`provider/model`) present in the catalog; it dispatches directly.
/// 2. **Substring fallback** — an invalid request dispatches the first
///    catalog id (stable provider/model sort order) that contains the
///    request as a substring. This branch is disabled when the request is
///    exactly a provider (vendor) id — a bare vendor name never
///    substring-dispatches.
/// 3. **User configuration** — `None` when nothing is requested or neither
///    branch matched; the caller then falls through to the user's
///    configured model chain (definition policy, remembered preference,
///    process default).
///
/// # Arguments
///
/// * `requested` - Raw model request string from the spawning caller.
/// * `model_ids` - Full catalog model ids (`provider/model`) in stable
///   sort order.
/// * `provider_ids` - Known provider (vendor) ids; exact matches disable
///   the substring branch.
///
/// # Returns
///
/// The resolved model, or `None` to defer to the user configuration chain.
#[must_use]
pub fn resolve_dispatch_model(
    requested: &str,
    model_ids: &[String],
    provider_ids: &[String],
) -> Option<ModelRef> {
    let requested = requested.trim();
    if requested.is_empty() {
        return None;
    }
    // Branch 1: exact valid id dispatches directly.
    if model_ids.iter().any(|id| id == requested) {
        return Some(ModelRef::new(requested));
    }
    // Branch 2 is disabled for bare vendor ids.
    if provider_ids.iter().any(|provider| provider == requested) {
        return None;
    }
    // Branch 2: first catalog id containing the request as a substring.
    model_ids
        .iter()
        .find(|id| id.contains(requested))
        .map(|id| ModelRef::new(id.clone()))
}

#[cfg(test)]
mod dispatch_tests {
    use super::resolve_dispatch_model;

    fn catalog() -> (Vec<String>, Vec<String>) {
        (
            vec![
                "anthropic/claude-opus".to_string(),
                "anthropic/claude-sonnet".to_string(),
                "fake/model".to_string(),
                "fake/override-target".to_string(),
                "fake/pref-target".to_string(),
            ],
            vec![
                "anthropic".to_string(),
                "fake".to_string(),
                "openai".to_string(),
            ],
        )
    }

    #[test]
    fn resolve_dispatch_model_matches_exact_and_non_vendor_substrings() {
        let (models, providers) = catalog();
        for (query, expected) in [
            ("fake/pref-target", Some("fake/pref-target")),
            ("target", Some("fake/override-target")),
            ("sonnet", Some("anthropic/claude-sonnet")),
            ("model", Some("fake/model")),
            ("fake", None),
            ("anthropic", None),
            ("deepseek", None),
            ("", None),
            ("   ", None),
            ("nonexistent-xyz", None),
        ] {
            assert_eq!(
                resolve_dispatch_model(query, &models, &providers).map(|m| m.to_string()),
                expected.map(str::to_string),
                "query={query:?}"
            );
        }
    }
}
