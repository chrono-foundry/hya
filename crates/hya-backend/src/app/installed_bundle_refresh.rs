use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use crate::app::bundle_registry::BundleRegistry;
use crate::app::bundle_runtime::CachedBundleSource;
use crate::bundle::{Bundle, BundleCatalog, PreparedCatalog, missing_prerequisites};
use crate::core_kernel::CoreError;
use crate::engine::{
    RuntimeCatalogRefresh, RuntimeRegistry, RuntimeSource, RuntimeSourceKind, ScopeKey,
};
use tokio::sync::Mutex;

use crate::app::ProviderManager;
use crate::app::bundle_config::BundleConfigResolver;
use crate::app::provider_kinds::BundleKinds;
use futures::future::BoxFuture;

/// Already-connected bundle registry and generation snapshot threaded from
/// startup (`resolve_runtime`) into [`InstalledBundleRefresh`] so startup opens
/// `registry.sqlite3` once instead of three times.
pub(crate) struct PreloadedRegistry {
    pub(crate) path: PathBuf,
    pub(crate) identity: crate::app::file_changes::FileIdentity,
    pub(crate) registry: BundleRegistry,
    pub(crate) loaded: Arc<InstalledCatalogs>,
    pub(crate) disabled: BTreeSet<String>,
}

/// Active installed bundles after applying `selection`, registry `disabled`
/// ids, and `requires` satisfaction.
pub(crate) struct ActiveBundles {
    /// Enabled, satisfied installed catalogs in registry order.
    pub(crate) installed: Vec<PreparedCatalog>,
    /// Registry-disabled bundle ids.
    pub(crate) disabled: BTreeSet<String>,
    /// Unreadable installed rows `(bundle_id, error)` not in `disabled`.
    pub(crate) unreadable: Vec<(String, String)>,
    /// Already-opened registry snapshot reusable by [`InstalledBundleRefresh`].
    pub(crate) preloaded: Option<PreloadedRegistry>,
}

/// Resolve the active user-installed bundles from the default
/// bundle registry (skipped with an empty selection or `pure`).
pub(crate) async fn resolve_active_bundles(
    selection: &crate::bundle::BuiltinBundleSelection,
    pure: bool,
) -> anyhow::Result<ActiveBundles> {
    resolve_active_bundles_at(selection, pure, &bundle_registry_path()).await
}

/// Resolve the active user-installed bundles from `registry_path`
/// (skipped with an empty selection or `pure`).
pub(crate) async fn resolve_active_bundles_at(
    selection: &crate::bundle::BuiltinBundleSelection,
    pure: bool,
    registry_path: &std::path::Path,
) -> anyhow::Result<ActiveBundles> {
    let identity = if pure || selection.is_bare() || !registry_path.is_file() {
        None
    } else {
        crate::app::file_changes::FileIdentity::read(registry_path)?
    };
    let (all_installed, disabled, unreadable, preloaded) = match identity {
        None => (Vec::new(), BTreeSet::new(), Vec::new(), None),
        Some(identity) => {
            let read = async {
                let registry = BundleRegistry::connect(&registry_path.to_string_lossy()).await?;
                let disabled = registry.disabled_bundle_ids().await?;
                let loaded = installed_catalogs(&registry, registry_path, identity.clone()).await?;
                Ok::<_, crate::app::bundle_registry::BundleRegistryError>((
                    registry, disabled, loaded,
                ))
            };
            let (registry, disabled, loaded) = read
                .await
                .map_err(|error| anyhow::anyhow!("read installed bundles: {error}"))?;
            let unreadable = loaded
                .unreadable
                .iter()
                .filter(|row| !disabled.contains(&row.bundle_id))
                .map(|row| (row.bundle_id.clone(), row.error.clone()))
                .collect();
            let all_installed = loaded
                .catalogs
                .iter()
                .map(|catalog| PreparedCatalog::clone(catalog))
                .collect();
            let preloaded = Some(PreloadedRegistry {
                path: registry_path.to_path_buf(),
                identity,
                registry,
                loaded,
                disabled: disabled.clone(),
            });
            (all_installed, disabled, unreadable, preloaded)
        }
    };
    let mut resolved = resolve_active_bundles_from(selection, all_installed, disabled);
    resolved.unreadable = unreadable;
    resolved.preloaded = preloaded;
    Ok(resolved)
}

/// Readable catalogs of one installed registry generation, official rows re-verified.
pub(crate) struct InstalledCatalogs {
    generation: u64,
    pub(crate) catalogs: Vec<Arc<PreparedCatalog>>,
    pub(crate) unreadable: Vec<crate::app::bundle_registry::UnreadableBundleRegistryRecord>,
}

/// Last generation this process read from each registry file.
///
/// Re-verifying an official row re-prepares its signed archive: for the default
/// profile, seconds of CPU and gigabytes of short-lived allocations that leave
/// the heap fragmented. Startup has several readers, so each generation is read once.
static INSTALLED: std::sync::Mutex<
    BTreeMap<
        PathBuf,
        (
            crate::app::file_changes::FileIdentity,
            Arc<InstalledCatalogs>,
        ),
    >,
> = std::sync::Mutex::new(BTreeMap::new());

async fn installed_catalogs(
    registry: &BundleRegistry,
    path: &std::path::Path,
    identity: crate::app::file_changes::FileIdentity,
) -> Result<Arc<InstalledCatalogs>, crate::app::bundle_registry::BundleRegistryError> {
    let generation = registry.generation().await?;
    let last = || {
        INSTALLED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    if let Some((cached_identity, catalogs)) = last().get(path)
        && *cached_identity == identity
        && catalogs.generation == generation
    {
        return Ok(Arc::clone(catalogs));
    }
    let (generation, catalogs, unreadable) = registry.verified_catalogs().await?;
    let loaded = Arc::new(InstalledCatalogs {
        generation,
        catalogs: catalogs.into_iter().map(Arc::new).collect(),
        unreadable,
    });
    last().insert(path.to_path_buf(), (identity, Arc::clone(&loaded)));
    Ok(loaded)
}

/// Filter readable registry bundles by selection, disabled IDs, and prerequisites.
pub(crate) fn resolve_active_bundles_from(
    selection: &crate::bundle::BuiltinBundleSelection,
    all_installed: Vec<PreparedCatalog>,
    disabled: BTreeSet<String>,
) -> ActiveBundles {
    let enabled = all_installed
        .iter()
        .filter(|catalog| {
            let id = &catalog.bundles()[0].identity().id;
            selection.is_enabled(id) && !disabled.contains(id)
        })
        .collect();
    let (kept, _) = retain_satisfied(enabled);
    let installed = kept.into_iter().cloned().collect();
    ActiveBundles {
        installed,
        disabled,
        unreadable: Vec::new(),
        preloaded: None,
    }
}

/// Tools declared by readable registry bundles, including disabled bundles.
pub(crate) fn known_bundle_tools<'a>(
    installed: impl IntoIterator<Item = &'a PreparedCatalog>,
) -> BTreeSet<String> {
    installed
        .into_iter()
        .flat_map(PreparedCatalog::bundles)
        .flat_map(Bundle::tools)
        .map(|tool| tool.local_id.clone())
        .collect()
}

/// One `(bundle_id, warning)` per bundle left out for a missing prerequisite.
pub(crate) type Unsatisfied = Vec<(String, String)>;

/// Drop bundles with missing prerequisites until the remaining set is stable.
pub(crate) fn retain_satisfied(
    mut catalogs: Vec<&PreparedCatalog>,
) -> (Vec<&PreparedCatalog>, Unsatisfied) {
    let mut warnings = Vec::new();
    loop {
        let present = catalogs
            .iter()
            .copied()
            .flat_map(|catalog| {
                let bundle = &catalog.bundles()[0];
                [Some(bundle.identity().id.as_str()), bundle.overrides()]
            })
            .flatten()
            .collect::<BTreeSet<_>>();
        let before = catalogs.len();
        catalogs.retain(|catalog| {
            let missing = missing_prerequisites(&[&catalog.bundles()[0]], &present);
            let Some((bundle_id, requires)) = missing.first() else {
                return true;
            };
            warnings.push((
                (*bundle_id).to_string(),
                format!(
                    "bundle `{bundle_id}` requires bundle `{requires}`, which is not enabled; `{bundle_id}` is not loaded"
                ),
            ));
            false
        });
        if catalogs.len() == before {
            return (catalogs, warnings);
        }
    }
}

/// Installed bundle registry under the Hya data root, with a cwd-relative
/// fallback when the root cannot be resolved.
#[must_use]
pub(crate) fn bundle_registry_path() -> PathBuf {
    crate::version::paths::data_dir()
        .unwrap_or_else(|| PathBuf::from(".local/share/hya"))
        .join("bundles/registry.sqlite3")
}

/// One runtime source cache key: the bundle id and its runtime fingerprint
/// (see `bundle_runtime::fingerprint`). Two scopes that compose the same
/// bundle with the same configuration location share one source (and one
/// process); a project bundle's location is its own source directory, so its
/// sources are per Project.
pub(crate) type SourceKey = (String, [u8; 32]);

/// Bundle runtime sources shared by the base catalog and every scope overlay.
///
/// Every entry is referenced by the base publication or by at least one live
/// scope's last publication; [`Self::collect`] drops the rest, which stops
/// their processes once no binding retains them either.
#[derive(Default)]
pub(crate) struct SourceCache {
    state: std::sync::Mutex<SourceCacheState>,
}

#[derive(Default)]
struct SourceCacheState {
    startup_provider_kinds: Option<Arc<crate::app::provider_kinds::ProviderKinds>>,
    entries: HashMap<SourceKey, (CachedBundleSource, usize)>,
    base: BTreeSet<SourceKey>,
    scopes: HashMap<ScopeKey, BTreeSet<SourceKey>>,
}

impl SourceCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, SourceCacheState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The cached source for `key`, if any.
    pub(crate) fn get(&self, key: &SourceKey) -> Option<CachedBundleSource> {
        self.lock()
            .entries
            .get(key)
            .map(|(source, _)| source.clone())
    }

    /// Record the sources the base catalog now publishes, then collect.
    pub(crate) fn commit_base(
        &self,
        sources: BTreeMap<SourceKey, CachedBundleSource>,
        live: &[ScopeKey],
    ) {
        let dropped = {
            let mut state = self.lock();
            let held = state.retain_sources(sources);
            let old = std::mem::replace(&mut state.base, held);
            let mut retired = state.release_sources(old);
            retired.extend(state.collect(live));
            retired
        };
        drop(dropped);
    }

    /// Record the sources scope `scope` now publishes, then collect.
    pub(crate) fn commit_scope(
        &self,
        scope: ScopeKey,
        sources: BTreeMap<SourceKey, CachedBundleSource>,
        live: &[ScopeKey],
    ) {
        let dropped = {
            let mut state = self.lock();
            let held = state.retain_sources(sources);
            let old = state.scopes.insert(scope, held).unwrap_or_default();
            let mut retired = state.release_sources(old);
            retired.extend(state.collect(live));
            retired
        };
        drop(dropped);
    }

    pub(crate) fn detach_scope(&self, key: &ScopeKey) -> Vec<CachedBundleSource> {
        let mut state = self.lock();
        let old = state.scopes.remove(key).unwrap_or_default();
        state.release_sources(old)
    }

    /// Forget the scopes that are not `live` and drop every source neither
    /// the base nor a live scope uses. Dropped sources stop once no binding
    /// retains them.
    pub(crate) fn collect(&self, live: &[ScopeKey]) {
        let dropped = self.lock().collect(live);
        // Stop released processes outside the lock.
        drop(dropped);
    }
}

impl SourceCacheState {
    // RuntimeRegistry::scope_keys supplies the sorted live keys.
    fn collect(&mut self, live: &[ScopeKey]) -> Vec<CachedBundleSource> {
        let stale: Vec<_> = self
            .scopes
            .keys()
            .filter(|key| live.binary_search(key).is_err())
            .cloned()
            .collect();
        let mut retired = Vec::new();
        for key in stale {
            let old = self.scopes.remove(&key).unwrap_or_default();
            retired.extend(self.release_sources(old));
        }
        retired
    }

    fn retain_sources(
        &mut self,
        sources: BTreeMap<SourceKey, CachedBundleSource>,
    ) -> BTreeSet<SourceKey> {
        sources
            .into_iter()
            .map(|(key, source)| {
                self.entries.entry(key.clone()).or_insert((source, 0)).1 += 1;
                key
            })
            .collect()
    }

    fn release_sources(&mut self, sources: BTreeSet<SourceKey>) -> Vec<CachedBundleSource> {
        sources
            .into_iter()
            .filter_map(|key| {
                let std::collections::hash_map::Entry::Occupied(mut entry) =
                    self.entries.entry(key)
                else {
                    unreachable!("source is retained");
                };
                entry.get_mut().1 -= 1;
                (entry.get().1 == 0).then(|| entry.remove().0)
            })
            .collect()
    }
}

/// Installed catalogs of the last base publication; scope
/// overlays compose their project bundles on top of these.
pub(crate) struct BaseCatalogs {
    /// Advances with every base publication (0 = never published).
    pub(crate) revision: u64,
    /// Readable installed registry rows, in registry order.
    pub(crate) installed: Vec<Arc<PreparedCatalog>>,
    /// Bundle ids disabled in every scope.
    pub(crate) disabled: BTreeSet<String>,
    /// Rows skipped at the last publication, also reported by explicit refresh.
    unreadable_errors: Vec<(String, String)>,
}

/// One composed catalog tier: the Bundle catalog, every Bundle-kind runtime
/// source keyed for the [`SourceCache`], and the `config.toml` files of the
/// spawning bundles with the digest each source started with.
pub(crate) struct Composition {
    pub(crate) bundles: Arc<BundleCatalog>,
    pub(crate) sources: BTreeMap<SourceKey, CachedBundleSource>,
    pub(crate) watched: Vec<(
        crate::app::bundle_config::BundleConfigLocation,
        Option<[u8; 32]>,
    )>,
}

impl Composition {
    /// The runtime sources in bundle id order.
    pub(crate) fn runtime_sources(&self) -> Vec<RuntimeSource> {
        self.sources
            .values()
            .map(|cached| cached.source.clone())
            .collect()
    }
}

/// Compose project and installed catalogs and prepare (or reuse from `cache`) each bundle's runtime source.
///
/// Project bundles win: an installed row is skipped when a project bundle
/// claims the same identity or namespace.
/// Newly prepared sources are returned, not cached: the caller commits them
/// only after a successful publication.
pub(crate) async fn compose(
    project: &[&PreparedCatalog],
    installed: &[&PreparedCatalog],
    disabled: &BTreeSet<String>,
    resolver: &BundleConfigResolver,
    cache: &SourceCache,
    reads: Option<&Arc<dyn crate::engine::HostSessionReads>>,
    host_runtime: Option<&Arc<crate::app::host_runtime::AppHostRuntime>>,
) -> Result<Composition, CoreError> {
    compose_with_options(
        project,
        installed,
        disabled,
        resolver,
        cache,
        reads,
        host_runtime,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn compose_with_options(
    project: &[&PreparedCatalog],
    installed: &[&PreparedCatalog],
    disabled: &BTreeSet<String>,
    resolver: &BundleConfigResolver,
    cache: &SourceCache,
    reads: Option<&Arc<dyn crate::engine::HostSessionReads>>,
    host_runtime: Option<&Arc<crate::app::host_runtime::AppHostRuntime>>,
    defer_cached_services: bool,
) -> Result<Composition, CoreError> {
    #[cfg(not(unix))]
    let _ = defer_cached_services;
    let single = |catalog: &&PreparedCatalog| {
        catalog
            .bundles()
            .first()
            .filter(|bundle| !disabled.contains(&bundle.identity().id))
            .cloned()
    };
    let project_bundles = project.iter().filter_map(single).collect::<Vec<_>>();
    let mut prepared_catalog_refs: Vec<&PreparedCatalog> = Vec::new();
    for catalog in installed {
        let Some(bundle) = catalog.bundles().first() else {
            continue;
        };
        if disabled.contains(&bundle.identity().id) {
            continue;
        }
        let id = &bundle.identity().id;
        let namespace = bundle.namespace();
        let shadowed = project_bundles
            .iter()
            .any(|project| &project.identity().id == id || project.namespace() == namespace);
        if shadowed {
            tracing::warn!(
                bundle_id = %id,
                version = %bundle.identity().version,
                namespace = %namespace,
                "project bundle shadows installed bundle; uninstall it or remove the project directory entry"
            );
            continue;
        }
        prepared_catalog_refs.push(catalog);
    }
    prepared_catalog_refs.extend(project.iter().copied().filter(|catalog| {
        catalog
            .bundles()
            .first()
            .is_some_and(|bundle| !disabled.contains(&bundle.identity().id))
    }));
    let bundles = Arc::new(
        BundleCatalog::from_verified_catalogs(&prepared_catalog_refs).map_err(CoreError::bundle)?,
    );
    let mut schema_rows = Vec::new();
    for catalog in &prepared_catalog_refs {
        schema_rows.extend(catalog.schemas().iter().cloned());
    }
    let mut sources = BTreeMap::new();
    let mut watched = Vec::new();
    for bundle in bundles.bundles() {
        let id = &bundle.identity().id;
        let attribute = |error: CoreError| CoreError::BundleRuntime {
            bundle_id: id.clone(),
            source: Box::new(error),
        };
        let process = prepared_catalog_refs
            .iter()
            .find_map(|catalog| catalog.bundle_process(id));
        let schemas = schema_rows
            .iter()
            .find(|row| &row.bundle_id == id)
            .map_or(&[][..], |row| row.schemas.as_slice());
        let owner = prepared_catalog_refs.iter().find(|catalog| {
            catalog
                .bundles()
                .iter()
                .any(|candidate| &candidate.identity().id == id)
        });
        let apis = owner.map_or(&[][..], |catalog| catalog.bundle_apis(id));
        let permission_modes = owner.map_or(&[][..], |catalog| catalog.bundle_permission_modes(id));
        let location = resolver.location(id).map_err(|error| {
            attribute(CoreError::Invalid(format!(
                "resolve the bundle configuration: {error}"
            )))
        })?;
        let config =
            crate::app::bundle_runtime::BundleRuntimeConfig::capture(bundle, process, location);
        if config.watched() {
            watched.push((config.location().clone(), config.digest()));
        }
        let official = bundles.is_official(id);
        let fingerprint = crate::app::bundle_runtime::fingerprint(bundle, &config, official)
            .map_err(attribute)?;
        let key = (id.clone(), fingerprint);
        let source = match cache.get(&key) {
            Some(source) => source,
            None => {
                #[cfg(unix)]
                let preload = cache
                    .lock()
                    .startup_provider_kinds
                    .as_ref()
                    .and_then(|kinds| kinds.preloaded(bundle, official));
                let prepared = crate::app::bundle_runtime::prepare_source(
                    bundle,
                    crate::app::bundle_runtime::BundleRuntimeParts {
                        process,
                        schemas,
                        apis,
                        permission_modes,
                        reads: reads.cloned(),
                        host_runtime,
                        official,
                        #[cfg(unix)]
                        preload,
                        #[cfg(unix)]
                        defer_cached_services,
                    },
                    &config,
                )
                .await
                .map_err(attribute)?;
                debug_assert_eq!(prepared.fingerprint, fingerprint);
                prepared
            }
        };
        sources.insert(key, source);
    }
    Ok(Composition {
        bundles,
        sources,
        watched,
    })
}

/// Lazily publishes installed Bundle catalog changes at root binding boundaries.
///
/// This is the base tier every scope shares. Project bundles are per registered Project and
/// compose on top of it in [`crate::app::ProjectScopeRefresh`].
pub struct InstalledBundleRefresh {
    io_tasks: Option<tokio_util::task::TaskTracker>,
    registry_path: PathBuf,
    registry: Mutex<Option<(crate::app::file_changes::FileIdentity, BundleRegistry)>>,
    preloaded: Mutex<Option<PreloadedRegistry>>,
    applied_generation: Mutex<u64>,
    config_file: PathBuf,
    /// `config.toml` files of the spawning bundles last published, with the
    /// content digest each runtime source was started with.
    watched_configs: Mutex<
        Vec<(
            crate::app::bundle_config::BundleConfigLocation,
            Option<[u8; 32]>,
        )>,
    >,
    initialized: AtomicBool,
    #[cfg(unix)]
    starting_services: AtomicBool,
    #[cfg(unix)]
    defer_cached_services: AtomicBool,
    #[cfg(unix)]
    pending_deferred_services: std::sync::Mutex<
        Vec<(
            Arc<crate::app::bundle_runtime::NativeGeneration>,
            tokio::sync::watch::Sender<bool>,
        )>,
    >,
    sources: Arc<SourceCache>,
    base: std::sync::Mutex<Arc<BaseCatalogs>>,
    /// Read-only host services behind bundle process capabilities.
    host_reads: Option<Arc<dyn crate::engine::HostSessionReads>>,
    host_runtime: Option<Arc<crate::app::host_runtime::AppHostRuntime>>,
    providers: OnceLock<Weak<ProviderManager>>,
    /// Active built-in bundle selection from `config.toml`.
    builtin_selection: crate::bundle::BuiltinBundleSelection,
}

impl InstalledBundleRefresh {
    /// Track installed-catalog generations for `registry_path`.
    #[must_use]
    pub fn new(registry_path: PathBuf) -> Self {
        Self {
            registry_path,
            io_tasks: None,
            registry: Mutex::new(None),
            preloaded: Mutex::new(None),
            applied_generation: Mutex::new(0),
            config_file: crate::app::config::active_config_path(),
            watched_configs: Mutex::new(Vec::new()),
            initialized: AtomicBool::new(false),
            #[cfg(unix)]
            starting_services: AtomicBool::new(false),
            #[cfg(unix)]
            defer_cached_services: AtomicBool::new(false),
            #[cfg(unix)]
            pending_deferred_services: std::sync::Mutex::new(Vec::new()),
            sources: Arc::new(SourceCache::default()),
            builtin_selection: crate::bundle::BuiltinBundleSelection::full(),
            base: std::sync::Mutex::new(Arc::new(BaseCatalogs {
                revision: 0,
                installed: Vec::new(),
                disabled: BTreeSet::new(),
                unreadable_errors: Vec::new(),
            })),
            host_reads: None,
            host_runtime: None,
            providers: OnceLock::new(),
        }
    }

    pub(crate) fn with_startup_provider_kinds(
        self,
        kinds: Option<Arc<crate::app::provider_kinds::ProviderKinds>>,
    ) -> Self {
        self.sources.lock().startup_provider_kinds = kinds;
        self
    }

    pub(crate) fn with_preloaded_registry(mut self, preloaded: Option<PreloadedRegistry>) -> Self {
        self.preloaded = Mutex::new(preloaded);
        self
    }

    pub(crate) fn with_defer_cached_services(self, defer: bool) -> Self {
        #[cfg(unix)]
        self.defer_cached_services.store(defer, Ordering::Release);
        #[cfg(not(unix))]
        let _ = defer;
        self
    }

    #[cfg(unix)]
    pub(crate) fn take_deferred_services(
        &self,
    ) -> Vec<(
        Arc<crate::app::bundle_runtime::NativeGeneration>,
        tokio::sync::watch::Sender<bool>,
    )> {
        std::mem::take(
            &mut *self
                .pending_deferred_services
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub(crate) fn with_io_tasks(mut self, tasks: tokio_util::task::TaskTracker) -> Self {
        self.io_tasks = Some(tasks);
        self
    }

    pub(crate) fn attach_providers(&self, providers: &Arc<ProviderManager>) {
        assert!(self.providers.set(Arc::downgrade(providers)).is_ok());
    }

    pub(crate) fn io_tasks(&self) -> Option<tokio_util::task::TaskTracker> {
        self.io_tasks.clone()
    }

    /// Back bundle process capabilities (`session.usage`, for tool calls and
    /// bundle API requests) with these read-only host services.
    #[must_use]
    pub(crate) fn with_host_reads(
        mut self,
        reads: Arc<dyn crate::engine::HostSessionReads>,
    ) -> Self {
        self.host_reads = Some(reads);
        self
    }

    /// Filter installed bundles according to `config.toml` `bundles.builtin`.
    #[must_use]
    pub(crate) fn with_builtin_selection(
        mut self,
        selection: crate::bundle::BuiltinBundleSelection,
    ) -> Self {
        self.builtin_selection = selection;
        self
    }

    /// Runtime selection governing installed bundle loading.
    pub(crate) fn builtin_selection(&self) -> &crate::bundle::BuiltinBundleSelection {
        &self.builtin_selection
    }

    /// Resolve user-scope bundle configuration beside `config_file` (the Hya
    /// `config.toml`, which need not exist) instead of the active one.
    #[must_use]
    pub fn with_config_file(mut self, config_file: PathBuf) -> Self {
        self.config_file = config_file;
        self
    }

    /// The Hya `config.toml` user-scope bundle configuration resolves beside.
    pub(crate) fn registry_path(&self) -> &std::path::Path {
        &self.registry_path
    }

    pub(crate) fn config_file(&self) -> &std::path::Path {
        &self.config_file
    }

    /// The runtime source cache shared with scope overlays.
    pub(crate) fn source_cache(&self) -> &Arc<SourceCache> {
        &self.sources
    }

    #[cfg(all(unix, test))]
    pub(crate) fn native_generation(
        &self,
        id: &str,
    ) -> Option<Arc<crate::app::bundle_runtime::NativeGeneration>> {
        let cache = self.sources.lock();
        let key = cache.base.iter().find(|key| key.0 == id)?;
        cache.entries[key].0.native.clone()
    }

    /// Read-only host services for bundle processes.
    pub(crate) fn with_host_runtime(
        mut self,
        host_runtime: Arc<crate::app::host_runtime::AppHostRuntime>,
    ) -> Self {
        self.host_runtime = Some(host_runtime);
        self
    }

    pub(crate) fn host_runtime(&self) -> Option<&Arc<crate::app::host_runtime::AppHostRuntime>> {
        self.host_runtime.as_ref()
    }

    pub(crate) fn host_reads(&self) -> Option<&Arc<dyn crate::engine::HostSessionReads>> {
        self.host_reads.as_ref()
    }

    /// The installed rows the last base publication skipped, as
    /// `installed bundle <id>: <error>` lines.
    pub(crate) fn diagnostics(&self) -> Vec<String> {
        self.base_catalogs()
            .unreadable_errors
            .iter()
            .map(|(id, error)| format!("installed bundle {id}: {error}"))
            .collect()
    }

    /// Installed catalogs of the last base publication.
    pub(crate) fn base_catalogs(&self) -> Arc<BaseCatalogs> {
        Arc::clone(
            &self
                .base
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Publish a new installed catalog generation when the registry advances.
    /// Bundle configuration files are checked by watched or explicit refresh.
    ///
    /// Returns `Ok(true)` if the runtime registry was updated, `Ok(false)` when
    /// nothing changed.
    pub(crate) async fn refresh_if_changed(
        &self,
        runtime: &RuntimeRegistry,
    ) -> Result<bool, CoreError> {
        self.refresh(runtime, false, false).await
    }

    pub(crate) async fn refresh_watched(
        &self,
        runtime: &RuntimeRegistry,
    ) -> Result<bool, CoreError> {
        self.refresh(runtime, true, false).await
    }

    async fn refresh(
        &self,
        runtime: &RuntimeRegistry,
        inspect_configs: bool,
        explicit: bool,
    ) -> Result<bool, CoreError> {
        #[cfg(unix)]
        if !explicit && self.starting_services.load(Ordering::Acquire) {
            return Ok(false);
        }
        #[cfg(not(unix))]
        let _ = explicit;
        crate::plugin::child_io::io_tasks::scope(
            self.io_tasks(),
            self.refresh_scoped(runtime, inspect_configs, explicit),
        )
        .await
    }

    async fn refresh_scoped(
        &self,
        runtime: &RuntimeRegistry,
        inspect_configs: bool,
        explicit: bool,
    ) -> Result<bool, CoreError> {
        #[cfg(not(unix))]
        let _ = explicit;
        let config_resolver = BundleConfigResolver::new(self.config_file.clone(), BTreeMap::new());
        #[cfg(test)]
        let bench_wait = crate::app::read_in_code_tests::begin_wait();
        let mut watched_configs = self.watched_configs.lock().await;
        #[cfg(test)]
        let _bench_hold = crate::app::read_in_code_tests::acquired(bench_wait, 0);
        let mut registry = self.registry.lock().await;
        let preloaded = self.preloaded.lock().await.take();
        let identity = if self.builtin_selection.is_bare() {
            None
        } else {
            crate::app::file_changes::FileIdentity::read(&self.registry_path).map_err(|error| {
                CoreError::Invalid(format!("inspect installed Bundle registry path: {error}"))
            })?
        };
        let mut preloaded_snapshot = None;
        let replaced = registry.as_ref().map(|(identity, _)| identity) != identity.as_ref();
        if replaced {
            *registry = if let Some(identity) = identity {
                if let Some(pre) = preloaded
                    && pre.path == self.registry_path
                    && pre.identity == identity
                {
                    let opened = pre.registry;
                    preloaded_snapshot = Some((pre.loaded, pre.disabled));
                    Some((identity, opened))
                } else {
                    let path = self.registry_path.to_str().ok_or_else(|| {
                        CoreError::Invalid(
                            "installed Bundle registry path is not UTF-8".to_string(),
                        )
                    })?;
                    let opened = BundleRegistry::connect(path)
                        .await
                        .map_err(CoreError::bundle)?;
                    Some((identity, opened))
                }
            } else {
                None
            };
            self.initialized.store(false, Ordering::Release);
        }
        let registry = registry.as_ref();
        let registry_generation = match (&preloaded_snapshot, registry) {
            (Some((loaded, _)), _) => Some(loaded.generation),
            (None, Some((_, registry))) => {
                Some(registry.generation().await.map_err(CoreError::bundle)?)
            }
            (None, None) => None,
        };
        #[cfg(test)]
        let bench_wait = crate::app::read_in_code_tests::begin_wait();
        let mut applied_generation = self.applied_generation.lock().await;
        #[cfg(test)]
        let _bench_hold = crate::app::read_in_code_tests::acquired(bench_wait, 1);
        let registry_changed = !self.initialized.load(Ordering::Acquire)
            || registry_generation.unwrap_or(0) != *applied_generation;
        let config_changed = inspect_configs
            && watched_configs
                .iter()
                .any(|(location, digest)| location.content_digest() != *digest);
        if !registry_changed && !config_changed {
            return Ok(false);
        }

        let (loaded, disabled) = match preloaded_snapshot {
            Some((loaded, disabled)) => (Some(loaded), disabled),
            None => {
                let loaded = match registry {
                    Some((identity, registry)) => Some(
                        installed_catalogs(registry, &self.registry_path, identity.clone())
                            .await
                            .map_err(CoreError::bundle)?,
                    ),
                    None => None,
                };
                let disabled = match registry {
                    Some((_, registry)) => registry
                        .disabled_bundle_ids()
                        .await
                        .map_err(CoreError::bundle)?,
                    None => BTreeSet::new(),
                };
                (loaded, disabled)
            }
        };
        let unreadable_errors = loaded.as_ref().map_or_else(Vec::new, |loaded| {
            loaded
                .unreadable
                .iter()
                .filter(|row| !disabled.contains(&row.bundle_id))
                .map(|row| (row.bundle_id.clone(), row.error.clone()))
                .collect::<Vec<_>>()
        });
        let installed = loaded.map_or_else(Vec::new, |loaded| loaded.catalogs.clone());
        let known_tools = known_bundle_tools(installed.iter().map(Arc::as_ref));
        let previous = self.base_catalogs();
        let mut errors = unreadable_errors;
        #[cfg(unix)]
        let engine = self
            .host_runtime()
            .map(|host| host.engine())
            .transpose()
            .map_err(|error| CoreError::Invalid(error.to_string()))?;
        #[cfg(unix)]
        let _owner_transfer = self.host_runtime().map(|host| {
            host.governor().stage_owner_transfer(|id| {
                !disabled.contains(id)
                    && self.builtin_selection.is_enabled(id)
                    && installed
                        .iter()
                        .any(|catalog| catalog.bundles()[0].identity().id == id)
            })
        });
        #[cfg(unix)]
        let previous_native = {
            let cache = self.sources.lock();
            cache
                .base
                .iter()
                .filter_map(|key| {
                    let native = cache.entries[key].0.native.clone()?;
                    Some((key.0.clone(), native))
                })
                .collect::<BTreeMap<_, _>>()
        };
        #[cfg(unix)]
        let mut provider_candidates = installed
            .iter()
            .filter_map(|catalog| {
                let id = &catalog.bundles()[0].identity().id;
                if disabled.contains(id) || !self.builtin_selection.is_enabled(id) {
                    return None;
                }
                Some((id.clone(), previous_native.get(id)?.providers.clone()?))
            })
            .collect::<BTreeMap<_, _>>();
        let mut published = Vec::with_capacity(installed.len());
        let mut sources = BTreeMap::new();
        let mut watched = Vec::new();
        enum BundleSlot {
            Skipped(Arc<PreparedCatalog>),
            Active {
                catalog: Arc<PreparedCatalog>,
                id: String,
            },
        }
        let mut slots = Vec::with_capacity(installed.len());
        for catalog in installed {
            let bundle = &catalog.bundles()[0];
            let id = bundle.identity().id.clone();
            if disabled.contains(&id) || !self.builtin_selection.is_enabled(&id) {
                slots.push(BundleSlot::Skipped(catalog));
                continue;
            }
            // Remember attempted config even on failure, so binds retry only
            // when input changes. Explicit refresh forces another attempt.
            let config = crate::app::bundle_runtime::BundleRuntimeConfig::capture(
                bundle,
                catalog.bundle_process(&id),
                config_resolver
                    .location(&id)
                    .map_err(|error| CoreError::Invalid(error.to_string()))?,
            );
            if config.watched() {
                watched.push((config.location().clone(), config.digest()));
            }
            slots.push(BundleSlot::Active { catalog, id });
        }

        // Compose all enabled bundles concurrently so native dlopen/handshakes
        // run in parallel across blocking worker threads.
        #[cfg(unix)]
        let defer_this_refresh =
            !explicit && self.defer_cached_services.swap(false, Ordering::AcqRel);
        #[cfg(not(unix))]
        let defer_this_refresh = false;
        let compose_futures = slots.iter().map(|slot| {
            let disabled = &disabled;
            let config_resolver = &config_resolver;
            let source_cache = &self.sources;
            let host_reads = self.host_reads.as_ref();
            let host_runtime = self.host_runtime();
            async move {
                match slot {
                    BundleSlot::Skipped(_) => None,
                    BundleSlot::Active { catalog, .. } => Some(
                        compose_with_options(
                            &[],
                            &[catalog.as_ref()],
                            disabled,
                            config_resolver,
                            source_cache,
                            host_reads,
                            host_runtime,
                            defer_this_refresh,
                        )
                        .await,
                    ),
                }
            }
        });
        let composed_results = futures::future::join_all(compose_futures).await;

        let fallback_previous =
            |id: &str,
             previous: &BaseCatalogs,
             cache: &SourceCache,
             published: &mut Vec<Arc<PreparedCatalog>>,
             sources: &mut BTreeMap<SourceKey, CachedBundleSource>| {
                if let Some(old) = previous
                    .installed
                    .iter()
                    .find(|old| old.bundles()[0].identity().id == *id)
                {
                    published.push(Arc::clone(old));
                    let cache = cache.lock();
                    for key in cache.base.iter().filter(|key| key.0 == *id) {
                        if let Some((source, _)) = cache.entries.get(key) {
                            sources.insert(key.clone(), source.clone());
                        }
                    }
                }
            };

        // Validate provider kind conflicts in deterministic registry order and
        // collect newly-loaded service bundles for parallel start.
        struct StagedBundle {
            catalog: Arc<PreparedCatalog>,
            id: String,
            composition: Composition,
            #[cfg(unix)]
            services_to_start: Vec<Arc<crate::app::bundle_runtime::NativeGeneration>>,
        }
        enum ResolvedSlot {
            Skipped(Arc<PreparedCatalog>),
            Failed(String),
            Staged(StagedBundle),
        }
        let mut resolved_slots = Vec::with_capacity(slots.len());
        for (slot, composed) in slots.into_iter().zip(composed_results) {
            match (slot, composed) {
                (BundleSlot::Skipped(catalog), _) => {
                    resolved_slots.push(ResolvedSlot::Skipped(catalog));
                }
                (BundleSlot::Active { catalog, id }, Some(Ok(composition))) => {
                    #[cfg(unix)]
                    let validation: Result<
                        Vec<Arc<crate::app::bundle_runtime::NativeGeneration>>,
                        CoreError,
                    > = (|| {
                        let providers = composition
                            .sources
                            .values()
                            .find_map(|source| source.native.as_ref()?.providers.as_ref());
                        let updated = if let Some(next) = providers
                            && !provider_candidates
                                .get(&id)
                                .is_some_and(|old| Arc::ptr_eq(old, next))
                        {
                            let mut updated = provider_candidates.clone();
                            updated.insert(id.clone(), Arc::clone(next));
                            crate::app::provider_kinds::ProviderKinds::from_bundles(
                                updated.clone(),
                            )
                            .map_err(|error| CoreError::Invalid(error.to_string()))?;
                            Some(updated)
                        } else {
                            None
                        };
                        let mut to_start = Vec::new();
                        for source in composition.sources.values() {
                            if let Some(native) = &source.native
                                && !previous_native
                                    .get(&id)
                                    .is_some_and(|old| Arc::ptr_eq(old, native))
                                && !native.services.is_empty()
                            {
                                to_start.push(Arc::clone(native));
                            }
                        }
                        if let Some(updated) = updated {
                            provider_candidates = updated;
                        } else if providers.is_none() {
                            provider_candidates.remove(&id);
                        }
                        Ok(to_start)
                    })();
                    #[cfg(unix)]
                    match validation {
                        Ok(services_to_start) => {
                            resolved_slots.push(ResolvedSlot::Staged(StagedBundle {
                                catalog,
                                id,
                                composition,
                                services_to_start,
                            }));
                        }
                        Err(error) => {
                            errors.push((id.clone(), error.to_string()));
                            resolved_slots.push(ResolvedSlot::Failed(id));
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        resolved_slots.push(ResolvedSlot::Staged(StagedBundle {
                            catalog,
                            id,
                            composition,
                        }));
                    }
                }
                (BundleSlot::Active { id, .. }, Some(Err(error))) => {
                    errors.push((id.clone(), error.to_string()));
                    resolved_slots.push(ResolvedSlot::Failed(id));
                }
                (BundleSlot::Active { id, .. }, None) => {
                    resolved_slots.push(ResolvedSlot::Failed(id));
                }
            }
        }

        // Start services across all newly-loaded bundles concurrently. Cached
        // service bundles on initial server startup may be deferred to a
        // background task so the HTTP listener binds immediately.
        #[cfg(unix)]
        let mut deferred_services = Vec::new();
        #[cfg(unix)]
        let service_results: Vec<Option<Result<(), CoreError>>> = {
            if defer_this_refresh {
                for slot in &mut resolved_slots {
                    if let ResolvedSlot::Staged(staged) = slot {
                        let mut eager = Vec::new();
                        for native in std::mem::take(&mut staged.services_to_start) {
                            if native.loaded.get_if_loaded().is_none() {
                                let (tx, rx) = tokio::sync::watch::channel(false);
                                native.loaded.set_services_ready_rx(rx);
                                deferred_services.push((native, tx));
                            } else {
                                eager.push(native);
                            }
                        }
                        staged.services_to_start = eager;
                    }
                }
            }
            let any_services = resolved_slots.iter().any(|slot| {
                matches!(slot, ResolvedSlot::Staged(staged) if !staged.services_to_start.is_empty())
            });
            if any_services {
                let _starting = StartingServices::new(&self.starting_services);
                let futures = resolved_slots.iter().map(|slot| async move {
                    match slot {
                        ResolvedSlot::Staged(staged) if !staged.services_to_start.is_empty() => {
                            for native in &staged.services_to_start {
                                if let Err(error) = native.start_services().await {
                                    return Some(Err(error));
                                }
                            }
                            Some(Ok(()))
                        }
                        _ => None,
                    }
                });
                futures::future::join_all(futures).await
            } else {
                vec![None; resolved_slots.len()]
            }
        };
        #[cfg(not(unix))]
        let service_results: Vec<Option<Result<(), CoreError>>> = vec![None; resolved_slots.len()];

        for (slot, service_result) in resolved_slots.into_iter().zip(service_results) {
            match (slot, service_result) {
                (ResolvedSlot::Skipped(catalog), _) => {
                    published.push(catalog);
                }
                (ResolvedSlot::Failed(id), _) => {
                    fallback_previous(&id, &previous, &self.sources, &mut published, &mut sources);
                }
                (ResolvedSlot::Staged(staged), Some(Err(error))) => {
                    errors.push((staged.id.clone(), error.to_string()));
                    fallback_previous(
                        &staged.id,
                        &previous,
                        &self.sources,
                        &mut published,
                        &mut sources,
                    );
                }
                (ResolvedSlot::Staged(staged), _) => {
                    sources.extend(staged.composition.sources);
                    published.push(staged.catalog);
                }
            }
        }
        let installed = published;
        let enabled = installed
            .iter()
            .map(Arc::as_ref)
            .filter(|catalog| {
                let id = &catalog.bundles()[0].identity().id;
                self.builtin_selection.is_enabled(id) && !disabled.contains(id)
            })
            .collect::<Vec<_>>();
        let (enabled, unsatisfied) = retain_satisfied(enabled);
        sources.retain(|(id, _), _| {
            enabled
                .iter()
                .any(|catalog| catalog.bundles()[0].identity().id == *id)
        });
        errors.extend(unsatisfied);
        let composition = Composition {
            bundles: Arc::new(
                BundleCatalog::from_verified_catalogs(&enabled).map_err(CoreError::bundle)?,
            ),
            sources,
            watched,
        };
        let static_sources = composition.runtime_sources();
        let agent_catalog = Arc::new(
            crate::engine::AgentCatalog::new(Arc::clone(&composition.bundles))
                .map_err(CoreError::bundle)?,
        );
        let providers = self.providers.get().and_then(Weak::upgrade);
        let provider_publication = if let Some(providers) = &providers {
            #[cfg(unix)]
            let bundles = composition
                .sources
                .iter()
                .filter_map(|((id, _), source)| {
                    Some((id.clone(), source.native.as_ref()?.providers.clone()?))
                })
                .collect::<BTreeMap<String, Arc<BundleKinds>>>();
            #[cfg(not(unix))]
            let bundles = BTreeMap::<String, Arc<BundleKinds>>::new();
            providers.prepare_bundle_publication(bundles).await?
        } else {
            None
        };
        let mut routes_published = false;
        runtime
            .refresh_prepared(
                |candidate| {
                    candidate.replace_catalog(Arc::clone(&agent_catalog));
                    candidate.replace_sources_of_kind(RuntimeSourceKind::Bundle, static_sources)
                },
                || {
                    #[cfg(unix)]
                    if let (Some(engine), Some(host)) = (&engine, self.host_runtime()) {
                        let generations = composition
                            .sources
                            .values()
                            .filter_map(|source| source.native.as_ref())
                            .collect::<Vec<_>>();
                        let reducers = generations
                            .iter()
                            .filter_map(|native| native.reducer.clone())
                            .collect::<Vec<_>>();
                        let old_reducers = previous_native
                            .values()
                            .filter_map(|native| native.reducer.as_ref())
                            .collect::<Vec<_>>();
                        let publication_error = |error: &dyn std::fmt::Display| {
                            crate::engine::RuntimeRefreshError::InvalidCandidate(error.to_string())
                        };
                        if reducers.len() != old_reducers.len()
                            || reducers
                                .iter()
                                .zip(old_reducers)
                                .any(|(new, old)| !Arc::ptr_eq(new, old))
                        {
                            engine
                                .store()
                                .set_stateful_reducers(reducers)
                                .map_err(|error| publication_error(&error))?;
                        }
                        for (id, old) in &previous_native {
                            if let Some(instance) = &old.governor
                                && !composition.sources.iter().any(|(key, source)| {
                                    &key.0 == id
                                        && source
                                            .native
                                            .as_ref()
                                            .is_some_and(|new| Arc::ptr_eq(old, new))
                                })
                            {
                                instance.retire();
                            }
                        }
                        host.governor()
                            .retain_owner(&composition.bundles)
                            .map_err(|error| publication_error(&error))?;
                        for native in generations {
                            if let Some(instance) = &native.governor {
                                host.governor()
                                    .publish(instance)
                                    .map_err(|error| publication_error(&error))?;
                            }
                        }
                    }
                    if let Some(publication) = &provider_publication {
                        publication.publish();
                        routes_published = true;
                    }
                    Ok(())
                },
            )
            .map_err(CoreError::runtime_refresh)?;
        // At startup, a rejected source can remove a preloaded provider even
        // when the runtime catalog is unchanged.
        if !routes_published && let Some(publication) = &provider_publication {
            publication.publish();
        }
        runtime.set_known_bundle_tools(known_tools);
        self.sources
            .commit_base(composition.sources, &runtime.scope_keys());
        #[cfg(unix)]
        if !deferred_services.is_empty() {
            self.pending_deferred_services
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(deferred_services);
        }
        *watched_configs = composition.watched;
        {
            let mut base = self
                .base
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *base = Arc::new(BaseCatalogs {
                revision: base.revision + 1,
                installed,
                disabled,
                unreadable_errors: errors.clone(),
            });
        }
        self.sources.lock().startup_provider_kinds.take();
        self.initialized.store(true, Ordering::Release);
        // Advance even when rows were skipped, so the warning is reported once
        // per generation instead of on every root binding.
        *applied_generation = registry_generation.unwrap_or(0);
        if errors.is_empty() {
            Ok(true)
        } else {
            Err(CoreError::BundleRefresh(errors))
        }
    }
}

#[cfg(unix)]
struct StartingServices<'a>(&'a AtomicBool);

#[cfg(unix)]
impl<'a> StartingServices<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

#[cfg(unix)]
impl Drop for StartingServices<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl RuntimeCatalogRefresh for InstalledBundleRefresh {
    fn refresh_if_changed<'a>(
        &'a self,
        runtime: &'a RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(InstalledBundleRefresh::refresh_if_changed(self, runtime))
    }

    fn refresh_explicit<'a>(
        &'a self,
        runtime: &'a RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async move {
            // Retry failed sources even when their inputs have not changed.
            if !self.base_catalogs().unreadable_errors.is_empty() {
                self.initialized.store(false, Ordering::Release);
            }
            let changed = self.refresh(runtime, true, true).await?;
            let base = self.base_catalogs();
            if base.unreadable_errors.is_empty() {
                Ok(changed)
            } else {
                Err(CoreError::BundleRefresh(base.unreadable_errors.clone()))
            }
        })
    }

    fn diagnostics<'a>(
        &'a self,
        _scope: &'a crate::engine::CatalogScope,
    ) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move { InstalledBundleRefresh::diagnostics(self) })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    #[ignore = "serial release baseline"]
    async fn read_in_code_installed_refresh() {
        use crate::app::read_in_code_tests::{refresh_batch, runtime};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.sqlite3");
        BundleRegistry::connect(path.to_str().unwrap())
            .await
            .unwrap();
        let refresh =
            InstalledBundleRefresh::new(path).with_config_file(dir.path().join("config.toml"));
        let runtime = runtime();
        refresh.refresh_scoped(&runtime, true, false).await.unwrap();
        for sample in 0..5 {
            for concurrency in [1, 8, 32] {
                refresh_batch("installed", sample, concurrency, async || {
                    assert!(!refresh.refresh_scoped(&runtime, true, false).await.unwrap());
                })
                .await;
            }
        }
    }

    #[tokio::test]
    async fn readers_share_one_load_per_registry_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.sqlite3");
        let registry = BundleRegistry::connect(path.to_str().unwrap())
            .await
            .unwrap();
        let install = async |id: &str| {
            let prepared = catalog(id, "");
            registry
                .install(
                    &[],
                    crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
                    crate::app::bundle_registry::BundleInstallCandidate {
                        source_digest: [0; 32],
                        prepared_digest: prepared.digest().to_string(),
                        prepared_bytes: prepared.bytes().to_vec(),
                        installed_at: 1,
                    },
                )
                .await
                .unwrap();
        };
        let selection = crate::bundle::BuiltinBundleSelection::default();
        let resolve = async || {
            resolve_active_bundles_at(&selection, false, &path)
                .await
                .unwrap()
                .installed
        };
        install("test/one").await;
        let first = resolve().await;
        let again = resolve().await;
        assert!(std::ptr::eq(&first[0].bundles()[0], &again[0].bundles()[0]));
        assert!(first[0].bytes().is_empty());

        install("test/two").await;
        let next = resolve().await;
        assert_eq!(
            ids(&next.iter().collect::<Vec<_>>()),
            ["test/one", "test/two"]
        );
        assert!(!std::ptr::eq(&first[0].bundles()[0], &next[0].bundles()[0]));
    }

    #[tokio::test]
    async fn refresh_rejects_a_provider_without_a_loadable_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.sqlite3");
        let refresh = InstalledBundleRefresh::new(path.clone())
            .with_config_file(dir.path().join("config.toml"));
        let runtime = crate::app::read_in_code_tests::runtime();
        assert!(refresh.refresh_if_changed(&runtime).await.unwrap());
        let registry = BundleRegistry::connect(path.to_str().unwrap())
            .await
            .unwrap();
        let id = "test/oauth-provider";
        let prepared = crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            id,
            vec![
                crate::bundle::SourceFile::new(
                    "bundle.yaml",
                    r#"kind: Bundle
schema_version: 2
identity: { id: test/oauth-provider, version: 1.0.0, publisher: test }
runtime:
  kind: native
  abi_version: 3
  library: libprovider.so
  capabilities: [providers]
  required_interfaces:
    - { interface_id: 203, min_revision: 2 }
"#,
                ),
                crate::bundle::SourceFile::new("libprovider.so", b"provider-loader-fixture"),
            ],
        ))
        .unwrap();
        registry
            .install(
                &[],
                crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
                crate::app::bundle_registry::BundleInstallCandidate {
                    source_digest: [0; 32],
                    prepared_digest: prepared.digest().to_owned(),
                    prepared_bytes: prepared.bytes().to_vec(),
                    installed_at: 1,
                },
            )
            .await
            .unwrap();
        let error = refresh.refresh_if_changed(&runtime).await.unwrap_err();
        assert!(matches!(error, CoreError::BundleRefresh(ref errors) if errors[0].0 == id));
        assert!(
            runtime
                .published_bundle_sources()
                .iter()
                .all(|source| source.id().configured_id() != id)
        );
    }

    fn catalog(id: &str, body: &str) -> PreparedCatalog {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, version: 1.0.0, publisher: acme }}\n{body}"
        );
        crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            id,
            vec![crate::bundle::SourceFile::new("bundle.yaml", manifest)],
        ))
        .unwrap_or_else(|error| panic!("prepare {id}: {error}"))
    }

    fn ids(kept: &[&PreparedCatalog]) -> Vec<String> {
        kept.iter()
            .map(|catalog| catalog.bundles()[0].identity().id.clone())
            .collect()
    }

    #[test]
    fn third_party_bundles_missing_a_prerequisite_are_dropped_to_a_fixpoint() {
        let base = catalog("acme/base", "");
        let top = catalog("acme/top", "requires: [acme/middle]\n");
        let middle = catalog("acme/middle", "requires: [acme/absent]\n");
        let ok = catalog("acme/ok", "requires: [acme/base]\n");
        let (kept, warnings) = retain_satisfied(vec![&top, &ok, &middle, &base]);
        assert_eq!(ids(&kept), ["acme/ok", "acme/base"]);
        assert_eq!(
            warnings
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            ["acme/middle", "acme/top"]
        );
        assert!(warnings[0].1.contains("`acme/absent`"), "{warnings:?}");
    }

    #[test]
    fn overriders_satisfy_their_target() {
        let user = catalog("acme/user", "requires: [acme/target]\n");
        let replacement = catalog("acme/replacement", "overrides: acme/target\n");
        let (kept, warnings) = retain_satisfied(vec![&user, &replacement]);
        assert_eq!(ids(&kept), ["acme/user", "acme/replacement"]);
        assert!(warnings.is_empty());
    }
}
