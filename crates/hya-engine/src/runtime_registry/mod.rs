use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use hya_bundle::{BundleCatalog, BundleError, ExportKind, HandoffPolicy, ResourceView};

use crate::agent_catalog::{AgentCatalog, AgentDefinition, AgentOrigin};
use crate::catalog_scope::{CatalogScope, ScopeKey, ScopeOverlay, ScopePin, cache::ScopeCache};
use crate::hooks::HookChain;
use hya_proto::{ConfigGeneration, ModelRef, ToolName, ToolSchema};
use hya_provider::ReasoningEffort;
use hya_tool::{
    DuplicateName, NamedTool, PermissionPlane, ResolvedTool, SkillCatalogEntry, SkillDiscovery,
    SkillPlane, Tool, ToolPermission, ToolRegistry, ToolRegistrySnapshot,
    handle::{
        SchemeBinding, SchemeDispatch, SchemeHandler, SchemeReadTool, SchemeRegistry,
        SchemeWriteTool,
    },
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::watch;

mod bundle_selection;
mod compile;
mod fingerprint;
mod prompt;
mod sources;

pub(crate) use bundle_selection::{BundleSelection, BundleSourceIdentity};
use compile::BindingPlace;
pub use compile::{AgentResourcePolicy, AgentToolPlane, TurnBinding};
pub(crate) use compile::{BoundAgentHook, CompiledResourceView};
pub use sources::{
    BundleCommandTemplate, RuntimeCandidate, RuntimeSource, RuntimeSourceExport, RuntimeSourceId,
    RuntimeSourceKind, RuntimeSourceManifest, RuntimeSourceOwner, RuntimeSourceSkill, SourceSchema,
};

/// Complete user-file model configuration captured by a runtime binding.
///
/// Built-in Agents share the global Hya configuration file, while bundle
/// Agents are partitioned by their owning stable bundle identity. `BTreeMap`
/// keeps the representation and every derived identity deterministic.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AgentModelConfiguration {
    /// Stable built-in Agent id to configured model.
    pub builtin: BTreeMap<String, ModelRef>,
    /// Stable bundle id to Agent id to configured model.
    pub bundles: BTreeMap<String, BTreeMap<String, ModelRef>>,
}

type SkillDiscover = fn(Option<&Path>, &[PathBuf]) -> SkillDiscovery;
type ConfigureTools = Arc<dyn Fn(&ToolRegistry) -> Result<(), RuntimeRefreshError> + Send + Sync>;

type SharedSkillDiscover = Arc<dyn Fn(Option<&Path>, &[PathBuf]) -> SkillDiscovery + Send + Sync>;

type AgentModelPreferenceSnapshot = Arc<BTreeMap<String, ModelRef>>;
type AgentModelConfigurationSnapshot = Arc<AgentModelConfiguration>;
type AgentModelPreferences = watch::Sender<AgentModelPreferenceSnapshot>;
type AgentModelConfigurations = watch::Sender<AgentModelConfigurationSnapshot>;

/// The published bare-name mask table: contested bare name → the canonical
/// name of the winning tool. Derived from the published source claims at
/// publication time and immutable per snapshot.
type SnapshotMasks = Arc<BTreeMap<String, String>>;

/// The published scheme table: registered external URI scheme → the winning
/// source's binding. Mirrors [`SnapshotMasks`]: derived from the published
/// source claims at publication time and immutable per snapshot.
type SnapshotSchemes = Arc<BTreeMap<String, SchemeBinding>>;

#[derive(Default)]
struct NativeTurn {
    rewriters: Vec<Arc<dyn hya_tool::rewrite::Rewriter>>,
    post_write: hya_tool::PostWritePlane,
    uri_plane: hya_tool::handle::UriSchemaPlane,
    uri_schemes: Arc<BTreeMap<String, String>>,
    hooks: Option<Arc<HookChain>>,
    stateful_hooks: Option<Arc<HookChain>>,
}

/// A complete immutable configuration view. Turns retain its `Arc` for their
/// whole lifetime, so publication cannot alter an in-flight lookup.
struct RuntimeSnapshot {
    generation: ConfigGeneration,
    catalog: Arc<AgentCatalog>,
    base_tools: ToolRegistrySnapshot,
    basic_tools: ToolRegistrySnapshot,
    configure_tools: Option<ConfigureTools>,
    source_tools: ToolRegistrySnapshot,
    tools: ToolRegistrySnapshot,
    skills: BTreeMap<PathBuf, Arc<Vec<SkillCatalogEntry>>>,
    sources: BTreeMap<RuntimeSourceId, RuntimeSource>,
    global_plugin_hooks: Option<Arc<HookChain>>,
    masks: SnapshotMasks,
    schemes: SnapshotSchemes,
    native: Arc<NativeTurn>,
}

/// The sole owner and publisher of the effective tool/skill/MCP runtime view.
///
/// Candidate construction is serialized but never holds the active pointer
/// lock. Publication is one `Arc` replacement; bound-turn dispatch reads no
/// registry lock.
///
/// Besides the base snapshot the registry keeps one lazily composed snapshot
/// per published [`ScopeOverlay`] (see [`crate::catalog_scope`]). Base and
/// scope snapshots draw from one registry-wide generation counter, so every
/// published snapshot has a unique, increasing [`ConfigGeneration`].
pub struct RuntimeRegistry {
    /// Serializes every publication and holds the last allocated
    /// registry-wide generation (base and scopes).
    publication: Mutex<ConfigGeneration>,
    binding_revision: AtomicU64,
    active: RwLock<Arc<RuntimeSnapshot>>,
    plugin_hook_generation: AtomicU64,
    /// Published scope overlays and their composed snapshots. Locked only
    /// while `publication` is held.
    scopes: Mutex<HashMap<ScopeKey, ScopeEntry>>,
    pub(crate) scope_cache: Arc<ScopeCache>,
    agent_model_preferences: AgentModelPreferences,
    agent_model_configuration: AgentModelConfigurations,
    /// `agents.<id>.reasoning` from the user's configuration files (stable
    /// Agent id → default effort). Read live per request, not per binding.
    agent_effort_configuration: watch::Sender<Arc<BTreeMap<String, ReasoningEffort>>>,
    /// `--pure`: bind_turn keeps the embedded builtin skills only and never
    /// reads external skill directories.
    pure_skills: bool,
    discover_skills: SharedSkillDiscover,
    builtin_skills: Arc<dyn Fn() -> Vec<SkillCatalogEntry> + Send + Sync>,
    session_sources: Mutex<SessionSourceCache>,
    source_owners: Mutex<Vec<Weak<dyn RuntimeSourceOwner>>>,
    /// Native URI schemes the engine's `read` resolves (scheme → description).
    #[cfg(test)]
    uri_schemes: RwLock<Arc<BTreeMap<String, String>>>,
    /// Tool ids known bundles declare under `resources.tools`, as the host
    /// supplies them (see [`Self::set_known_bundle_tools`]).
    known_bundle_tools: RwLock<Arc<BTreeSet<String>>>,
}

#[derive(Default)]
struct SessionSourceCache {
    entries: HashMap<hya_proto::SessionId, SessionSources>,
    by_scope: HashMap<ScopeKey, BTreeSet<hya_proto::SessionId>>,
}

impl SessionSourceCache {
    fn remove_member(&mut self, scope: ScopeKey, session: hya_proto::SessionId) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) = self.by_scope.entry(scope) {
            entry.get_mut().remove(&session);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }
}

struct SessionSources {
    sources: Vec<RuntimeSource>,
    composed: Option<(ConfigGeneration, ScopeKey, Arc<RuntimeSnapshot>)>,
}

/// One published scope overlay and its composed snapshot.
struct ScopeEntry {
    overlay: Arc<ScopeOverlay>,
    /// When true, this scope carries only non-catalog overlays (such as trust
    /// and permission slots) and inherits the base snapshot's catalog and
    /// bundle sources on every recomposition.
    inherits_base_catalog: bool,
    project_bundle_dirs: Arc<BTreeMap<String, PathBuf>>,
    /// Base generation `snapshot` was composed from; a different active base
    /// generation makes the next scoped bind recompose.
    base_generation: ConfigGeneration,
    snapshot: Option<Arc<RuntimeSnapshot>>,
}

/// Generation-tagged view of all effective sources.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeEffectiveManifest {
    /// Config generation of the active snapshot.
    pub generation: ConfigGeneration,
    /// Sources keyed by id.
    pub sources: BTreeMap<RuntimeSourceId, RuntimeSourceManifest>,
}

/// Generation-tagged view of the published scheme table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeEffectiveSchemes {
    /// Config generation of the active snapshot.
    pub generation: ConfigGeneration,
    /// Registered external URI scheme → the winning source's binding.
    pub schemes: BTreeMap<String, SchemeBinding>,
}

/// Failure publishing a new runtime candidate.
#[derive(Clone, Debug, Error)]
pub enum RuntimeRefreshError {
    /// Tool or alias name collision.
    #[error(transparent)]
    DuplicateTool(#[from] DuplicateName),
    /// One or more contributed source names violate the naming rules; the
    /// report lists every conflict grouped by source so a single publication
    /// attempt surfaces all of them.
    #[error("contributed source names rejected:\n{0}")]
    NamingConflicts(String),
    /// One or more contributed source schema claims are invalid; the report
    /// lists every violation grouped by source so a single publication attempt
    /// surfaces all of them.
    #[error("contributed source schemas rejected:\n{0}")]
    SchemaConflicts(String),
    /// Config generation counter overflowed.
    #[error("configuration generation exhausted")]
    GenerationExhausted,
    /// Candidate failed structural validation.
    #[error("invalid runtime candidate: {0}")]
    InvalidCandidate(String),
    /// A scope overlay did not compose over the base snapshot. The base and
    /// the scope's previous snapshot are unchanged.
    #[error("catalog scope {scope} did not compose: {source}")]
    ScopeCompose {
        /// The scope key, rendered (`global`, `directory:<path>`,
        /// `project:<id>`).
        scope: String,
        /// Why the composed candidate was rejected.
        #[source]
        source: Box<RuntimeRefreshError>,
    },
}

impl RuntimeRegistry {
    /// Install connection-owned MCP exports for a newly created session.
    /// The caller removes them when the client disconnects.
    pub(crate) fn set_session_sources(
        &self,
        session: hya_proto::SessionId,
        sources: Vec<RuntimeSource>,
    ) {
        let mut entries = self
            .session_sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = entries.entries.remove(&session);
        if let Some((_, scope, _)) = old.as_ref().and_then(|entry| entry.composed.as_ref()) {
            entries.remove_member(scope.clone(), session);
        }
        if !sources.is_empty() {
            entries.entries.insert(
                session,
                SessionSources {
                    sources,
                    composed: None,
                },
            );
        }
        self.invalidate_bindings();
        drop(entries);
        drop(old);
    }

    pub(crate) fn bind_session_sources(
        &self,
        session: hya_proto::SessionId,
        mut binding: TurnBinding,
    ) -> Result<TurnBinding, RuntimeRefreshError> {
        let mut entries = self
            .session_sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = entries.entries.get_mut(&session) else {
            return Ok(binding);
        };
        let base = binding.snapshot.generation;
        let scope = binding.scope().key();
        if let Some((generation, cached_scope, snapshot)) = &entry.composed
            && *generation == base
            && *cached_scope == scope
        {
            binding.snapshot = Arc::clone(snapshot);
            return Ok(binding);
        }
        let mut candidate = RuntimeCandidate::from_snapshot(&binding.snapshot);
        candidate.upsert_sources(entry.sources.clone())?;
        self.compose_binding(&mut binding, candidate)?;
        let previous = entry
            .composed
            .replace((base, scope.clone(), Arc::clone(&binding.snapshot)));
        if let Some((_, previous_scope, _)) = &previous
            && *previous_scope != scope
        {
            entries.remove_member(previous_scope.clone(), session);
        }
        entries.by_scope.entry(scope).or_default().insert(session);
        drop(entries);
        drop(previous);
        Ok(binding)
    }

    fn compose_binding(
        &self,
        binding: &mut TurnBinding,
        candidate: RuntimeCandidate,
    ) -> Result<(), RuntimeRefreshError> {
        let generation = allocate_generation(
            &mut self
                .publication
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )?;
        binding.snapshot =
            Arc::new(candidate.into_snapshot(generation, binding.snapshot.base_tools.clone())?);
        Ok(())
    }

    /// Start a registry from a builder tools map and bundle catalog.
    #[must_use]
    pub fn new(tools: ToolRegistry, catalog: Arc<AgentCatalog>) -> Self {
        Self::from_snapshot(tools.snapshot(), catalog)
    }

    /// `--pure` mode: builtin skills only, no external skill directories.
    #[must_use]
    pub fn with_pure_skills(mut self, pure: bool) -> Self {
        self.pure_skills = pure;
        self
    }

    /// Supply discovery for full-mode catalogs and the builtins for pure turns.
    /// The callback receives the workdir (if any) and additional Project roots.
    #[must_use]
    pub fn with_skill_discovery(
        mut self,
        discover: SkillDiscover,
        builtin_skills: fn() -> Vec<SkillCatalogEntry>,
    ) -> Self {
        self.discover_skills = Arc::new(discover);
        self.builtin_skills = Arc::new(builtin_skills);
        self
    }

    /// Supply static bundle-discovered skills merged after native filesystem
    /// skill discovery (and used alone in `--pure` mode).
    #[must_use]
    pub fn with_bundle_skills(mut self, bundle_skills: Vec<SkillCatalogEntry>) -> Self {
        let skills: Arc<[SkillCatalogEntry]> = Arc::from(bundle_skills);
        let for_discover = Arc::clone(&skills);
        self.discover_skills = Arc::new(move |workdir, roots| {
            crate::skill_catalog::discover_with_builtins(workdir, roots, &for_discover)
        });
        self.builtin_skills = Arc::new(move || skills.to_vec());
        self
    }

    /// Discover skills and diagnostics for an unbound catalog listing.
    #[must_use]
    pub fn discover_skills(&self, workdir: Option<&Path>, roots: &[PathBuf]) -> SkillDiscovery {
        (self.discover_skills)(workdir, roots)
    }

    /// Start a registry from a frozen tool snapshot.
    ///
    /// Ensures core `hya-bare` tools (`skill` and `bash`, ADR-0039) are always
    /// registered even when no native tool-family bundles are loaded.
    #[must_use]
    pub fn from_snapshot(tools: ToolRegistrySnapshot, catalog: Arc<AgentCatalog>) -> Self {
        let needs_skill = tools.resolve(crate::kernel::tools::SKILL).is_none();
        let needs_bash = tools.resolve(crate::kernel::tools::BASH).is_none();
        let tools = if needs_skill || needs_bash {
            let builder = ToolRegistry::from_snapshot(&tools);
            if needs_skill {
                crate::kernel::tools::register_standard_tool(
                    &builder,
                    crate::kernel::tools::skill_tool(),
                );
            }
            if needs_bash {
                crate::kernel::tools::register_standard_tool(
                    &builder,
                    crate::kernel::tools::bash_tool(),
                );
            }
            builder.snapshot()
        } else {
            tools
        };
        Self {
            publication: Mutex::new(ConfigGeneration::INITIAL),
            binding_revision: AtomicU64::new(0),
            plugin_hook_generation: AtomicU64::new(ConfigGeneration::INITIAL.get()),
            scopes: Mutex::new(HashMap::new()),
            scope_cache: Arc::default(),
            active: RwLock::new(Arc::new(RuntimeSnapshot {
                generation: ConfigGeneration::INITIAL,
                catalog,
                base_tools: tools.clone(),
                basic_tools: tools.clone(),
                configure_tools: None,
                source_tools: tools.clone(),
                tools,
                skills: BTreeMap::new(),
                sources: BTreeMap::new(),
                global_plugin_hooks: None,
                masks: Arc::new(BTreeMap::new()),
                schemes: Arc::new(BTreeMap::new()),
                native: Arc::default(),
            })),
            agent_model_preferences: watch::Sender::new(Arc::new(BTreeMap::new())),
            agent_model_configuration: watch::Sender::new(Arc::new(
                AgentModelConfiguration::default(),
            )),
            agent_effort_configuration: watch::Sender::new(Arc::new(BTreeMap::new())),
            pure_skills: false,
            discover_skills: Arc::new(|_, _| SkillDiscovery::default()),
            builtin_skills: Arc::new(Vec::new),
            session_sources: Default::default(),
            source_owners: Mutex::new(Vec::new()),
            #[cfg(test)]
            uri_schemes: RwLock::default(),
            known_bundle_tools: RwLock::default(),
        }
    }

    fn remember_source_owners<'a>(&self, sources: impl Iterator<Item = &'a RuntimeSource>) {
        let mut owners = self
            .source_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owners.retain(|owner| owner.strong_count() > 0);
        for source in sources {
            let owner = Arc::downgrade(&source.owner);
            if !owners.iter().any(|known| known.ptr_eq(&owner)) {
                owners.push(owner);
            }
        }
    }

    /// Configure a host tool whose exposure depends on the composed registry.
    ///
    /// # Errors
    /// Returns the configuration error if the tool cannot be registered.
    pub fn with_tool_configuration(
        mut self,
        configure: impl Fn(&ToolRegistry) -> Result<(), RuntimeRefreshError> + Send + Sync + 'static,
    ) -> Result<Self, RuntimeRefreshError> {
        let snapshot = self
            .active
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = Arc::get_mut(snapshot)
            .unwrap_or_else(|| unreachable!("the initial snapshot has one owner"));
        let tools = ToolRegistry::from_snapshot(&snapshot.base_tools);
        configure(&tools)?;
        snapshot.tools = tools.snapshot();
        snapshot.basic_tools = snapshot.tools.clone();
        snapshot.configure_tools = Some(Arc::new(configure));
        Ok(self)
    }

    /// Stop and join current and retired source connections retained by bindings.
    /// Call after composition intake and resident activations have stopped.
    pub async fn shutdown_sources(&self) {
        let owners = self
            .source_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        for owner in owners {
            owner.shutdown().await;
        }
    }

    /// Capture the complete view for one admitted turn. Skill discovery is
    /// performed once before capture; a logically unchanged result is a no-op.
    ///
    /// Same as [`Self::bind_scoped`] with [`CatalogScope::Directory`] of
    /// `workdir`.
    pub fn bind_turn(&self, workdir: &Path) -> Result<TurnBinding, RuntimeRefreshError> {
        self.bind_scoped(&CatalogScope::Directory(workdir.to_path_buf()), workdir)
    }

    /// Capture the view of `scope` for one turn in `workdir`.
    ///
    /// Skills are discovered for `workdir` (user skills only when `workdir`
    /// is empty) and published into the base keyed by `workdir`, as
    /// [`Self::bind_turn`] does. When `scope`'s key has a published
    /// [`ScopeOverlay`], the binding retains that scope's composed snapshot,
    /// recomposed first when the base generation moved since it was built;
    /// otherwise the binding retains the base snapshot.
    ///
    /// # Errors
    ///
    /// [`RuntimeRefreshError::ScopeCompose`] when the overlay no longer
    /// composes over the current base (the scope keeps its previous
    /// snapshot for retained bindings), or a base skill publication error.
    pub fn bind_scoped(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
    ) -> Result<TurnBinding, RuntimeRefreshError> {
        self.bind_for_engine(scope, workdir, false, self.pin_catalog_scope(scope.key()))
    }

    /// [`Self::bind_scoped`] with caller-supplied skill discovery for
    /// `workdir` (for example a multi-root Project discovery). `discover` is
    /// not called in `--pure` mode.
    ///
    /// # Errors
    ///
    /// See [`Self::bind_scoped`].
    pub fn bind_scoped_with_skills(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
        discover: impl FnOnce() -> Vec<SkillCatalogEntry>,
    ) -> Result<TurnBinding, RuntimeRefreshError> {
        self.bind_scoped_inner(
            scope,
            workdir,
            false,
            Some(discover),
            self.pin_catalog_scope(scope.key()),
        )
    }

    pub(crate) fn bind_for_engine(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
        managed: bool,
        pin: Option<ScopePin>,
    ) -> Result<TurnBinding, RuntimeRefreshError> {
        self.bind_scoped_inner(
            scope,
            workdir,
            managed,
            None::<fn() -> Vec<SkillCatalogEntry>>,
            pin,
        )
    }

    pub(crate) fn bind_for_engine_without_skills(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
        managed: bool,
        pin: Option<ScopePin>,
    ) -> Result<TurnBinding, RuntimeRefreshError> {
        self.bind_scoped_inner(scope, workdir, managed, Some(Vec::new), pin)
    }

    fn bind_scoped_inner(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
        managed: bool,
        discover: Option<impl FnOnce() -> Vec<SkillCatalogEntry>>,
        pin: Option<ScopePin>,
    ) -> Result<TurnBinding, RuntimeRefreshError> {
        let supplied = if self.pure_skills {
            Some((self.builtin_skills)())
        } else {
            discover.map(|discover| discover())
        };
        let key = scope.key();
        let (mut last_generation, overlay, discovered) = loop {
            let before = self.scope_overlay(&key);
            if managed
                && scope
                    .roots()
                    .iter()
                    .any(|root| !root.as_os_str().is_empty())
                && before
                    .as_ref()
                    .is_none_or(|overlay| overlay.trusted_skill_roots.is_none())
            {
                return Err(RuntimeRefreshError::InvalidCandidate(format!(
                    "catalog scope {key} has no active authorization overlay"
                )));
            }
            let discovered = supplied.is_none().then(|| {
                let directory = (!workdir.as_os_str().is_empty()).then_some(workdir);
                let (directory, roots) = match before
                    .as_ref()
                    .and_then(|overlay| overlay.trusted_skill_roots.as_deref())
                {
                    Some(roots) => (
                        directory
                            .filter(|dir| {
                                crate::catalog_scope::trusted_workdir(dir, scope.roots(), roots)
                            })
                            .or_else(|| roots.first().map(PathBuf::as_path)),
                        roots,
                    ),
                    None if managed => (None, &[] as &[PathBuf]),
                    None => (directory, scope.project_roots()),
                };
                self.discover_skills(directory, roots).skills
            });
            let generation = self
                .publication
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = self.scope_overlay(&key);
            let before_roots = before
                .as_ref()
                .and_then(|overlay| overlay.trusted_skill_roots.as_deref());
            let current_roots = current
                .as_ref()
                .and_then(|overlay| overlay.trusted_skill_roots.as_deref());
            if before_roots.is_some() && current_roots.is_none() {
                return Err(RuntimeRefreshError::InvalidCandidate(format!(
                    "catalog scope {key} was invalidated during binding"
                )));
            }
            if supplied.is_some() || before_roots == current_roots {
                break (
                    generation,
                    current,
                    supplied.or(discovered).unwrap_or_default(),
                );
            }
        };
        let mut base = self.active();
        let agent_model_preferences = self.agent_model_preferences.borrow().clone();
        let mut agent_model_configuration = self.agent_model_configuration.borrow().clone();
        let mut retired = Vec::new();
        let existing = base
            .skills
            .get(workdir)
            .map_or(&[][..], |skills| skills.as_slice());
        if existing != discovered {
            let mut candidate = RuntimeCandidate::from_snapshot(&base);
            candidate.replace_skills(workdir, discovered);
            base = self.publish_candidate(
                &mut last_generation,
                &base,
                candidate,
                &mut retired,
                || Ok(()),
            )?;
        }

        let mut scopes = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut replaced = None;
        let (snapshot, project_bundle_dirs, bundle_efforts) = match scopes.get_mut(&key) {
            None => (base, Arc::new(BTreeMap::new()), Arc::new(BTreeMap::new())),
            Some(entry) => {
                let snapshot = match &entry.snapshot {
                    Some(snapshot) if entry.base_generation == base.generation => {
                        Arc::clone(snapshot)
                    }
                    _ => {
                        let composed = compose_scope(
                            &mut last_generation,
                            &base,
                            &entry.overlay,
                            entry.inherits_base_catalog,
                            &key,
                        )?;
                        replaced = entry.snapshot.replace(Arc::clone(&composed));
                        entry.base_generation = base.generation;
                        composed
                    }
                };
                agent_model_configuration =
                    overlay_agent_model_configuration(agent_model_configuration, &entry.overlay);
                (
                    snapshot,
                    Arc::clone(&entry.project_bundle_dirs),
                    Arc::new(entry.overlay.bundle_efforts.clone()),
                )
            }
        };
        let binding_revision = self.binding_revision();
        drop(scopes);
        // Source destruction may clean up staged files.
        drop(last_generation);
        drop(retired);
        drop(replaced);
        Ok(TurnBinding {
            snapshot,
            agent_model_preferences,
            agent_model_configuration,
            session_agent_models: Arc::new(BTreeMap::new()),
            place: Arc::new(BindingPlace {
                binding_revision,
                workdir: workdir.to_path_buf(),
                permission: overlay
                    .as_ref()
                    .and_then(|overlay| overlay.permission.clone()),
                trusted_skill_roots: overlay
                    .and_then(|overlay| overlay.trusted_skill_roots.clone())
                    .or_else(|| managed.then(Vec::new)),
                scope: scope.clone(),
                project_bundle_dirs,
                bundle_efforts,
                #[cfg(test)]
                uri_schemes: Arc::clone(
                    &self
                        .uri_schemes
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ),
                known_bundle_tools: Arc::clone(
                    &self
                        .known_bundle_tools
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ),
                resource_selections: Default::default(),
                scope_pin: pin,
            }),
        })
    }

    /// Publish (or replace) the overlay of scope `key` and compose its
    /// snapshot over the current base.
    ///
    /// Always replaces a previous overlay of `key`; compare
    /// [`ScopeOverlay::fingerprint`] through [`Self::scope_overlay`] first
    /// to skip an unchanged rebuild. Existing bindings keep their snapshot.
    ///
    /// # Returns
    ///
    /// The composed scope snapshot's generation (registry-wide unique).
    ///
    /// # Errors
    ///
    /// [`RuntimeRefreshError::ScopeCompose`] when the overlay fails the
    /// publication validation over the base; the base and the scope's
    /// previous overlay and snapshot stay unchanged and no generation is
    /// consumed.
    pub fn publish_scope(
        &self,
        key: ScopeKey,
        overlay: ScopeOverlay,
    ) -> Result<ConfigGeneration, RuntimeRefreshError> {
        self.publish_scope_with_inheritance(key, overlay, false)
    }

    /// Publish (or replace) a scope overlay that inherits the base snapshot's
    /// catalog and bundle sources on every composition instead of pinning the
    /// catalog carried by `overlay`.
    ///
    /// Used for scopes without Project-local bundles (for example untrusted or
    /// non-Project workdirs) so subsequent base catalog updates remain visible
    /// without re-publishing the overlay.
    ///
    /// # Errors
    ///
    /// Same as [`Self::publish_scope`].
    pub fn publish_scope_inheriting_base(
        &self,
        key: ScopeKey,
        overlay: ScopeOverlay,
    ) -> Result<ConfigGeneration, RuntimeRefreshError> {
        self.publish_scope_with_inheritance(key, overlay, true)
    }

    fn publish_scope_with_inheritance(
        &self,
        key: ScopeKey,
        overlay: ScopeOverlay,
        inherits_base_catalog: bool,
    ) -> Result<ConfigGeneration, RuntimeRefreshError> {
        let mut last_generation = self
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let base = self.active();
        let snapshot = compose_scope(
            &mut last_generation,
            &base,
            &overlay,
            inherits_base_catalog,
            &key,
        )?;
        self.remember_source_owners(snapshot.sources.values());
        let generation = snapshot.generation;
        let entry = ScopeEntry {
            project_bundle_dirs: Arc::new(overlay.project_bundle_dirs.clone()),
            overlay: Arc::new(overlay),
            inherits_base_catalog,
            base_generation: base.generation,
            snapshot: Some(snapshot),
        };
        let previous = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, entry);
        self.invalidate_bindings();
        drop(last_generation);
        drop(previous);
        Ok(generation)
    }

    /// Forget the overlay of scope `key`. Later binds of that scope retain
    /// the base; existing bindings keep their snapshot (and its source
    /// owners) until they drop.
    pub fn drop_scope(&self, key: &ScopeKey) {
        drop(self.detach_scope(key));
    }

    pub(crate) fn detach_scope(&self, key: &ScopeKey) -> impl Send + use<> {
        let _publication = self
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
        if removed.is_some() {
            self.invalidate_bindings();
        }
        drop(_publication);
        let mut cache = self
            .session_sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let retired = cache
            .by_scope
            .remove(key)
            .into_iter()
            .flatten()
            .filter_map(|session| cache.entries.get_mut(&session)?.composed.take())
            .collect::<Vec<_>>();
        drop(cache);
        (removed, retired)
    }

    /// The published overlay of scope `key`, if any.
    #[must_use]
    pub fn scope_overlay(&self, key: &ScopeKey) -> Option<Arc<ScopeOverlay>> {
        self.scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .map(|entry| Arc::clone(&entry.overlay))
    }

    /// Keep a scope resident for scoped background work or across refresh and
    /// binding. Global work has no scope overlay to protect.
    #[must_use]
    pub fn pin_catalog_scope(&self, key: ScopeKey) -> Option<ScopePin> {
        if key == ScopeKey::Global {
            return None;
        }
        let admission = self.scope_cache.admit();
        self.scope_cache.pin(key, &admission)
    }

    /// Keys of every published scope overlay, sorted.
    #[must_use]
    pub fn scope_keys(&self) -> Vec<ScopeKey> {
        let mut keys = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        keys.sort();
        keys
    }

    /// Publish a replacement map of remembered Agent model preferences.
    ///
    /// The replacement is held independently from runtime candidates and does
    /// not allocate or consume a runtime configuration generation. Existing
    /// turn bindings retain their captured map; only later bindings observe the
    /// replacement.
    ///
    /// # Arguments
    ///
    /// * `preferences` - Complete stable-Agent-id to exact-model map to retain.
    ///
    /// # Returns
    ///
    /// This method returns `()` because Tokio watch replacement is infallible;
    /// the supplied map is always retained as the next process-local snapshot.
    pub fn publish_agent_model_preferences(&self, preferences: BTreeMap<String, ModelRef>) {
        let _publication = self
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.agent_model_preferences
            .send_replace(Arc::new(preferences));
        self.invalidate_bindings();
    }

    /// Publish a complete immutable user-file Agent model configuration.
    ///
    /// The configuration snapshot is independent from remembered preferences
    /// and runtime generations. Existing bindings retain their captured
    /// configuration; only bindings created afterwards observe this map.
    pub fn publish_agent_model_configuration(&self, configuration: AgentModelConfiguration) {
        let _publication = self
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.agent_model_configuration
            .send_replace(Arc::new(configuration));
        self.invalidate_bindings();
    }

    /// Publish the complete `agents.<id>.reasoning` map. Unlike model
    /// configuration it is read at request time, so it applies to the next
    /// request of every session.
    pub fn publish_agent_effort_configuration(&self, efforts: BTreeMap<String, ReasoningEffort>) {
        self.agent_effort_configuration
            .send_replace(Arc::new(efforts));
    }

    /// The published `agents.<id>.reasoning` map.
    #[must_use]
    pub fn agent_effort_configuration(&self) -> Arc<BTreeMap<String, ReasoningEffort>> {
        Arc::clone(&self.agent_effort_configuration.borrow())
    }

    /// Build and validate a complete candidate, then publish it with one pointer
    /// replacement. Failed candidates do not allocate a generation. `build`
    /// applies prepared in-memory inputs; callers perform discovery/I/O first.
    pub fn refresh(
        &self,
        build: impl FnOnce(&mut RuntimeCandidate) -> Result<(), RuntimeRefreshError>,
    ) -> Result<ConfigGeneration, RuntimeRefreshError> {
        self.refresh_prepared(build, || Ok(()))
    }

    /// Apply prepared process-wide state after validation and immediately before
    /// a new base snapshot becomes visible.
    pub fn refresh_prepared(
        &self,
        build: impl FnOnce(&mut RuntimeCandidate) -> Result<(), RuntimeRefreshError>,
        before_publish: impl FnOnce() -> Result<(), RuntimeRefreshError>,
    ) -> Result<ConfigGeneration, RuntimeRefreshError> {
        let mut last_generation = self
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = self.active();
        let mut candidate = RuntimeCandidate::from_snapshot(&current);
        if !self.pure_skills {
            candidate.discover_skills = Some(Arc::clone(&self.discover_skills));
        }
        if let Err(error) = build(&mut candidate) {
            drop(last_generation);
            return Err(error);
        }
        if candidate.logically_matches(&current) {
            drop(last_generation);
            return Ok(current.generation);
        }
        let mut retired = Vec::new();
        let published = self.publish_candidate(
            &mut last_generation,
            &current,
            candidate,
            &mut retired,
            before_publish,
        )?;
        drop(last_generation);
        drop(retired);
        Ok(published.generation)
    }

    /// Atomically publish a complete agent catalog while preserving the
    /// current tool, skill, and source view.
    pub fn publish_catalog(
        &self,
        catalog: Arc<AgentCatalog>,
    ) -> Result<ConfigGeneration, RuntimeRefreshError> {
        let mut last_generation = self
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = self.active();
        if current.catalog.bundles().bundles() == catalog.bundles().bundles() {
            return Ok(current.generation);
        }
        let generation = allocate_generation(&mut last_generation)?;
        let published = Arc::new(RuntimeSnapshot {
            generation,
            catalog,
            base_tools: current.base_tools.clone(),
            basic_tools: current.basic_tools.clone(),
            configure_tools: current.configure_tools.clone(),
            source_tools: current.source_tools.clone(),
            tools: current.tools.clone(),
            skills: current.skills.clone(),
            sources: current.sources.clone(),
            global_plugin_hooks: current.global_plugin_hooks.clone(),
            masks: Arc::clone(&current.masks),
            schemes: Arc::clone(&current.schemes),
            native: Arc::clone(&current.native),
        });
        *self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = published;
        let retired: Vec<_> = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values_mut()
            .filter_map(|entry| entry.snapshot.take())
            .collect();
        self.invalidate_bindings();
        drop(last_generation);
        drop(retired);
        Ok(generation)
    }

    #[must_use]
    /// Model-facing tool schemas from this snapshot or view.
    pub fn tool_schemas(&self) -> Vec<ToolSchema> {
        self.active().tools.schemas()
    }

    /// Replace the tool ids known bundles declare under `resources.tools`
    /// (every bundle the host knows, enabled or not), for bindings made from
    /// now on. A `resource_view.deny` of `harness:tool/<id>` that no Harness
    /// tool answers is satisfied as is when `<id>` is in this set or declared
    /// by a bundle of the bound catalog.
    pub fn set_known_bundle_tools(&self, tools: BTreeSet<String>) {
        *self
            .known_bundle_tools
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(tools);
    }

    /// Replace the native URI schemes (scheme → model-facing description)
    /// that bindings made from now on see.
    #[cfg(test)]
    pub fn set_uri_schemes(&self, schemes: BTreeMap<String, String>) {
        *self
            .uri_schemes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(schemes);
    }

    /// The API endpoints `bundle_id` serves in the live generation.
    ///
    /// `None` when the bundle is not in the published catalog or declares no
    /// endpoints. The returned handle retains that generation's process.
    #[must_use]
    pub fn bundle_apis(&self, bundle_id: &str) -> Option<crate::bundle_apis::SourceApis> {
        snapshot_bundle_apis(&self.active(), bundle_id)
    }

    /// Every published bundle's declared endpoints, sorted by bundle id.
    #[must_use]
    pub fn published_bundle_apis(&self) -> Vec<crate::bundle_apis::PublishedBundleApis> {
        snapshot_published_bundle_apis(&self.active())
    }

    /// Every published bundle's declared session permission modes, sorted
    /// by bundle id then mode id.
    #[must_use]
    pub fn published_permission_modes(
        &self,
    ) -> Vec<crate::permission_mode::PublishedPermissionMode> {
        let active = self.active();
        published_permission_modes(&active)
    }

    #[must_use]
    /// Generation-tagged source manifests for diagnostics.
    pub fn effective_manifest(&self) -> RuntimeEffectiveManifest {
        let active = self.active();
        RuntimeEffectiveManifest {
            generation: active.generation,
            sources: active
                .sources
                .iter()
                .map(|(id, source)| {
                    (
                        id.clone(),
                        RuntimeSourceManifest {
                            id: id.clone(),
                            declaration_digest: source.declaration_digest,
                            exports: source
                                .exports
                                .iter()
                                .map(|export| export.canonical_name.clone())
                                .chain(
                                    source
                                        .owner
                                        .native_tools()
                                        .into_iter()
                                        .flat_map(ToolRegistrySnapshot::canonical_tools)
                                        .map(|(name, _)| name),
                                )
                                .collect(),
                            skills: source
                                .skills
                                .iter()
                                .map(|skill| skill.stable_id.clone())
                                .collect(),
                            skill_entries: source
                                .skills
                                .iter()
                                .map(|skill| skill.entry.clone())
                                .collect(),
                            resources: source.resources.clone(),
                        },
                    )
                })
                .collect(),
        }
    }

    /// Last publication across the base and every scope, including partial
    /// refreshes whose other sources failed.
    #[must_use]
    pub fn publication_generation(&self) -> ConfigGeneration {
        *self
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Agent catalog of the last base publication.
    #[must_use]
    pub fn base_catalog(&self) -> Arc<AgentCatalog> {
        Arc::clone(&self.active().catalog)
    }

    /// Bundle sources of the last base publication, for composing Project
    /// catalogs without preparing unrelated running sources again.
    #[must_use]
    pub fn published_bundle_sources(&self) -> Vec<RuntimeSource> {
        self.active()
            .sources
            .values()
            .filter(|source| source.id.kind() == RuntimeSourceKind::Bundle)
            .cloned()
            .collect()
    }

    /// Current user-global config plugin hooks. Idle sessions never retain
    /// these dispatchers; a config removal releases them at publication.
    #[must_use]
    pub fn global_plugin_hooks(&self) -> Vec<crate::hooks::HookEntry> {
        self.global_plugin_chain()
            .map_or_else(Vec::new, |hooks| hooks.entries().to_vec())
    }

    pub(crate) fn global_plugin_chain(&self) -> Option<Arc<HookChain>> {
        #[cfg(test)]
        crate::hooks::publish_counts::PLUGIN_LOCKS.with(|n| n.set(n.get() + 1));
        self.active().global_plugin_hooks.clone()
    }

    pub(crate) fn native_hook_chain(&self, stateful_only: bool) -> Option<Arc<HookChain>> {
        let active = self.active();
        if stateful_only {
            active.native.stateful_hooks.clone()
        } else {
            active.native.hooks.clone()
        }
    }

    /// Whether the latest base publication declares a native hook point.
    #[must_use]
    pub fn declares_native_hook(&self, point: &str) -> bool {
        self.active()
            .sources
            .values()
            .flat_map(|source| &source.native_hooks)
            .any(|entry| {
                entry
                    .hook()
                    .declared_points()
                    .iter()
                    .any(|declared| declared == point)
            })
    }

    /// Prepared prompt-template commands in the newest base publication.
    #[must_use]
    pub fn bundle_commands(&self) -> Vec<BundleCommandTemplate> {
        self.active()
            .sources
            .values()
            .flat_map(|source| source.commands.iter().cloned())
            .collect()
    }

    pub(crate) fn push_services(&self) -> Vec<Arc<dyn crate::PushService>> {
        self.active()
            .sources
            .values()
            .flat_map(|source| source.owner.push_services())
            .collect()
    }

    /// The qualified driver names in the newest base publication.
    #[must_use]
    pub fn native_driver_names(&self) -> Vec<(String, String)> {
        self.active()
            .sources
            .values()
            .flat_map(|source| {
                source.owner.drivers().iter().map(|driver| {
                    (
                        source.id.configured_id().to_owned(),
                        driver.name().to_owned(),
                    )
                })
            })
            .collect()
    }

    /// Look up a driver in the newest base publication, retaining its source.
    #[must_use]
    pub fn native_driver(
        &self,
        qualified_name: &str,
    ) -> Option<Arc<dyn hya_tool::host_runtime::NativeDriver>> {
        let (bundle, name) = qualified_name.split_once(':')?;
        let active = self.active();
        let owner = &active.sources.get(&RuntimeSourceId::bundle(bundle))?.owner;
        let driver = Arc::clone(
            owner
                .drivers()
                .iter()
                .find(|driver| driver.name() == name)?,
        );
        Some(Arc::new(BoundDriver {
            driver,
            _owner: Arc::clone(owner),
        }))
    }

    pub(crate) fn plugin_hook_generation(&self) -> u64 {
        self.plugin_hook_generation.load(Ordering::Acquire)
    }

    fn active(&self) -> Arc<RuntimeSnapshot> {
        self.active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    /// Generation-tagged scheme table for diagnostics/UI.
    pub fn effective_schemes(&self) -> RuntimeEffectiveSchemes {
        let active = self.active();
        RuntimeEffectiveSchemes {
            generation: active.generation,
            schemes: active.schemes.as_ref().clone(),
        }
    }

    /// Every claimant of `scheme` in the active snapshot, ordered by ascending
    /// source id with the active provider last. See
    /// [`TurnBinding::scheme_chain`] for the binding-level accessor.
    #[must_use]
    pub fn scheme_chain(&self, scheme: &str) -> Vec<(String, String)> {
        self.active()
            .sources
            .values()
            .filter_map(|source| {
                let claim = source.schemas.iter().find(|claim| claim.scheme == scheme)?;
                Some((source.id.to_string(), claim.canonical_tool.clone()))
            })
            .collect()
    }

    fn publish_candidate(
        &self,
        last_generation: &mut ConfigGeneration,
        current: &RuntimeSnapshot,
        candidate: RuntimeCandidate,
        retired: &mut Vec<Arc<RuntimeSnapshot>>,
        before_publish: impl FnOnce() -> Result<(), RuntimeRefreshError>,
    ) -> Result<Arc<RuntimeSnapshot>, RuntimeRefreshError> {
        let global_plugin_hooks: Vec<_> = candidate
            .sources
            .values()
            .filter(|source| source.id.kind() == RuntimeSourceKind::Plugin)
            .flat_map(|source| source.hooks.iter().cloned())
            .collect();
        let generation = last_generation
            .checked_next()
            .ok_or(RuntimeRefreshError::GenerationExhausted)?;
        let mut published = candidate.into_snapshot(generation, current.base_tools.clone())?;
        published.global_plugin_hooks = (!global_plugin_hooks.is_empty())
            .then(|| Arc::new(HookChain::new(global_plugin_hooks)));
        let published = Arc::new(published);
        {
            let mut active = self
                .active
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            before_publish()?;
            *last_generation = generation;
            *active = Arc::clone(&published);
            self.plugin_hook_generation
                .store(published.generation.get(), Ordering::Release);
        }
        self.remember_source_owners(published.sources.values());
        // Cached compositions must not pin retired global sources. The
        // overlay and live turn bindings survive; the next bind recomposes.
        retired.extend(
            self.scopes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values_mut()
                .filter_map(|entry| entry.snapshot.take()),
        );
        self.invalidate_bindings();
        Ok(published)
    }

    pub(crate) fn binding_revision(&self) -> u64 {
        self.binding_revision.load(Ordering::Acquire)
    }

    pub(crate) fn invalidate_bindings(&self) {
        self.binding_revision.fetch_add(1, Ordering::Release);
    }
}

struct BoundDriver {
    driver: Arc<dyn hya_tool::host_runtime::NativeDriver>,
    _owner: Arc<dyn RuntimeSourceOwner>,
}

#[async_trait::async_trait]
impl hya_tool::host_runtime::NativeDriver for BoundDriver {
    fn name(&self) -> &str {
        self.driver.name()
    }

    async fn run(
        &self,
        runtime: Arc<dyn hya_tool::host_runtime::HostRuntime>,
        request: hya_tool::host_runtime::DriverRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<hya_tool::host_runtime::DriverReport, hya_tool::host_runtime::HostError> {
        self.driver.run(runtime, request, cancel).await
    }
}

/// Allocate the next registry-wide generation. Callers hold the publication
/// lock, which owns `last`.
fn allocate_generation(
    last: &mut ConfigGeneration,
) -> Result<ConfigGeneration, RuntimeRefreshError> {
    let next = last
        .checked_next()
        .ok_or(RuntimeRefreshError::GenerationExhausted)?;
    *last = next;
    Ok(next)
}

/// Compose `overlay` over `base` into a new scope snapshot: the overlay's
/// catalog, its Bundle sources in place of the base's, and its Plugin sources
/// the base does not already publish. Validation is the base publication's;
/// a failure consumes no generation.
fn compose_scope(
    last_generation: &mut ConfigGeneration,
    base: &RuntimeSnapshot,
    overlay: &ScopeOverlay,
    inherits_base_catalog: bool,
    key: &ScopeKey,
) -> Result<Arc<RuntimeSnapshot>, RuntimeRefreshError> {
    let failed = |source: RuntimeRefreshError| RuntimeRefreshError::ScopeCompose {
        scope: key.to_string(),
        source: Box::new(source),
    };
    if let Some(source) = overlay
        .plugin_sources
        .iter()
        .find(|source| source.id.kind() != RuntimeSourceKind::Plugin)
    {
        return Err(failed(RuntimeRefreshError::InvalidCandidate(format!(
            "scope plugin source {} is not a Plugin source",
            source.id
        ))));
    }
    let mut candidate = RuntimeCandidate::from_snapshot(base);
    if !inherits_base_catalog {
        let mut sources = overlay.bundle_sources.clone();
        // An idle Project overlay must not retain an installed stateful instance.
        // Inherit the matching source from the current base when composing a binding.
        for bundle in overlay.catalog.bundles().bundles() {
            let id = RuntimeSourceId::bundle(&bundle.identity().id);
            if sources.iter().all(|source| source.id != id)
                && !overlay.project_bundle_dirs.contains_key(id.configured_id())
                && base.catalog.bundles().bundles().iter().any(|installed| {
                    installed.identity().id == id.configured_id()
                        && installed.digest() == bundle.digest()
                })
                && let Some(source) = base.sources.get(&id).filter(|source| source.is_stateful())
            {
                sources.push(source.clone());
            }
        }
        candidate.replace_catalog(Arc::clone(&overlay.catalog));
        candidate
            .replace_sources_of_kind(RuntimeSourceKind::Bundle, sources)
            .map_err(failed)?;
    }
    let plugins = overlay
        .plugin_sources
        .iter()
        .filter(|source| !base.sources.contains_key(&source.id))
        .cloned()
        .map(|mut source| {
            source.project_plugin = true;
            source
        })
        .collect::<Vec<_>>();
    if !plugins.is_empty() {
        candidate.upsert_sources(plugins).map_err(failed)?;
    }
    let generation = allocate_generation(last_generation).map_err(failed)?;
    Ok(Arc::new(
        candidate
            .into_snapshot(generation, base.base_tools.clone())
            .map_err(failed)?,
    ))
}

/// The base model configuration as seen by one scope: scope bundle ids drop
/// their user-scope leaves (the project bundle shadows that install) and the
/// overlay's own leaves apply.
fn overlay_agent_model_configuration(
    base: AgentModelConfigurationSnapshot,
    overlay: &ScopeOverlay,
) -> AgentModelConfigurationSnapshot {
    let shadows = overlay
        .project_bundle_dirs
        .keys()
        .chain(overlay.bundle_models.keys())
        .any(|bundle_id| base.bundles.contains_key(bundle_id));
    if !shadows && overlay.bundle_models.is_empty() {
        return base;
    }
    let mut configuration = base.as_ref().clone();
    for bundle_id in overlay.project_bundle_dirs.keys() {
        configuration.bundles.remove(bundle_id);
    }
    for (bundle_id, models) in &overlay.bundle_models {
        if models.is_empty() {
            configuration.bundles.remove(bundle_id);
        } else {
            configuration
                .bundles
                .insert(bundle_id.clone(), models.clone());
        }
    }
    Arc::new(configuration)
}

fn snapshot_bundle_apis(
    snapshot: &RuntimeSnapshot,
    bundle_id: &str,
) -> Option<crate::bundle_apis::SourceApis> {
    if !snapshot
        .catalog
        .bundles()
        .bundles()
        .iter()
        .any(|bundle| bundle.identity().id == bundle_id)
    {
        return None;
    }
    snapshot
        .sources
        .get(&RuntimeSourceId::bundle(bundle_id))
        .and_then(|source| source.apis.clone())
}

fn snapshot_published_bundle_apis(
    snapshot: &RuntimeSnapshot,
) -> Vec<crate::bundle_apis::PublishedBundleApis> {
    let mut by_bundle: BTreeMap<String, Vec<crate::bundle_apis::SourceApi>> = BTreeMap::new();
    let active_ids: BTreeSet<&str> = snapshot
        .catalog
        .bundles()
        .bundles()
        .iter()
        .map(|bundle| bundle.identity().id.as_str())
        .collect();
    for (id, source) in &snapshot.sources {
        if id.kind() != RuntimeSourceKind::Bundle || !active_ids.contains(id.configured_id()) {
            continue;
        }
        if let Some(apis) = source.apis.as_ref() {
            by_bundle.insert(id.configured_id().to_string(), apis.apis.clone());
        }
    }
    by_bundle
        .into_iter()
        .map(|(bundle, apis)| crate::bundle_apis::PublishedBundleApis { bundle, apis })
        .collect()
}

fn published_permission_modes(
    snapshot: &RuntimeSnapshot,
) -> Vec<crate::permission_mode::PublishedPermissionMode> {
    snapshot
        .sources
        .iter()
        .filter(|(id, _)| id.kind() == RuntimeSourceKind::Bundle)
        .filter(|(id, _)| {
            snapshot
                .catalog
                .bundles()
                .bundles()
                .iter()
                .any(|bundle| bundle.identity().id == id.configured_id())
        })
        .flat_map(|(id, source)| {
            let bundle = id.configured_id();
            source.permission_modes.iter().map(move |mode| {
                crate::permission_mode::PublishedPermissionMode {
                    id: format!("{bundle}/{}", mode.id),
                    title: mode.title.clone(),
                    description: mode.description.clone(),
                    source: bundle.to_string(),
                }
            })
        })
        .collect()
}
