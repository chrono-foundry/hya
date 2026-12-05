//! Per-Project extension refresh. Each declaration remembers its last attempt
//! and last published source. Failed edits retain that source independently;
//! only changed inputs or an explicit refresh retry preparation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::bundle::{BuiltinBundleSelection, BundleCatalog, PreparedCatalog};
use crate::core_kernel::CoreError;
use crate::engine::{CatalogScope, RuntimeCatalogRefresh, RuntimeRegistry, ScopeKey, ScopeOverlay};
use crate::tool::{
    Action, PermissionModel, PermissionPlane, permission_batch::saved_selector_scope,
};
use sha2::Digest as _;

use crate::app::config::permissions_file::{path_for_config, runtime_roots_trust};
use crate::app::config::{PermissionsFile, PermissionsStore, compile_effective_policy};

use crate::app::bundle_config::BundleConfigResolver;
use crate::app::installed_bundle_refresh::{
    BaseCatalogs, InstalledBundleRefresh, SourceKey, Unsatisfied, compose, retain_satisfied,
};
use crate::app::project_bundles::{
    bundle_manifests_are_local, contained_bundle_root, directory_digest, directory_source,
    project_roots_digest, root_bundles_dir,
};
use crate::app::project_plugins::{ProjectPluginSettings, ProjectPlugins};

use crate::app::file_changes::{FileChanges, WatchPath};
use futures::future::BoxFuture;

/// Refreshes installed bundles and independently retained Project sources.
pub struct ProjectScopeRefresh {
    installed: Arc<InstalledBundleRefresh>,
    plugins: ProjectPluginSettings,
    permissions: Option<RuntimePermissions>,
    changes: FileChanges,
    watched_scopes: Mutex<HashMap<ScopeKey, Vec<(PathBuf, WatchPath)>>>,
    scopes: std::sync::Mutex<HashMap<ScopeKey, Arc<tokio::sync::Mutex<ProjectSources>>>>,
    config_plugins: Option<ConfigPlugins>,
}

/// Config-file plugins, refreshed at the same bind/explicit-refresh boundary as bundles.
struct ConfigPlugins {
    reconciler: Arc<crate::app::runtime_reconcile::RuntimeReconciler>,
    config_file: PathBuf,
    /// Last config text applied, including failed ones; only edits or explicit refresh retry.
    applied: tokio::sync::Mutex<Option<String>>,
    pure: bool,
}

#[derive(Default)]
struct ProjectSources {
    /// The messages of the sources the last refresh skipped.
    diagnostics: Vec<String>,
    /// Project bundles the last composition left out for a missing prerequisite.
    unsatisfied: Unsatisfied,
    base_revision: u64,
    roots: Vec<PathBuf>,
    skill_roots: Vec<PathBuf>,
    policy: Option<ScopedPermission>,
    attempted: Option<[u8; 32]>,
    bundle_inputs: Option<[u8; 32]>,
    bundle_input_generation: Option<u64>,
    plugins: ProjectPlugins,
    inline: BTreeMap<String, toml::Table>,
    bundles: BTreeMap<PathBuf, BundleRecord>,
}

struct ScopedPermission {
    snapshot: Arc<PermissionsFile>,
    roots: Vec<PathBuf>,
    preset: Option<String>,
    plane: PermissionPlane,
}

pub(crate) struct RuntimePermissions {
    store: Arc<PermissionsStore>,
    preset: Option<String>,
    mode_override: Option<PermissionModel>,
    global: PermissionPlane,
    published: Mutex<Arc<PermissionsFile>>,
    remembered: tokio::sync::Mutex<RememberedSelectors>,
}

#[derive(Default)]
struct RememberedSelectors {
    global_snapshot: Option<Arc<PermissionsFile>>,
    rules: HashMap<String, HashSet<(Action, String, bool)>>,
}

impl RuntimePermissions {
    pub fn new(
        store: Arc<PermissionsStore>,
        preset: Option<String>,
        mode_override: Option<PermissionModel>,
        global: PermissionPlane,
        snapshot: Arc<PermissionsFile>,
    ) -> Self {
        Self {
            store,
            preset,
            mode_override,
            global,
            published: Mutex::new(snapshot),
            remembered: tokio::sync::Mutex::default(),
        }
    }

    pub(crate) fn global(&self) -> &PermissionPlane {
        &self.global
    }

    fn refresh(&self) -> Arc<PermissionsFile> {
        let mut published = self
            .published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(error) = self.store.reload_if_changed() {
            tracing::warn!(%error, "retaining last valid permissions");
        }
        let snapshot = self.store.snapshot();
        if !Arc::ptr_eq(&published, &snapshot) {
            match compile_effective_policy(
                &snapshot,
                self.preset.as_deref(),
                &[],
                self.mode_override,
            ) {
                Ok(policy) => {
                    self.global.replace_policy(policy);
                    *published = snapshot;
                }
                Err(error) => tracing::warn!(%error, "retaining last valid permission policy"),
            }
        }
        published.clone()
    }

    pub(crate) async fn refresh_global(&self) -> anyhow::Result<Arc<PermissionsFile>> {
        let mut remembered = self.remembered.lock().await;
        let snapshot = self.refresh();
        if remembered
            .global_snapshot
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &snapshot))
        {
            self.publish_remembered(&mut remembered, &snapshot, "global", &[])
                .await?;
            remembered.global_snapshot = Some(snapshot.clone());
        }
        Ok(snapshot)
    }

    async fn publish_remembered(
        &self,
        installed: &mut RememberedSelectors,
        snapshot: &PermissionsFile,
        project: &str,
        roots: &[PathBuf],
    ) -> anyhow::Result<()> {
        let next = snapshot
            .remembered(roots)?
            .into_iter()
            .map(|rule| {
                let (pattern, normalized) = rule.selector()?;
                Ok((rule.action.clone(), pattern.to_owned(), normalized))
            })
            .collect::<anyhow::Result<HashSet<_>>>()?;
        let previous = installed.rules.remove(project).unwrap_or_default();
        for (action, pattern, normalized) in previous.difference(&next) {
            self.global
                .revoke_scoped(
                    &saved_selector_scope(project, *normalized),
                    action.clone(),
                    pattern,
                )
                .await;
        }
        for (action, pattern, normalized) in next.difference(&previous) {
            self.global
                .grant_scoped(
                    saved_selector_scope(project, *normalized),
                    action.clone(),
                    pattern,
                )
                .await;
        }
        if !next.is_empty() {
            installed.rules.insert(project.to_owned(), next);
        }
        Ok(())
    }

    async fn update_scope(
        &self,
        key: &ScopeKey,
        slot: &mut Option<ScopedPermission>,
        snapshot: Arc<PermissionsFile>,
        roots: &[PathBuf],
        preset: Option<String>,
    ) -> anyhow::Result<()> {
        if let Some(active) = slot
            && Arc::ptr_eq(&active.snapshot, &snapshot)
            && active.preset == preset
            && active.roots == roots
        {
            return Ok(());
        }
        let policy =
            compile_effective_policy(&snapshot, preset.as_deref(), roots, self.mode_override)?;
        if let ScopeKey::Project(project) = key {
            let mut remembered = self.remembered.lock().await;
            self.publish_remembered(&mut remembered, &snapshot, &project.to_string(), roots)
                .await?;
        }
        let plane = match slot {
            Some(active) => {
                active.plane.replace_policy(policy);
                active.plane.clone()
            }
            None => self.global.with_policy(policy),
        };
        *slot = Some(ScopedPermission {
            snapshot,
            roots: roots.to_vec(),
            preset,
            plane,
        });
        Ok(())
    }
}

struct BundleRecord {
    enabled: Option<bool>,
    attempted: Option<[u8; 32]>,
    published: Option<PublishedBundle>,
    error: Option<String>,
}

struct PublishedBundle {
    enabled: bool,
    catalog: PreparedCatalog,
    sources: BTreeMap<SourceKey, crate::app::bundle_runtime::CachedBundleSource>,
}

impl ProjectScopeRefresh {
    /// Compose Project sources on top of the installed base catalog.
    #[must_use]
    pub fn new(installed: Arc<InstalledBundleRefresh>) -> Self {
        Self {
            installed,
            plugins: ProjectPluginSettings::default(),
            permissions: None,
            changes: FileChanges::new(),
            watched_scopes: Mutex::new(HashMap::new()),
            scopes: std::sync::Mutex::new(HashMap::new()),
            config_plugins: None,
        }
    }

    pub(crate) fn with_config_plugins(
        mut self,
        reconciler: Arc<crate::app::runtime_reconcile::RuntimeReconciler>,
        pure: bool,
    ) -> Result<Self, CoreError> {
        let config_file = self.installed.config_file().to_path_buf();
        let applied = read_plugin_config(&config_file)?;
        self.config_plugins = Some(ConfigPlugins {
            reconciler,
            config_file,
            applied: tokio::sync::Mutex::new(applied),
            pure,
        });
        Ok(self)
    }

    async fn refresh_global(
        &self,
        runtime: &RuntimeRegistry,
        explicit: bool,
    ) -> Result<bool, CoreError> {
        let installed = async {
            if explicit {
                self.installed.refresh_explicit(runtime).await
            } else {
                self.installed.refresh_watched(runtime).await
            }
        };
        let Some(config) = &self.config_plugins else {
            return installed.await;
        };
        if config.pure {
            return Ok(false);
        }
        let before = runtime.effective_manifest().generation;
        let catalogs = installed.await;
        let plugins = Self::refresh_config_plugins(config, explicit).await;
        catalogs?;
        plugins?;
        Ok(runtime.effective_manifest().generation != before)
    }

    async fn refresh_config_plugins(
        config: &ConfigPlugins,
        explicit: bool,
    ) -> Result<(), CoreError> {
        let mut applied = config.applied.lock().await;
        let loaded = match read_plugin_config(&config.config_file) {
            Ok(next) if !explicit && *applied == next => return Ok(()),
            Ok(next) => {
                *applied = next.clone();
                next.as_deref()
                    .map_or_else(|| Ok(Vec::new()), crate::app::config::parse_plugin_config)
                    .map_err(plugin_config_error)
            }
            Err(error) => Err(error),
        };
        let (specs, config_error) = match loaded {
            Ok(specs) => (Some(specs), None),
            Err(error) if explicit => (None, Some(error)),
            Err(error) => return Err(error),
        };
        let invalid = |error: crate::app::runtime_reconcile::ReconcileError| {
            CoreError::Invalid(error.to_string())
        };
        let plan = config
            .reconciler
            .replace_plugins(specs, explicit)
            .map_err(invalid)?;
        let result = config
            .reconciler
            .reconcile_plan(plan, tokio_util::sync::CancellationToken::new())
            .await;
        if let Some(error) = config_error {
            return Err(error);
        }
        result.map(drop).map_err(invalid)
    }

    /// Configure which project plugin declarations can load.
    #[must_use]
    pub(crate) fn with_project_plugins(mut self, settings: ProjectPluginSettings) -> Self {
        self.plugins = settings;
        self
    }

    pub(crate) fn with_permissions(mut self, permissions: Option<RuntimePermissions>) -> Self {
        self.permissions = permissions;
        self
    }

    pub(crate) fn permissions_snapshot(&self) -> anyhow::Result<Arc<PermissionsFile>> {
        match &self.permissions {
            Some(permissions) => Ok(permissions.refresh()),
            None => Ok(
                PermissionsStore::open(path_for_config(self.installed.config_file())?)?.snapshot(),
            ),
        }
    }

    pub(crate) fn validate_scope_trust(
        &self,
        workdir: &Path,
        roots: &[PathBuf],
    ) -> Result<(), CoreError> {
        if workdir.as_os_str().is_empty() && roots.is_empty() {
            return Ok(());
        }
        let snapshot = self.permissions_snapshot().map_err(invalid_permissions)?;
        for path in std::iter::once(workdir).chain(roots.iter().map(PathBuf::as_path)) {
            if !path.as_os_str().is_empty()
                && crate::app::config::permissions_file::path_is_blocked(&snapshot, path)
                    .map_err(invalid_permissions)?
            {
                return Err(CoreError::Invalid(format!(
                    "project trust is set to none in permissions.toml for directory {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub(crate) async fn refresh_permission_slots(&self) -> anyhow::Result<()> {
        let Some(permissions) = &self.permissions else {
            return Ok(());
        };
        permissions.refresh_global().await?;
        let scopes: Vec<_> = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(key, state)| (key.clone(), state.clone()))
            .collect();
        for (key, scope) in scopes {
            let mut sources = scope.lock().await;
            let Some(slot) = &sources.policy else {
                continue;
            };
            let roots = slot.roots.clone();
            let preset = slot.preset.clone();
            let snapshot = permissions
                .published
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            permissions
                .update_scope(&key, &mut sources.policy, snapshot, &roots, preset)
                .await?;
        }
        Ok(())
    }

    /// The process-wide installed-bundle refresh.
    #[must_use]
    pub(crate) fn installed(&self) -> &Arc<InstalledBundleRefresh> {
        &self.installed
    }

    fn scope_state(&self, key: &ScopeKey) -> Arc<tokio::sync::Mutex<ProjectSources>> {
        self.scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key.clone())
            .or_default()
            .clone()
    }

    fn collect(&self, runtime: &RuntimeRegistry) {
        let live = runtime.scope_keys();
        self.installed.source_cache().collect(&live);
        self.scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|key, state| live.contains(key) || Arc::strong_count(state) > 1);
    }

    async fn refresh_project(
        &self,
        runtime: &RuntimeRegistry,
        key: ScopeKey,
        all_roots: &[PathBuf],
        explicit: bool,
    ) -> Result<bool, CoreError> {
        let state = self.scope_state(&key);
        #[cfg(test)]
        let bench_wait = crate::app::read_in_code_tests::begin_wait();
        let mut guard = state.lock().await;
        #[cfg(test)]
        let _bench_hold = crate::app::read_in_code_tests::acquired(bench_wait, 2);
        // Split field borrows: the composed catalogs borrow `state.bundles`.
        let state = &mut *guard;
        let snapshot = match &self.permissions {
            Some(permissions) => permissions.refresh_global().await,
            None => self.permissions_snapshot(),
        }
        .map_err(invalid_permissions)?;
        let trust = runtime_roots_trust(&snapshot, all_roots);
        if trust.has_blocked {
            if let Some(permissions) = &self.permissions
                && let Some(active) = &state.policy
            {
                let preset = active.preset.clone();
                permissions
                    .update_scope(&key, &mut state.policy, snapshot, all_roots, preset)
                    .await
                    .map_err(invalid_permissions)?;
            }
            runtime.drop_scope(&key);
            *state = ProjectSources::default();
            return Err(CoreError::Invalid(
                "project trust is set to none in permissions.toml; run `hya trust <path> limited|all` to allow opening"
                    .into(),
            ));
        }
        let skill_roots = trust.trusted_all_roots;
        let previous_overlay = runtime.scope_overlay(&key);
        if state
            .skill_roots
            .iter()
            .any(|root| !skill_roots.contains(root))
        {
            runtime.drop_scope(&key);
        }
        let roots = if matches!(key, ScopeKey::Project(_)) {
            skill_roots.as_slice()
        } else {
            &[]
        };
        let base_error = if !roots.is_empty() && self.installed.base_catalogs().revision == 0 {
            self.installed.refresh_if_changed(runtime).await.err()
        } else {
            None
        };
        let base = self.installed.base_catalogs();
        let base_error = match (base.revision, base_error) {
            (0, Some(error)) if !roots.is_empty() => return Err(error),
            (_, error) => error,
        };
        let bundles_enabled = !self.installed.builtin_selection().is_bare();
        let input_generation = self.changes.generation();
        let scan_bundles = explicit
            || state.bundle_inputs.is_none()
            || state.roots != roots
            || input_generation.is_none()
            || state.bundle_input_generation != input_generation;
        let cached_bundles = if !bundles_enabled {
            Some([0; 32])
        } else if scan_bundles {
            None
        } else {
            state.bundle_inputs
        };
        let inputs = if roots.is_empty() {
            let mut hasher = sha2::Sha256::new();
            hasher.update(base.revision.to_le_bytes());
            ScopeInputs {
                fingerprint: hasher.finalize().into(),
                bundle_inputs: [0; 32],
                permission_preset: self
                    .permissions
                    .as_ref()
                    .and_then(|permissions| permissions.preset.clone()),
                plugins: BTreeMap::new(),
                inline: BTreeMap::new(),
            }
        } else {
            ScopeInputs::scan(
                &base,
                roots.to_vec(),
                self.plugins.enabled(),
                self.installed.config_file().to_path_buf(),
                cached_bundles,
                snapshot.clone(),
            )
            .await?
        };
        if let Some(permissions) = &self.permissions {
            permissions
                .update_scope(
                    &key,
                    &mut state.policy,
                    snapshot,
                    all_roots,
                    inputs.permission_preset,
                )
                .await
                .map_err(invalid_permissions)?;
        }
        let skill_roots_changed = state.skill_roots != skill_roots;
        state.bundle_inputs = Some(inputs.bundle_inputs);
        state.bundle_input_generation = input_generation;
        if !explicit
            && !skill_roots_changed
            && state.attempted == Some(inputs.fingerprint)
            && runtime.scope_overlay(&key).is_some()
        {
            return Ok(false);
        }
        let fingerprint_changed = state.attempted != Some(inputs.fingerprint);
        state.attempted = Some(inputs.fingerprint);
        let bundle_config_changed = state.inline != inputs.inline;
        state.inline = inputs.inline;
        let mut changed = skill_roots_changed
            || runtime.scope_overlay(&key).is_none()
            || state.base_revision != base.revision
            || state.roots != roots
            || (roots.is_empty() && fingerprint_changed);
        let retained_plugins =
            previous_overlay.map_or_else(Vec::new, |overlay| overlay.plugin_sources.clone());
        let (plugin_sources, plugin_errors, plugins_changed) =
            crate::plugin::child_io::io_tasks::scope(
                self.installed.io_tasks(),
                state.plugins.refresh(
                    roots,
                    &self.plugins,
                    inputs.plugins,
                    &retained_plugins,
                    explicit,
                ),
            )
            .await;
        let mut errors = plugin_errors
            .into_iter()
            .map(|error| (key.to_string(), error))
            .collect::<Vec<_>>();
        // The installed base failures are reported with this scope's errors
        // but kept out of its diagnostics: the installed base reports its own.
        let base_start = errors.len();
        if let Some(error) = base_error {
            match error {
                CoreError::BundleRefresh(failures) => errors.extend(failures),
                CoreError::BundleRuntime { bundle_id, source } => {
                    errors.push((bundle_id, source.to_string()))
                }
                other => errors.push((key.to_string(), other.to_string())),
            }
        }
        let base_end = errors.len();
        changed |= plugins_changed;
        let dirs = if !bundles_enabled {
            Vec::new()
        } else if scan_bundles {
            project_bundle_dirs(roots, &state.bundles, &mut errors)
        } else {
            roots
                .iter()
                .flat_map(|root| {
                    let directory = root_bundles_dir(root);
                    state
                        .bundles
                        .keys()
                        .filter(move |dir| dir.starts_with(&directory))
                        .cloned()
                })
                .collect()
        };
        let present = dirs.iter().cloned().collect::<BTreeSet<_>>();
        state.bundles.retain(|dir, record| {
            let keep = present.contains(dir);
            changed |= !keep && record.published.is_some();
            keep
        });
        let mut ids = BTreeSet::new();
        let mut namespaces = BTreeSet::new();
        for dir in &dirs {
            let record = state.bundles.entry(dir.clone()).or_insert(BundleRecord {
                enabled: None,
                attempted: None,
                published: None,
                error: None,
            });
            let identity = if scan_bundles && bundle_manifests_are_local(dir) {
                crate::bundle::prepare::read_bundle_identity(dir).ok()
            } else {
                record.published.as_ref().map(|published| {
                    let bundle = &published.catalog.bundles()[0];
                    (bundle.identity().id.clone(), bundle.namespace().to_string())
                })
            };
            let declared = identity
                .as_ref()
                .map(|(id, namespace)| (id.as_str(), namespace.as_str()));
            let retained = record.published.as_ref().map(|published| {
                let bundle = &published.catalog.bundles()[0];
                (bundle.identity().id.as_str(), bundle.namespace())
            });
            let source_id = declared
                .or(retained)
                .map_or_else(|| dir.display().to_string(), |(id, _)| id.to_string());
            if let Some((id, namespace)) = declared.or(retained)
                && !claim_bundle(id, namespace, &base.disabled, &mut ids, &mut namespaces)
            {
                changed |= record.published.take().is_some();
                record.attempted = None;
                record.enabled = None;
                record.error = None;
                continue;
            }
            let enabled = record.published.as_ref().map(|published| {
                !base
                    .disabled
                    .contains(&published.catalog.bundles()[0].identity().id)
            });
            let enabled_changed = record.enabled != enabled;
            record.enabled = enabled;
            if enabled == Some(false)
                && let Some(published) = &mut record.published
                && published.enabled
            {
                published.enabled = false;
                published.sources.clear();
                changed = true;
            }
            let digest = scan_bundles.then(|| bundle_input_digest(dir));
            let attempted = match &digest {
                Some(digest) => digest.as_ref().ok().copied(),
                None => record.attempted,
            };
            if bundle_config_changed
                || enabled_changed
                || (scan_bundles && (record.attempted != attempted || record.attempted.is_none()))
                || (explicit && record.error.is_some())
            {
                record.attempted = attempted;
                let prepared = match digest {
                    Some(Err(error)) => Err(error),
                    _ => {
                        self.prepare_bundle(dir, &base.disabled, &state.inline)
                            .await
                    }
                };
                match prepared {
                    Ok(bundle) => {
                        record.enabled = Some(bundle.enabled);
                        changed = true;
                        record.published = Some(bundle);
                        record.error = None;
                    }
                    Err(error) => {
                        record.error = Some(error.to_string());
                    }
                }
            }
            if let Some(error) = &record.error
                && !base.disabled.contains(&source_id)
            {
                errors.push((
                    source_id,
                    format!("project bundle {}: {error}", dir.display()),
                ));
            }
            if let Some(published) = &record.published
                && published.enabled
            {
                let bundle = &published.catalog.bundles()[0];
                ids.insert(bundle.identity().id.clone());
                namespaces.insert(bundle.namespace().to_string());
            }
        }
        if !changed {
            errors.extend(state.unsatisfied.iter().cloned());
        }
        state.diagnostics = errors[..base_start]
            .iter()
            .chain(&errors[base_end..])
            .map(|(_, message)| message.clone())
            .collect();
        if !changed {
            return if errors.is_empty() {
                Ok(false)
            } else {
                Err(CoreError::BundleRefresh(errors))
            };
        }
        let has_project_bundles = !roots.is_empty()
            && dirs.iter().any(|dir| {
                state.bundles[dir]
                    .published
                    .as_ref()
                    .is_some_and(|bundle| bundle.enabled)
            });
        let (catalog, bundle_sources, project_bundle_dirs, sources) = if !has_project_bundles {
            state.unsatisfied.clear();
            (
                runtime.base_catalog(),
                Vec::new(),
                BTreeMap::new(),
                BTreeMap::new(),
            )
        } else {
            // Select catalogs using the same first-root/id/namespace precedence as
            // project loading, then installed bundles.
            let (bundles, project_catalogs, unsatisfied) = compose_scope_catalog(
                dirs.iter().filter_map(|dir| {
                    state.bundles[dir]
                        .published
                        .as_ref()
                        .filter(|bundle| bundle.enabled)
                        .map(|bundle| &bundle.catalog)
                }),
                base.installed.iter().map(Arc::as_ref),
                &base.disabled,
                self.installed.builtin_selection(),
            )?;
            state
                .diagnostics
                .extend(unsatisfied.iter().map(|(_, message)| message.clone()));
            errors.extend(unsatisfied.iter().cloned());
            state.unsatisfied = unsatisfied;
            let ids = bundles
                .bundles()
                .iter()
                .map(|bundle| bundle.identity().id.clone())
                .collect::<BTreeSet<_>>();
            let mut project_bundle_dirs = BTreeMap::new();
            let mut sources = BTreeMap::new();
            for dir in &dirs {
                let Some(published) = state.bundles[dir].published.as_ref() else {
                    continue;
                };
                let bundle = &published.catalog.bundles()[0];
                let id = &bundle.identity().id;
                // Failed edits can retain colliding old identities. Match the
                // selected source itself when carrying its runtime metadata.
                if !project_catalogs
                    .iter()
                    .any(|catalog| std::ptr::eq(*catalog, &published.catalog))
                {
                    continue;
                }
                project_bundle_dirs.insert(id.clone(), dir.clone());
                sources.extend(published.sources.clone());
            }
            let mut bundle_sources = sources
                .values()
                .map(|cached| cached.source.clone())
                .collect::<Vec<_>>();
            bundle_sources.extend(runtime.published_bundle_sources().into_iter().filter(
                |source| {
                    !source.is_stateful()
                        && ids.contains(source.id().configured_id())
                        && !project_bundle_dirs.contains_key(source.id().configured_id())
                },
            ));
            let catalog = Arc::new(
                crate::engine::AgentCatalog::new(Arc::new(bundles)).map_err(CoreError::bundle)?,
            );
            (catalog, bundle_sources, project_bundle_dirs, sources)
        };
        let overlay = ScopeOverlay {
            catalog,
            bundle_sources,
            plugin_sources,
            bundle_models: BTreeMap::new(),
            bundle_efforts: BTreeMap::new(),
            project_bundle_dirs,
            fingerprint: inputs.fingerprint,
            trusted_skill_roots: Some(skill_roots.clone()),
            permission: state.policy.as_ref().map(|policy| policy.plane.clone()),
        };
        if !has_project_bundles {
            runtime.publish_scope_inheriting_base(key.clone(), overlay)
        } else {
            runtime.publish_scope(key.clone(), overlay)
        }
        .map_err(CoreError::runtime_refresh)?;
        self.installed
            .source_cache()
            .commit_scope(key, sources, &runtime.scope_keys());
        state.base_revision = base.revision;
        state.roots = roots.to_vec();
        state.skill_roots = skill_roots;
        if errors.is_empty() {
            Ok(true)
        } else {
            Err(CoreError::BundleRefresh(errors))
        }
    }

    async fn refresh_catalog_scope(
        &self,
        runtime: &RuntimeRegistry,
        scope: &CatalogScope,
        explicit: bool,
    ) -> Result<bool, CoreError> {
        self.collect(runtime);
        if scope.roots().iter().all(|root| root.as_os_str().is_empty()) {
            if let Some(permissions) = &self.permissions {
                permissions
                    .refresh_global()
                    .await
                    .map_err(invalid_permissions)?;
            }
            return Ok(false);
        }
        let key = scope.key();
        match self
            .refresh_project(runtime, key.clone(), scope.roots(), explicit)
            .await
        {
            Err(error) if runtime.scope_overlay(&key).is_none() => {
                if matches!(error, CoreError::Invalid(_)) {
                    return Err(error);
                }
                Err(CoreError::Invalid(format!(
                    "cannot bind catalog scope {key}: {error}"
                )))
            }
            result => result,
        }
    }

    async fn prepare_bundle(
        &self,
        dir: &std::path::Path,
        disabled: &BTreeSet<String>,
        inline: &BTreeMap<String, toml::Table>,
    ) -> Result<PublishedBundle, CoreError> {
        let mut published = prepare_bundle_catalog(dir, disabled)?;
        if !published.enabled {
            return Ok(published);
        }
        let id = published.catalog.bundles()[0].identity().id.clone();
        let resolver = BundleConfigResolver::new(
            self.installed.config_file().to_path_buf(),
            BTreeMap::from([(id, dir.to_path_buf())]),
        )
        .with_inline(inline.clone());
        let composition = crate::plugin::child_io::io_tasks::scope(
            self.installed.io_tasks(),
            compose(
                &[&published.catalog],
                &[],
                &BTreeSet::new(),
                &resolver,
                self.installed.source_cache(),
                self.installed.host_reads(),
                self.installed.host_runtime(),
            ),
        )
        .await?;
        published.sources = composition.sources;
        Ok(published)
    }
}

fn prepare_bundle_catalog(
    dir: &std::path::Path,
    disabled: &BTreeSet<String>,
) -> Result<PublishedBundle, CoreError> {
    let source = directory_source(dir)
        .map_err(|error| CoreError::Invalid(error.to_string()))?
        .ok_or_else(|| {
            CoreError::Invalid(format!(
                "project bundle {} has no bundle.yaml or bundle.hya.md",
                dir.display()
            ))
        })?;
    let catalog = crate::bundle::prepare::prepare_package(source)
        .map_err(|error| CoreError::Invalid(error.to_string()))?;
    if catalog.bundles().len() != 1 {
        return Err(CoreError::Invalid(
            "project bundle must prepare exactly one bundle".into(),
        ));
    }
    let id = &catalog.bundles()[0].identity().id;
    let enabled = !disabled.contains(id);
    Ok(PublishedBundle {
        enabled,
        catalog,
        sources: BTreeMap::new(),
    })
}

fn claim_bundle(
    id: &str,
    namespace: &str,
    disabled: &BTreeSet<String>,
    ids: &mut BTreeSet<String>,
    namespaces: &mut BTreeSet<String>,
) -> bool {
    if ids.contains(id) || namespaces.contains(namespace) {
        return false;
    }
    if !disabled.contains(id) {
        ids.insert(id.to_string());
        namespaces.insert(namespace.to_string());
    }
    true
}

/// Compose a scope's catalog and return it with the selected project catalogs
/// and one `(bundle_id, warning)` per project bundle left out for a missing
/// prerequisite.
fn compose_scope_catalog<'a>(
    project: impl Iterator<Item = &'a PreparedCatalog>,
    installed: impl Iterator<Item = &'a PreparedCatalog>,
    disabled: &BTreeSet<String>,
    selection: &BuiltinBundleSelection,
) -> Result<(BundleCatalog, Vec<&'a PreparedCatalog>, Unsatisfied), CoreError> {
    let enabled =
        |catalog: &&PreparedCatalog| !disabled.contains(&catalog.bundles()[0].identity().id);
    // Installed prerequisites resolve at the process-wide tier, which reports
    // its own drops; project bundles only add to that set.
    let (installed, _) = retain_satisfied(
        installed
            .filter(enabled)
            .filter(|catalog| selection.is_enabled(&catalog.bundles()[0].identity().id))
            .collect(),
    );
    let project = project
        .filter(enabled)
        .filter(|_| !selection.is_bare())
        .collect::<Vec<_>>();
    let (kept, unsatisfied) = retain_satisfied(
        project
            .iter()
            .copied()
            .chain(installed.iter().copied())
            .collect(),
    );
    let is_kept =
        |catalog: &&PreparedCatalog| kept.iter().any(|kept| std::ptr::eq(*kept, *catalog));
    let mut ids = BTreeSet::new();
    let mut namespaces = BTreeSet::new();
    let mut select = |catalog: &&PreparedCatalog| {
        let bundle = &catalog.bundles()[0];
        let id = &bundle.identity().id;
        !disabled.contains(id)
            && claim_bundle(id, bundle.namespace(), disabled, &mut ids, &mut namespaces)
    };
    let mut catalogs = project
        .into_iter()
        .filter(is_kept)
        .filter(&mut select)
        .collect::<Vec<_>>();
    let project_catalogs = catalogs.clone();
    catalogs.extend(installed.into_iter().filter(is_kept).filter(&mut select));
    Ok((
        BundleCatalog::from_verified_catalogs(&catalogs).map_err(CoreError::bundle)?,
        project_catalogs,
        unsatisfied,
    ))
}

fn project_bundle_dirs(
    roots: &[PathBuf],
    retained: &BTreeMap<PathBuf, BundleRecord>,
    errors: &mut Vec<(String, String)>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for root in roots {
        let directory = root_bundles_dir(root);
        let paths = contained_bundle_root(root).and_then(|contained| {
            let Some(contained) = contained else {
                return Ok(Vec::new());
            };
            std::fs::read_dir(contained)?
                .filter_map(|entry| match entry {
                    Ok(entry) => match entry.file_type() {
                        Ok(ty) if ty.is_dir() => Some(Ok(entry.path())),
                        Ok(_) => None,
                        Err(error) => Some(Err(error)),
                    },
                    Err(error) => Some(Err(error)),
                })
                .collect::<Result<Vec<_>, _>>()
        });
        match paths {
            Ok(mut paths) => {
                paths.sort();
                dirs.extend(paths);
            }
            Err(error) => {
                errors.push((
                    directory.display().to_string(),
                    format!("read {}: {error}", directory.display()),
                ));
                dirs.extend(
                    retained
                        .keys()
                        .filter(|dir| dir.starts_with(&directory))
                        .cloned(),
                );
            }
        }
    }
    dirs
}

fn bundle_input_digest(dir: &std::path::Path) -> Result<[u8; 32], CoreError> {
    let mut digest = sha2::Sha256::new();
    digest.update(
        directory_digest(dir)
            .map_err(|error| CoreError::Invalid(error.to_string()))?
            .to_le_bytes(),
    );
    match std::fs::read(dir.join(crate::app::bundle_config::BUNDLE_CONFIG_FILE_NAME)) {
        Ok(bytes) => digest.update(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(CoreError::Invalid(error.to_string())),
    }
    Ok(digest.finalize().into())
}

/// Binding inputs: live plugin declarations and bundle sources. Bundle bytes
/// are scanned on first use, invalidation, root changes or explicit refresh.
struct ScopeInputs {
    /// Digest of the base revision, the root list, and every tier's inputs;
    /// published as [`ScopeOverlay::fingerprint`].
    fingerprint: [u8; 32],
    bundle_inputs: [u8; 32],
    permission_preset: Option<String>,
    plugins: BTreeMap<String, crate::plugin::config::PluginEntry>,
    inline: BTreeMap<String, toml::Table>,
}

impl ScopeInputs {
    async fn scan(
        base: &BaseCatalogs,
        roots: Vec<PathBuf>,
        plugins_enabled: bool,
        config_file: PathBuf,
        cached_bundles: Option<[u8; 32]>,
        permissions: Arc<PermissionsFile>,
    ) -> Result<Self, CoreError> {
        let revision = base.revision;
        tokio::task::spawn_blocking(move || {
            let mut plugin_hasher = sha2::Sha256::new();
            plugin_hasher.update(b"hya-project-plugins-v1\0");
            let report = crate::app::config::load_existing_layers(&config_file, &roots)
                .map_err(invalid_permissions)?;
            report
                .validate_project_permission_preset(&permissions)
                .map_err(invalid_permissions)?;
            let settings = report.settings;
            let inline = settings.file.bundles.inline;
            let permission_preset = settings.file.permission_preset;
            let plugins = if plugins_enabled {
                settings.file.plugins
            } else {
                BTreeMap::new()
            };
            if plugins_enabled {
                for (id, entry) in &plugins {
                    plugin_hasher.update(id.as_bytes());
                    plugin_hasher.update([
                        entry.enabled.map(u8::from).unwrap_or(2),
                        u8::from(entry.declares_process()),
                    ]);
                    plugin_hasher.update(
                        serde_json::to_vec(&entry.config)
                            .map_err(|error| CoreError::Invalid(error.to_string()))?,
                    );
                    plugin_hasher.update(b"\0");
                }
                for root in &roots {
                    plugin_hasher.update(b"root\0");
                    plugin_hasher.update(root.as_os_str().as_encoded_bytes());
                    crate::app::plugins::project_plugins_digest(root, &mut plugin_hasher);
                }
            }
            let plugin_digest: [u8; 32] = plugin_hasher.finalize().into();
            let mut hasher = sha2::Sha256::new();
            hasher.update(b"hya-project-scope-v1\0");
            hasher.update(revision.to_le_bytes());
            let bundle_inputs = cached_bundles.unwrap_or_else(|| {
                let mut digest = sha2::Sha256::new();
                project_roots_digest(&roots, &mut digest);
                <[u8; 32]>::from(digest.finalize())
            });
            hasher.update(bundle_inputs);
            hasher.update(plugin_digest);
            hasher.update(
                serde_json::to_vec(&inline)
                    .map_err(|error| CoreError::Invalid(error.to_string()))?,
            );
            Ok(Self {
                fingerprint: hasher.finalize().into(),
                bundle_inputs,
                permission_preset,
                plugins,
                inline,
            })
        })
        .await
        .map_err(|error| CoreError::Invalid(format!("scan Project roots: {error}")))?
    }
}

fn read_plugin_config(path: &Path) -> Result<Option<String>, CoreError> {
    let report =
        crate::app::config::load_existing_layers(path, &[]).map_err(plugin_config_error)?;
    toml::to_string(&report.table)
        .map(Some)
        .map_err(|error| CoreError::Invalid(format!("serialize plugin config: {error}")))
}

fn plugin_config_error(error: anyhow::Error) -> CoreError {
    CoreError::Invalid(format!("load plugin config: {error:#}"))
}

fn invalid_permissions(error: anyhow::Error) -> CoreError {
    CoreError::Invalid(format!("{error:#}"))
}

impl RuntimeCatalogRefresh for ProjectScopeRefresh {
    fn input_generation(&self) -> Option<u64> {
        self.changes.generation()
    }

    fn invalidate_inputs(&self) {
        self.changes.invalidate();
    }

    fn detach_scope(&self, key: &ScopeKey) -> Option<Box<dyn Send>> {
        let retired = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
        self.watched_scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
        let sources = self.installed.source_cache().detach_scope(key);
        (retired.is_some() || !sources.is_empty())
            .then(|| Box::new((retired, sources)) as Box<dyn Send>)
    }

    fn watch_scope(&self, runtime: &RuntimeRegistry, scope: &CatalogScope, workdir: &Path) {
        let config = self.installed.config_file();
        let registry = self.installed.registry_path();
        let mut wal = registry.as_os_str().to_os_string();
        wal.push("-wal");
        let mut global = vec![
            (config.to_owned(), WatchPath::File),
            (config.with_file_name("profiles"), WatchPath::Tree),
            (
                crate::app::bundle_config::user_bundle_config_root(config),
                WatchPath::Tree,
            ),
            (registry.to_owned(), WatchPath::File),
            (PathBuf::from(wal), WatchPath::File),
        ];
        if let Ok(path) = path_for_config(config) {
            global.push((path, WatchPath::File));
        }
        if let Some(permissions) = &self.permissions {
            global.push((permissions.store.path().to_owned(), WatchPath::File));
        }
        let trusted = self
            .permissions_snapshot()
            .map(|snapshot| runtime_roots_trust(&snapshot, scope.roots()).trusted_all_roots)
            .unwrap_or_default();
        let skills =
            if crate::engine::catalog_scope::trusted_workdir(workdir, scope.roots(), &trusted) {
                crate::engine::skill_catalog::skill_dirs_for(workdir, &trusted)
            } else if let Some(root) = trusted.first() {
                crate::engine::skill_catalog::skill_dirs_for(root, &trusted)
            } else {
                crate::engine::skill_catalog::skill_dirs(&[])
            };
        let mut paths: Vec<_> = skills
            .into_iter()
            .map(|path| (path, WatchPath::Tree))
            .collect();
        for root in scope
            .project_roots()
            .iter()
            .filter(|root| trusted.contains(root))
        {
            paths.extend([
                (root_bundles_dir(root), WatchPath::Tree),
                (
                    crate::app::plugins::root_plugins_dir(root),
                    WatchPath::PluginTree,
                ),
                (root.join(".hya/config.toml"), WatchPath::File),
                (root.join(".hya/config.local.toml"), WatchPath::File),
            ]);
        }
        let live = runtime.scope_keys();
        let key = scope.key();
        let mut watched = self
            .watched_scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_empty = watched.is_empty();
        let before_scopes = watched.len();
        watched.retain(|known, _| live.contains(known) || *known == key);
        let mut changed = was_empty || watched.len() != before_scopes;
        let existing = watched.entry(key).or_insert_with(|| {
            changed = true;
            Vec::new()
        });
        let before_paths = existing.len();
        existing.retain(|(path, _)| trusted.iter().any(|root| path.starts_with(root)));
        if existing.len() != before_paths {
            changed = true;
        }
        for path in paths {
            if !existing.contains(&path) {
                existing.push(path);
                changed = true;
            }
        }
        if changed {
            self.changes.set_paths(
                global
                    .into_iter()
                    .chain(watched.values().flatten().cloned()),
            );
        }
    }

    fn enforces_project_trust(&self) -> bool {
        true
    }

    fn validate_scope_trust(&self, workdir: &Path, roots: &[PathBuf]) -> Result<(), CoreError> {
        ProjectScopeRefresh::validate_scope_trust(self, workdir, roots)
    }

    fn refresh_if_changed<'a>(
        &'a self,
        runtime: &'a RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(self.refresh_global(runtime, false))
    }

    fn refresh_explicit<'a>(
        &'a self,
        runtime: &'a RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(self.refresh_global(runtime, true))
    }

    fn refresh_scope<'a>(
        &'a self,
        runtime: &'a RuntimeRegistry,
        scope: &'a CatalogScope,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(self.refresh_catalog_scope(runtime, scope, false))
    }

    fn refresh_scope_explicit<'a>(
        &'a self,
        runtime: &'a RuntimeRegistry,
        scope: &'a CatalogScope,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(self.refresh_catalog_scope(runtime, scope, true))
    }

    fn diagnostics<'a>(&'a self, scope: &'a CatalogScope) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move {
            let mut lines = self.installed.diagnostics();
            if matches!(scope, CatalogScope::Project { .. }) {
                let state = self.scope_state(&scope.key());
                lines.extend(state.lock().await.diagnostics.iter().cloned());
            }
            lines
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    #[ignore = "serial release baseline"]
    async fn read_in_code_project_refresh() {
        use crate::app::config::permissions_file::{ProjectTrust, set_project_trust};
        use crate::app::read_in_code_tests::{refresh_batch, runtime};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let config = path.join("config.toml");
        set_project_trust(&config, &path, ProjectTrust::All).unwrap();
        let installed = Arc::new(
            InstalledBundleRefresh::new(path.join("registry.sqlite3")).with_config_file(config),
        );
        let refresh = ProjectScopeRefresh::new(installed);
        let runtime = runtime();
        let key = ScopeKey::Project(hya_native_v3_wire::domain::ProjectId::new());
        let roots = [path];
        refresh
            .refresh_project(&runtime, key.clone(), &roots, false)
            .await
            .unwrap();
        for sample in 0..5 {
            for concurrency in [1, 8, 32] {
                refresh_batch("project", sample, concurrency, async || {
                    assert!(
                        !refresh
                            .refresh_project(&runtime, key.clone(), &roots, false)
                            .await
                            .unwrap()
                    );
                })
                .await;
            }
        }
    }

    #[tokio::test]
    #[ignore = "serial release measurement"]
    async fn read_in_code_project_scope_detachment() {
        use crate::engine::{
            CatalogScopeCacheConfig, CreateSession, EventBus, RuntimeSource, RuntimeSourceId,
            SessionEngine,
            hooks::{HookPoint, NativeHook},
        };
        use hya_native_v3_wire::domain::{AgentName, ModelRef, SessionKind};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        struct DetachOnly(ProjectScopeRefresh);
        impl RuntimeCatalogRefresh for DetachOnly {
            fn refresh_if_changed<'a>(
                &'a self,
                _: &'a RuntimeRegistry,
            ) -> BoxFuture<'a, Result<bool, CoreError>> {
                Box::pin(async move { Ok(false) })
            }

            fn detach_scope(&self, key: &ScopeKey) -> Option<Box<dyn Send>> {
                self.0.detach_scope(key)
            }
        }

        struct FixtureHook(AtomicUsize);
        impl NativeHook for FixtureHook {
            fn id(&self) -> &str {
                "detachment-fixture"
            }

            fn hook_points(&self) -> &[HookPoint] {
                &[HookPoint::SessionStart]
            }

            fn session_start<'a>(
                &'a self,
                _: crate::tool::host_runtime::NativeSessionLifecycleInput,
            ) -> BoxFuture<'a, Result<(), crate::tool::host_runtime::HostError>> {
                Box::pin(async move {
                    self.0.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })
            }
        }

        const EVICTIONS: u32 = 400;
        for count in [32, 1000] {
            let dir = tempfile::tempdir().unwrap();
            let refresh = Arc::new(DetachOnly(ProjectScopeRefresh::new(Arc::new(
                InstalledBundleRefresh::new(dir.path().join("registry.sqlite3")),
            ))));
            let runtime = Arc::new(crate::app::read_in_code_tests::runtime());
            let engine = SessionEngine::new(
                crate::store::SessionStore::connect_memory().await.unwrap(),
                Arc::new(crate::provider::ProviderRouter::new()),
                runtime.clone(),
                PermissionPlane::new(Default::default()).0,
                EventBus::default(),
            )
            .with_catalog_refresh(refresh.clone())
            .with_catalog_scope_cache(CatalogScopeCacheConfig {
                max_project_scopes: count - 1,
                ..Default::default()
            });
            let mut overlay = ScopeOverlay::new(runtime.base_catalog());
            let hook = Arc::new(FixtureHook(AtomicUsize::new(0)));
            overlay.plugin_sources.push(
                RuntimeSource::new(
                    RuntimeSourceId::plugin("detachment"),
                    [0; 32],
                    Arc::new(()),
                    Vec::new(),
                )
                .with_hooks(hook.clone()),
            );
            let source = RuntimeSource::new(
                RuntimeSourceId::bundle("test/scope-cache"),
                [0; 32],
                Arc::new(()),
                Vec::new(),
            );
            let source_cache = refresh.0.installed.source_cache();
            let mut scopes = Vec::new();
            for index in 0..count {
                let workdir = dir.path().join(index.to_string());
                let project = engine
                    .store()
                    .create_project(
                        &format!("perf-{index}"),
                        &[workdir.to_string_lossy().into_owned()],
                    )
                    .await
                    .unwrap();
                let key = ScopeKey::Project(project.id);
                runtime.publish_scope(key.clone(), overlay.clone()).unwrap();
                let session = engine
                    .create(CreateSession {
                        parent: None,
                        agent: AgentName::new(crate::engine::BARE_AGENT_ID),
                        model: ModelRef::new("offline"),
                        workdir: workdir.to_string_lossy().into_owned(),
                        project: Some(project.id),
                        kind: SessionKind::Project,
                    })
                    .await
                    .unwrap();
                engine.set_session_mcp_sources(
                    session,
                    vec![RuntimeSource::new(
                        RuntimeSourceId::mcp("detachment"),
                        [0; 32],
                        Arc::new(()),
                        Vec::new(),
                    )],
                );
                scopes.push((key, session, workdir));
            }

            let source_key = |index: usize| {
                let mut digest = [0; 32];
                digest[..size_of::<usize>()].copy_from_slice(&index.to_le_bytes());
                ("test/scope-cache".into(), digest)
            };
            let shared_key = ("test/shared".into(), [0; 32]);
            let cached = |fingerprint| crate::app::bundle_runtime::CachedBundleSource {
                fingerprint,
                source: source.clone(),
                #[cfg(unix)]
                native: None,
            };
            let publish = |key: &ScopeKey, index: usize| {
                // Cover a victim-owned source and a source shared across scopes.
                source_cache.commit_scope(
                    key.clone(),
                    BTreeMap::from([
                        (source_key(index), cached(source_key(index).1)),
                        (shared_key.clone(), cached(shared_key.1)),
                    ]),
                    &runtime.scope_keys(),
                );
                drop(refresh.0.scope_state(key));
            };
            let mut resident = Vec::with_capacity(count);
            let (victim, session, workdir) = scopes.pop().unwrap();
            for (index, (key, session, workdir)) in scopes.into_iter().enumerate() {
                // Pin residents as they are published so only the fixture victim can be popped.
                runtime.publish_scope(key.clone(), overlay.clone()).unwrap();
                let binding = engine
                    .bind_session_runtime(session, &workdir)
                    .await
                    .unwrap();
                publish(&key, index);
                resident.push(binding);
            }
            engine.sweep_catalog_scopes();
            assert_eq!(runtime.scope_keys().len(), count - 1);

            assert_eq!(hook.0.load(Ordering::Relaxed), count);
            for sample in 0..5 {
                let mut elapsed = Duration::ZERO;
                for _ in 0..EVICTIONS {
                    runtime
                        .publish_scope(victim.clone(), overlay.clone())
                        .unwrap();
                    let binding = engine
                        .bind_session_runtime(session, &workdir)
                        .await
                        .unwrap();
                    publish(&victim, count - 1);
                    drop(binding);
                    let start = Instant::now();
                    engine.sweep_catalog_scopes();
                    elapsed += start.elapsed();
                    assert!(runtime.scope_overlay(&victim).is_none());
                    assert!(source_cache.get(&source_key(count - 1)).is_none());
                    assert!(source_cache.get(&shared_key).is_some());
                }
                let ns = elapsed.as_secs_f64() * 1e9 / f64::from(EVICTIONS);
                println!("detach sample={sample} scopes={count} victims=1 elapsed_ns={ns:.2}");
            }
            assert_eq!(runtime.scope_keys().len(), count - 1);
            drop(resident);
        }
    }

    fn catalog(id: &str, body: &str) -> PreparedCatalog {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, version: 1.0.0, publisher: acme }}\n{body}"
        );
        crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            id,
            vec![crate::bundle::SourceFile::new("bundle.yaml", manifest)],
        ))
        .unwrap()
    }

    #[test]
    fn scope_composition_drops_project_bundles_missing_a_prerequisite() {
        let installed = catalog("acme/installed", "");
        let needs_project = catalog("acme/needs-project", "requires: [acme/satisfied]\n");
        let satisfied = catalog("acme/satisfied", "requires: [acme/installed]\n");
        let missing = catalog("acme/missing", "requires: [acme/absent]\n");
        let (bundles, project, unsatisfied) = compose_scope_catalog(
            [&satisfied, &missing].into_iter(),
            [&installed, &needs_project].into_iter(),
            &BTreeSet::new(),
            &BuiltinBundleSelection::full(),
        )
        .unwrap();
        let ids = bundles
            .bundles()
            .iter()
            .map(|bundle| bundle.identity().id.as_str())
            .collect::<BTreeSet<_>>();
        // Installed prerequisites resolve without the project tier.
        assert_eq!(ids, BTreeSet::from(["acme/installed", "acme/satisfied"]));
        assert_eq!(project.len(), 1);
        assert!(std::ptr::eq(project[0], &satisfied));
        assert_eq!(
            unsatisfied
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            ["acme/missing"]
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod config_plugin_tests;

#[cfg(test)]
mod remembered_tests {
    use super::*;
    use crate::tool::{GrantScope, Invocation, Mode, PermissionRules};
    use hya_native_v3_wire::domain::SessionId;

    #[tokio::test]
    async fn remembered_rules_refresh_compiled_sessions_and_survive_reopen() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.toml");
        let file = dir.path().join("permissions.toml");
        std::fs::write(&config, "schema_version = 3\n")?;
        std::fs::write(&file, "schema_version = 1\nask = ['Bash']\n")?;
        let roots = [dir.path().canonicalize()?];
        let store = Arc::new(PermissionsStore::open(file.clone())?);
        let (plane, _) = PermissionPlane::new(PermissionRules::default());
        let snapshot = store.snapshot();
        let plane = plane.with_policy(compile_effective_policy(&snapshot, None, &[], None)?);
        let runtime = RuntimePermissions::new(store, None, None, plane, snapshot);
        let project = hya_native_v3_wire::domain::ProjectId::new();
        let key = ScopeKey::Project(project);
        let mut slot = None;
        runtime
            .update_scope(&key, &mut slot, runtime.refresh(), &roots, None)
            .await?;
        let active = slot
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("scope missing"))?;
        let current = active
            .plane
            .with_permission_workdir(roots[0].clone())
            .for_session(SessionId::new())
            .with_grant_scope(GrantScope::Project(project.to_string()))
            .compile_for_session(
                &roots,
                &[],
                |mode| (0, mode, None),
                |path| path.canonicalize().ok(),
            );
        let allowed = Invocation::command("bash", "git status --short");
        let compound = Invocation::command("bash", "git status --short; git diff");
        let (generation, snapshot) = current();
        assert_eq!(snapshot.evaluate_invocation(&allowed).mode, Mode::Ask);

        let rule = "Bash(git status *)";
        crate::app::config::add_remembered_rule(
            &config,
            Some(&roots[0]),
            Action::custom("bash_simple"),
            rule,
            "git status *",
        )?;
        runtime
            .update_scope(&key, &mut slot, runtime.refresh(), &roots, None)
            .await?;
        let (updated, snapshot) = current();
        assert!(updated > generation);
        assert_eq!(snapshot.evaluate_invocation(&allowed).mode, Mode::Allow);
        assert_eq!(snapshot.evaluate_invocation(&compound).mode, Mode::Ask);
        assert!(std::fs::read_to_string(&file)?.contains(rule));
        let reopened = PermissionsStore::open(file.clone())?.snapshot();
        assert_eq!(reopened.schema_version, 1);
        assert_eq!(
            reopened.remembered(&roots)?[0].selector()?,
            ("git status *", true)
        );
        assert!(reopened.remembered(&[])?.is_empty());

        let rules = crate::app::config::list_permission_rules(&config)?;
        let saved = rules
            .iter()
            .find(|entry| entry.rule == rule)
            .ok_or_else(|| anyhow::anyhow!("saved rule missing"))?;
        assert!(saved.remove(&config)?);
        runtime
            .update_scope(&key, &mut slot, runtime.refresh(), &roots, None)
            .await?;
        let (revoked, snapshot) = current();
        assert!(revoked > updated);
        assert_eq!(snapshot.evaluate_invocation(&allowed).mode, Mode::Ask);
        Ok(())
    }
}
