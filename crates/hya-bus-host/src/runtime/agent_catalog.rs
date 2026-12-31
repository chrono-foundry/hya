use crate::builtin_agents::{BARE_AGENT_ID, core_agent, core_agent_digest};
use crate::bundle::{AgentRole, BundleCatalog, BundleError as E, ModelPolicy, SPAWN_ANY_AGENT};
use hya_domain::domain::{AgentName, ModelRef};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const ID_DOMAIN: &[u8] = b"hya.core.agent-catalog.semantic-identity/v1";
type R<T> = Result<T, E>;
/// The bundle of an agent and its `can_spawn` list.
type SpawnScope<'a> = (&'a str, &'a [AgentName]);

/// Model assignments declared for the core and each bundle, before runtime binding.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AgentModelConfiguration {
    pub builtin: BTreeMap<String, ModelRef>,
    pub bundles: BTreeMap<String, BTreeMap<String, ModelRef>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentOrigin<'a> {
    Builtin,
    Bundle { bundle_id: &'a str },
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentDefinition<'a> {
    /// The one reference that names just this agent: its `name`, or
    /// `bundle:<bundle>/agent/<name>` if the name means another one.
    pub stable_id: &'a str,
    /// The id in its own bundle. Settings and permission rules use it, so they
    /// apply to every agent of that name.
    pub name: &'a str,
    pub private: bool,
    pub description: Option<&'a str>,
    pub role: AgentRole,
    pub color: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub model_policy: Cow<'a, ModelPolicy>,
    pub workdir: Option<&'a str>,
    pub origin: AgentOrigin<'a>,
}
#[derive(Debug)]
pub struct AgentCatalog {
    bundles: Arc<BundleCatalog>,
}
impl AgentOrigin<'_> {
    pub const fn is_builtin(&self) -> bool {
        matches!(self, Self::Builtin)
    }
    pub const fn bundle_id(&self) -> Option<&str> {
        match self {
            Self::Builtin => None,
            Self::Bundle { bundle_id } => Some(bundle_id),
        }
    }
}
impl AgentDefinition<'_> {
    pub const fn selector_mode(&self) -> &'static str {
        self.role.selector_mode()
    }
}
impl AgentCatalog {
    pub fn new(bundles: Arc<BundleCatalog>) -> R<Self> {
        for b in bundles.bundles() {
            if let Some(a) = b.agents().iter().find(|a| a.id.as_str() == BARE_AGENT_ID) {
                return Err(E::BuiltinAgentIdShadowed {
                    bundle_id: b.identity().id.clone(),
                    agent_id: a.id.as_str().into(),
                });
            }
        }
        Ok(Self { bundles })
    }
    fn declared_default(&self) -> Option<&str> {
        let bs = self.bundles.bundles();
        bs.iter()
            .find_map(|b| b.default_agent())
            .map(AgentName::as_str)
    }
    fn has_core(&self) -> bool {
        self.declared_default().is_none()
    }
    pub fn default_agent_id(&self) -> &str {
        self.declared_default().unwrap_or(BARE_AGENT_ID)
    }
    pub fn bundles(&self) -> &Arc<BundleCatalog> {
        &self.bundles
    }
    /// This catalog, where `owner` gives the bundle that an agent id names.
    pub(crate) fn with_agent_owners<'a>(
        self: Arc<Self>,
        owner: impl Fn(&str) -> Option<&'a str>,
    ) -> Arc<Self> {
        match self.bundles.with_agent_owners(owner) {
            Some(bundles) => Arc::new(Self {
                bundles: Arc::new(bundles),
            }),
            None => self,
        }
    }
    /// The agent of hya itself, unless a bundle declares the default one.
    pub(crate) fn core_agent_id(&self) -> Option<&'static str> {
        self.has_core().then_some(BARE_AGENT_ID)
    }
    pub fn semantic_identity_v1(&self) -> Option<Vec<u8>> {
        let bid = match self.bundles.semantic_identity_v1() {
            Some(id) => id,
            None if self.bundles.bundles().is_empty() => &[],
            None => return None,
        };
        let core: &[u8] = if self.has_core() {
            core_agent_digest()
        } else {
            &[]
        };
        let mut out = Vec::new();
        for s in [ID_DOMAIN, core, bid] {
            out.extend_from_slice(&(s.len() as u64).to_be_bytes());
            out.extend_from_slice(s);
        }
        Some(out)
    }
    pub fn resolve(&self, r: &str) -> Option<AgentDefinition<'_>> {
        let (stable_id, a, origin) = if r == BARE_AGENT_ID && self.has_core() {
            (BARE_AGENT_ID, core_agent(), AgentOrigin::Builtin)
        } else {
            let (bundle_id, a) = self.bundles.resolve_agent_entry(r)?;
            let stable_id = self.bundles.agent_ref(r)?;
            (stable_id, a, AgentOrigin::Bundle { bundle_id })
        };
        Some(AgentDefinition {
            stable_id,
            name: a.id.as_str(),
            private: a.private,
            description: a.description.as_deref(),
            role: a.role,
            color: a.color.as_deref(),
            prompt: a.prompt.as_deref(),
            model_policy: Cow::Borrowed(&a.model_policy),
            workdir: a.workdir.as_deref(),
            origin,
        })
    }
    pub(crate) fn require(&self, r: &str) -> R<AgentDefinition<'_>> {
        self.resolve(r)
            .ok_or_else(|| E::UnknownAgentId { agent_id: r.into() })
    }
    /// Every agent that has its name.
    pub fn all(&self) -> Vec<AgentDefinition<'_>> {
        let agents = self.bundles.bundles().iter().flat_map(|b| b.agents());
        let ids: BTreeSet<_> = self
            .core_agent_id()
            .into_iter()
            .chain(agents.map(|a| a.id.as_str()))
            .collect();
        ids.into_iter().filter_map(|id| self.resolve(id)).collect()
    }
    pub fn selectable(&self) -> Vec<AgentDefinition<'_>> {
        self.all().into_iter().filter(|a| !a.private).collect()
    }
    pub fn resolve_spawn(&self, c: &str, r: &str) -> R<AgentDefinition<'_>> {
        self.resolve_run(c, r, true)
    }
    pub fn resolve_agent_run(&self, c: &str, r: &str) -> R<AgentDefinition<'_>> {
        self.resolve_run(c, r, false)
    }
    pub fn spawnable(&self, c: &str) -> R<Vec<AgentDefinition<'_>>> {
        Ok(match self.spawn_scope(c)? {
            None => self.selectable(),
            Some((bundle, xs)) => xs
                .iter()
                .filter_map(|t| self.listed(bundle, t.as_str()))
                .collect(),
        })
    }
    /// The name under which `c` spawns `target`.
    pub fn spawn_name<'a>(&self, c: &str, target: &AgentDefinition<'a>) -> &'a str {
        let scope = self.spawn_scope(c).ok().flatten();
        let named = self.named_by(scope, target.name);
        match named.filter(|agent| agent.stable_id == target.stable_id) {
            Some(_) => target.name,
            None => target.stable_id,
        }
    }
    /// Whether `c` names `r` in its `can_spawn` list; `["*"]` names no agent.
    pub fn names_in_can_spawn(&self, c: &str, r: &str) -> bool {
        let (Ok(Some(scope)), Some(t)) = (self.spawn_scope(c), self.resolve(r)) else {
            return false;
        };
        self.lists(scope, &t)
    }
    /// The agent that the name `r` means to the agent `c`: `c` itself, one
    /// that it lists in `can_spawn`, or else the one that has the name.
    pub fn resolve_from(&self, c: &str, r: &str) -> Option<AgentDefinition<'_>> {
        let caller = self.resolve(c).filter(|caller| caller.name == r);
        caller.or_else(|| self.named_by(self.spawn_scope(c).ok().flatten(), r))
    }
    fn resolve_run(&self, c: &str, r: &str, deny_priv: bool) -> R<AgentDefinition<'_>> {
        let scope = self.spawn_scope(c)?;
        let t = self
            .named_by(scope, r)
            .ok_or_else(|| E::UnknownAgentId { agent_id: r.into() })?;
        let ok = match scope {
            Some(scope) => self.lists(scope, &t),
            None => !deny_priv || !t.private,
        };
        ok.then_some(t).ok_or_else(|| E::AgentSpawnNotAllowed {
            caller: c.into(),
            agent_id: r.into(),
        })
    }
    fn named_by(&self, scope: Option<SpawnScope<'_>>, r: &str) -> Option<AgentDefinition<'_>> {
        match scope {
            Some((bundle, xs)) if xs.iter().any(|t| t.as_str() == r) => self.listed(bundle, r),
            _ => self.resolve(r),
        }
    }
    fn lists(&self, (bundle, xs): SpawnScope<'_>, t: &AgentDefinition<'_>) -> bool {
        let mut listed = xs.iter().filter_map(|x| self.listed(bundle, x.as_str()));
        listed.any(|x| x.stable_id == t.stable_id)
    }
    /// An entry of a `can_spawn` list means an agent of the same bundle first,
    /// so that no other bundle can take its place.
    fn listed(&self, bundle: &str, id: &str) -> Option<AgentDefinition<'_>> {
        self.resolve(self.bundles.agent_of(bundle, id).unwrap_or(id))
    }
    fn spawn_scope(&self, c: &str) -> R<Option<SpawnScope<'_>>> {
        if c == BARE_AGENT_ID && self.has_core() {
            return Ok(None);
        }
        let (bundle, a) = self
            .bundles
            .resolve_agent_entry(c)
            .ok_or_else(|| E::UnknownAgentId { agent_id: c.into() })?;
        Ok(match a.can_spawn.as_slice() {
            [only] if only.as_str() == SPAWN_ANY_AGENT => None,
            listed => Some((bundle, listed)),
        })
    }
}
