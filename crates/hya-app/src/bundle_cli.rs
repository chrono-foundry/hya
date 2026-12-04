//! The `hya` CLI commands that enabled bundles contribute (ADR-0040), plus
//! lightweight read-only execution for `database: read` Global native API
//! routes without starting `SessionEngine`, native services, provider cdylibs,
//! or the `code-mode` Bun subprocess.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use async_trait::async_trait;
use hya_bundle::{
    ApiScope, BuiltinBundleSelection, Bundle, BundleCatalog, CliCommand, PreparedAgent,
    PreparedCatalog, PreparedRuntimeKind,
};
use hya_proto::{AgentName, SessionId};
use hya_tool::host_runtime::{
    BundleCatalogSummary, HostBundleStorage, HostCatalogReader, HostError, HostEventBus,
    HostExtensionRegistry, HostModelCaller, HostRuntime, HostSessionStore, HostTurnRunner,
    NativeBundleApiReply, ScopeCatalogSnapshot,
};
use hya_tool::{AgentDef, SkillCatalogEntry};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::bundle_registry::{BundleCliCacheEntry, BundleRegistry};
use crate::installed_bundle_refresh::{
    ActiveBundles, bundle_registry_path, resolve_active_bundles, retain_satisfied,
};

/// One bundle's CLI contribution.
#[derive(Clone, Debug)]
pub struct CliContribution {
    /// Contributing bundle id.
    pub bundle: String,
    /// The declared command.
    pub command: CliCommand,
}

/// The CLI commands contributed by selected user-installed bundles.
///
/// # Errors
/// The registry fails to load or the runtime selection is invalid.
pub async fn cli_contributions(bare: bool, pure: bool) -> anyhow::Result<Vec<CliContribution>> {
    cli_contributions_for(bare, None, pure).await
}

/// [`cli_contributions`] with an explicit `--bundles <SPEC>` override.
///
/// Precedence matches [`crate::builtin_selection_for`], except malformed
/// `config.toml` falls back to the default selection so `hya --help` and read-only
/// inspection keep working. Explicit `--bundles` or `HYA_BUILTIN_BUNDLES`
/// syntax errors are still returned so typos surface immediately.
///
/// # Errors
/// The selection is invalid or the registry fails to load.
pub async fn cli_contributions_for(
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<Vec<CliContribution>> {
    // Let clap report the `--bare` vs `--bundles` conflict cleanly.
    if bare && bundles.is_some() {
        return Ok(Vec::new());
    }
    let selection = resolve_cli_selection(bare, bundles)?;
    if pure || selection.is_bare() {
        return Ok(Vec::new());
    }
    let registry_path = bundle_registry_path();
    if !registry_path.is_file() {
        return Ok(Vec::new());
    }
    let registry = BundleRegistry::connect(&registry_path.to_string_lossy())
        .await
        .context("open bundle registry for CLI contributions")?;
    let disabled = registry
        .disabled_bundle_ids()
        .await
        .context("read disabled bundle ids for CLI contributions")?;
    let all_entries = registry
        .verified_cli_entries()
        .await
        .context("read verified bundle CLI contributions")?;
    let enabled: Vec<&BundleCliCacheEntry> = all_entries
        .iter()
        .filter(|entry| {
            selection.is_enabled(&entry.bundle_id) && !disabled.contains(&entry.bundle_id)
        })
        .collect();
    let satisfied = retain_satisfied_cli_entries(enabled);
    Ok(satisfied
        .into_iter()
        .flat_map(|entry| {
            entry.cli.iter().map(|command| CliContribution {
                bundle: entry.bundle_id.clone(),
                command: command.clone(),
            })
        })
        .collect())
}

fn retain_satisfied_cli_entries(
    mut entries: Vec<&BundleCliCacheEntry>,
) -> Vec<&BundleCliCacheEntry> {
    loop {
        let present: BTreeSet<&str> = entries
            .iter()
            .copied()
            .flat_map(|entry| [Some(entry.bundle_id.as_str()), entry.overrides.as_deref()])
            .flatten()
            .collect();
        let before = entries.len();
        entries.retain(|entry| {
            entry
                .requires
                .iter()
                .all(|required| present.contains(required.as_str()))
        });
        if entries.len() == before {
            return entries;
        }
    }
}

fn resolve_cli_selection(
    bare: bool,
    bundles: Option<&str>,
) -> anyhow::Result<BuiltinBundleSelection> {
    if bare {
        return Ok(BuiltinBundleSelection::bare());
    }
    if let Some(spec) = bundles {
        return BuiltinBundleSelection::parse_spec(spec).map_err(Into::into);
    }
    if let Some(spec) = crate::runtime::env_builtin_bundles() {
        return BuiltinBundleSelection::parse_spec(&spec)
            .with_context(|| format!("parse {}={spec:?}", hya_bundle::BUILTIN_BUNDLES_ENV));
    }
    // CLI subcommand discovery (`hya --help`, read-only `hya workflow info`)
    // must keep working even when `config.toml` is malformed; runtime and
    // provider/OAuth commands surface `configured_builtin_bundles()` errors.
    Ok(crate::config::configured_builtin_bundles().unwrap_or_default())
}

#[cfg(test)]
fn contributions_of(active: &ActiveBundles) -> Vec<CliContribution> {
    active
        .installed
        .iter()
        .flat_map(PreparedCatalog::bundles)
        .flat_map(|bundle| {
            bundle.cli().iter().map(|command| CliContribution {
                bundle: bundle.identity().id.clone(),
                command: command.clone(),
            })
        })
        .collect()
}

/// Invoke a Global native `BundleApi` endpoint for a `database: read` CLI
/// route without starting `SessionEngine`, native services, provider cdylibs,
/// or the `code-mode` subprocess.
///
/// Returns `Ok(None)` when the target bundle is not a native bundle
/// (for example a JS bundle whose `database: read` route needs the offline
/// runtime fallback).
///
/// # Errors
/// Active bundle resolution, native library loading, endpoint lookup, or the
/// handler invocation fails.
pub async fn invoke_read_only_bundle_api(
    bundle_id: &str,
    api_id: &str,
    body: Value,
    cwd: PathBuf,
    project_roots: Vec<PathBuf>,
    bare: bool,
    pure: bool,
) -> anyhow::Result<Option<NativeBundleApiReply>> {
    invoke_read_only_bundle_api_for(
        bundle_id,
        api_id,
        body,
        cwd,
        project_roots,
        bare,
        None,
        pure,
    )
    .await
}

/// [`invoke_read_only_bundle_api`] with an explicit `--bundles <SPEC>` override.
///
/// # Errors
/// Selection parsing, active bundle resolution, native library loading,
/// endpoint lookup, or the handler invocation fails.
#[allow(clippy::too_many_arguments)]
pub async fn invoke_read_only_bundle_api_for(
    bundle_id: &str,
    api_id: &str,
    body: Value,
    cwd: PathBuf,
    project_roots: Vec<PathBuf>,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<Option<NativeBundleApiReply>> {
    invoke_offline_bundle_api(
        bundle_id,
        api_id,
        body,
        cwd,
        project_roots,
        bare,
        bundles,
        pure,
        true,
    )
    .await
}

/// Dispatch a native v3 API command declared with `database: false`.
/// Session endpoints and other runtimes use the normal in-memory dispatch path.
///
/// # Errors
/// Active bundle resolution, native library loading, or endpoint invocation fails.
pub async fn invoke_stateless_bundle_api_for(
    bundle_id: &str,
    api_id: &str,
    body: Value,
    cwd: PathBuf,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<Option<NativeBundleApiReply>> {
    invoke_offline_bundle_api(
        bundle_id,
        api_id,
        body,
        cwd,
        Vec::new(),
        bare,
        bundles,
        pure,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn invoke_offline_bundle_api(
    bundle_id: &str,
    api_id: &str,
    body: Value,
    cwd: PathBuf,
    project_roots: Vec<PathBuf>,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
    read_only: bool,
) -> anyhow::Result<Option<NativeBundleApiReply>> {
    // Read-only catalog inspection must remain usable even when runtime
    // `config.toml` is malformed, while explicit `--bundles`/`HYA_BUILTIN_BUNDLES`
    // errors still surface.
    let selection = resolve_cli_selection(bare, bundles)?;
    let active = resolve_active_bundles(&selection, pure)
        .await
        .context("resolve active bundles for offline CLI command")?;

    let target_bundle = active
        .installed
        .iter()
        .flat_map(PreparedCatalog::bundles)
        .find(|bundle| bundle.identity().id == bundle_id)
        .with_context(|| format!("bundle `{bundle_id}` is not active"))?;

    let Some(runtime) = target_bundle
        .runtime()
        .filter(|rt| rt.kind == PreparedRuntimeKind::Native)
    else {
        return Ok(None);
    };
    hya_bundle::require_native_abi(bundle_id, runtime.abi_version)?;

    let snapshot =
        build_read_only_scope_snapshot(&active, &cwd, &project_roots, pure || selection.is_bare())?;
    let host_runtime: Arc<dyn HostRuntime> = Arc::new(ReadOnlyCliHostRuntime {
        noop: hya_tool_loader::noop_host_runtime(),
        config_file: crate::config::active_config_path(),
        snapshot,
    });

    #[cfg(unix)]
    {
        let loaded = crate::native_v3::load_read_only(target_bundle, host_runtime)?;
        let result = invoke_v3_global(target_bundle, &loaded, api_id, body, !read_only).await;
        loaded.shutdown().await;
        result
    }
    #[cfg(not(unix))]
    {
        hya_tool_loader::load_bundle_v3(target_bundle)?;
        unreachable!("the loader requires Unix");
    }
}

#[cfg(unix)]
async fn invoke_v3_global(
    bundle: &Bundle,
    loaded: &hya_tool_loader::LoadedV3,
    api_id: &str,
    body: Value,
    stateless: bool,
) -> anyhow::Result<Option<NativeBundleApiReply>> {
    let bundle_id = &bundle.identity().id;
    let missing = || format!("bundle `{bundle_id}` serves no API endpoint `{api_id}`");
    let (apis, provider) = crate::native_v3::apis(bundle, loaded)?.with_context(missing)?;
    let source = hya_engine::SourceApis::from_provider(apis, provider);
    let endpoint = source
        .apis()
        .iter()
        .find(|endpoint| endpoint.id == api_id)
        .with_context(missing)?;
    if endpoint.scope != ApiScope::Global {
        if stateless {
            return Ok(None);
        }
        anyhow::bail!("database: read route `{bundle_id}` `{api_id}` must be Global-scoped");
    }
    let reply = source
        .invoke(hya_engine::BundleApiCall {
            bundle: bundle_id.clone(),
            method: endpoint.method,
            session: None,
            path: endpoint.path.as_str().into(),
            query: BTreeMap::new(),
            body,
        })
        .await?;
    Ok(Some(NativeBundleApiReply {
        status: reply.status,
        body: reply.body,
    }))
}

/// Assemble a read-only [`ScopeCatalogSnapshot`] for `(cwd, project_roots)`
/// honoring `selection` (`bundles.builtin`), installed bundles, project bundles
/// (unless `pure`), shadowing rules, and load diagnostics — without starting
/// `SessionEngine`, plugins, MCP servers, or native services.
fn build_read_only_scope_snapshot(
    active: &ActiveBundles,
    cwd: &Path,
    project_roots: &[PathBuf],
    pure: bool,
) -> anyhow::Result<ScopeCatalogSnapshot> {
    let mut diagnostics: Vec<String> = active
        .unreadable
        .iter()
        .map(|(id, error)| format!("installed bundle {id}: {error}"))
        .collect();

    let permissions =
        crate::config::PermissionsStore::open(crate::config::active_permissions_path()?)?
            .snapshot();
    let trust = crate::config::permissions_file::runtime_roots_trust(&permissions, project_roots);
    anyhow::ensure!(
        !trust.has_blocked && !crate::config::permissions_file::path_is_blocked(&permissions, cwd)?,
        "project trust is set to none in permissions.toml; run `hya trust <path> limited|all` to allow opening"
    );
    let workdir =
        hya_engine::catalog_scope::trusted_workdir(cwd, project_roots, &trust.trusted_all_roots)
            .then_some(cwd);
    let trusted_dirs =
        hya_engine::catalog_scope::inert_catalog_dirs(workdir, &trust.trusted_all_roots);

    let mut project_catalogs: Vec<PreparedCatalog> = Vec::new();
    if !pure {
        let mut seen_ids = BTreeSet::new();
        let mut seen_namespaces = BTreeSet::new();
        for root in &trust.trusted_all_roots {
            let bundles_dir = match crate::project_bundles::contained_bundle_root(root) {
                Ok(Some(directory)) => directory,
                Ok(None) => continue,
                Err(error) => {
                    diagnostics.push(format!("project bundle root {}: {error}", root.display()));
                    continue;
                }
            };
            let entries = match std::fs::read_dir(&bundles_dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    diagnostics.push(format!(
                        "project bundle {}: read directory: {error}",
                        bundles_dir.display()
                    ));
                    continue;
                }
            };
            let mut dirs = Vec::new();
            for entry in entries {
                match entry {
                    Ok(entry) if entry.file_type().is_ok_and(|ty| ty.is_dir()) => {
                        dirs.push(entry.path())
                    }
                    Ok(_) => {}
                    Err(error) => {
                        diagnostics.push(format!(
                            "project bundle {}: read directory entry: {error}",
                            bundles_dir.display()
                        ));
                    }
                }
            }
            dirs.sort();
            for dir in dirs {
                let declared_id = if crate::project_bundles::bundle_manifests_are_local(&dir) {
                    hya_bundle::read_bundle_identity_via_hook(&dir)
                        .ok()
                        .map(|(id, _)| id)
                } else {
                    None
                };
                if declared_id
                    .as_deref()
                    .is_some_and(|id| active.disabled.contains(id))
                {
                    continue;
                }
                let prepared = crate::project_bundles::directory_source(&dir)
                    .map_err(|error| error.to_string())
                    .and_then(|source| {
                        let source = source.ok_or_else(|| {
                            format!(
                                "project bundle {} has no bundle.yaml or bundle.hya.md",
                                dir.display()
                            )
                        })?;
                        let catalog = hya_bundle::prepare_source_via_hook(source)
                            .map_err(|e| e.to_string())?;
                        if catalog.bundles().len() != 1 {
                            return Err(format!(
                                "project bundle {} must prepare to exactly one bundle",
                                dir.display()
                            ));
                        }
                        Ok(catalog)
                    });
                match prepared {
                    Ok(catalog) => {
                        let bundle = &catalog.bundles()[0];
                        let id = bundle.identity().id.clone();
                        let namespace = bundle.namespace().to_string();
                        if active.disabled.contains(&id) {
                            continue;
                        }
                        if seen_ids.contains(&id) || seen_namespaces.contains(&namespace) {
                            continue;
                        }
                        seen_ids.insert(id);
                        seen_namespaces.insert(namespace);
                        project_catalogs.push(catalog);
                    }
                    Err(error) => {
                        diagnostics.push(format!("project bundle {}: {error}", dir.display()));
                    }
                }
            }
        }
    }

    // Project bundles take precedence over installed bundles.
    let project_bundles: Vec<&Bundle> = project_catalogs
        .iter()
        .map(|catalog| &catalog.bundles()[0])
        .collect();
    let mut third_party_refs: Vec<&PreparedCatalog> = Vec::new();
    for catalog in &active.installed {
        let bundle = &catalog.bundles()[0];
        let shadowed_by_project = project_bundles.iter().any(|project| {
            project.identity().id == bundle.identity().id
                || project.namespace() == bundle.namespace()
        });
        if !shadowed_by_project {
            third_party_refs.push(catalog);
        }
    }
    third_party_refs.extend(project_catalogs.iter());
    let (catalog_refs, unsatisfied) = retain_satisfied(third_party_refs);
    for (_, warning) in unsatisfied {
        diagnostics.push(warning);
    }

    let bundle_catalog = BundleCatalog::from_verified_catalogs(&catalog_refs)
        .context("build read-only scope bundle catalog")?;
    let mut hasher = Sha256::new();
    hasher.update(b"hya.read-only-cli-scope/v1\0");
    for root in &trusted_dirs {
        hasher.update(root.as_os_str().as_encoded_bytes());
        hasher.update(b"\0");
    }
    let bundles: Vec<Bundle> = bundle_catalog
        .bundles()
        .iter()
        .map(|bundle| {
            hasher.update(bundle.identity().id.as_bytes());
            hasher.update(b"=");
            hasher.update(bundle.digest().as_bytes());
            hasher.update(b"\0");
            (**bundle).clone()
        })
        .collect();
    let digest = hasher.finalize();
    let mut runtime_fingerprint = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(runtime_fingerprint, "{byte:02x}");
    }

    Ok(ScopeCatalogSnapshot {
        workdir: cwd.to_path_buf(),
        project_roots: trusted_dirs.into_iter().map(Path::to_path_buf).collect(),
        bundles,
        runtime_fingerprint,
        diagnostics,
    })
}

/// Minimal read-only [`HostRuntime`] backing `database: read` native CLI
/// commands without booting `SessionEngine` or starting any `NativeService`.
struct ReadOnlyCliHostRuntime {
    noop: Arc<dyn HostRuntime>,
    config_file: PathBuf,
    snapshot: ScopeCatalogSnapshot,
}

impl HostRuntime for ReadOnlyCliHostRuntime {
    fn session_store(&self) -> &dyn HostSessionStore {
        self.noop.session_store()
    }

    fn bundle_storage(&self) -> &dyn HostBundleStorage {
        self.noop.bundle_storage()
    }

    fn turn_runner(&self) -> &dyn HostTurnRunner {
        self.noop.turn_runner()
    }

    fn model_caller(&self) -> &dyn HostModelCaller {
        self.noop.model_caller()
    }

    fn event_bus(&self) -> &dyn HostEventBus {
        self.noop.event_bus()
    }

    fn catalog_reader(&self) -> &dyn HostCatalogReader {
        self
    }

    fn extension_registry(&self) -> &dyn HostExtensionRegistry {
        self.noop.extension_registry()
    }
}

#[async_trait]
impl HostCatalogReader for ReadOnlyCliHostRuntime {
    async fn list_agents(&self, session: Option<SessionId>) -> Result<Vec<AgentDef>, HostError> {
        self.noop.catalog_reader().list_agents(session).await
    }

    async fn get_agent(
        &self,
        name: &AgentName,
        session: Option<SessionId>,
    ) -> Result<Option<PreparedAgent>, HostError> {
        self.noop.catalog_reader().get_agent(name, session).await
    }

    async fn list_skills(
        &self,
        session: Option<SessionId>,
    ) -> Result<Vec<SkillCatalogEntry>, HostError> {
        self.noop.catalog_reader().list_skills(session).await
    }

    async fn list_bundles(&self) -> Result<Vec<BundleCatalogSummary>, HostError> {
        Ok(self
            .snapshot
            .bundles
            .iter()
            .map(|bundle| BundleCatalogSummary {
                identity: bundle.identity().clone(),
                enabled: true,
                description: None,
            })
            .collect())
    }

    async fn get_bundle(&self, id: &str) -> Result<Option<Bundle>, HostError> {
        Ok(self
            .snapshot
            .bundles
            .iter()
            .find(|bundle| bundle.identity().id == id)
            .cloned())
    }

    async fn bundle_config(&self, bundle_id: &str) -> Result<Value, HostError> {
        crate::bundle_config::BundleConfigResolver::new(
            self.config_file.clone(),
            Default::default(),
        )
        .read(bundle_id)
        .map_err(|error| HostError::InvalidInput(format!("{error:#}")))
    }

    async fn global_config(&self) -> Result<Value, HostError> {
        Ok(Value::Null)
    }

    async fn resolve_scope_catalog(
        &self,
        _session: Option<SessionId>,
        _directory: Option<&Path>,
    ) -> Result<ScopeCatalogSnapshot, HostError> {
        Ok(self.snapshot.clone())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::installed_bundle_refresh::resolve_active_bundles_from;
    use hya_bundle::{BundleSource, SourceFile};

    fn prepare(yaml: &str) -> PreparedCatalog {
        let mut files = vec![SourceFile::new("bundle.yaml", yaml.as_bytes().to_vec())];
        if yaml.contains("kind: native") {
            files.push(SourceFile::new(
                "native/Cargo.toml",
                b"[package]\nname = \"p\"\n".to_vec(),
            ));
        }
        hya_bundle_prepare::prepare_package(BundleSource::new("test-bundle", files)).unwrap()
    }

    #[test]
    fn installed_bundle_cli_is_driven_by_its_manifest() {
        let selection = BuiltinBundleSelection::full();

        // The installed manifest supplies the `goal` command.
        let replacement_goal = prepare(
            "kind: Bundle\nschema_version: 2\nidentity: { id: hya/goal, version: 9.0.0, publisher: local }\nnamespace: goal\nruntime: { kind: native, abi_version: 3, crate_dir: native, capabilities: [drivers] }\ncli:\n  - { name: goal, driver: custom-goal }\n",
        );
        let active =
            resolve_active_bundles_from(&selection, vec![replacement_goal], BTreeSet::new());
        let contribs = contributions_of(&active);
        let goals: Vec<_> = contribs
            .iter()
            .filter(|c| c.command.name == "goal" && c.command.parent.is_empty())
            .collect();
        assert_eq!(goals.len(), 1);
        assert_eq!(goals[0].bundle, "hya/goal");
        assert_eq!(goals[0].command.driver.as_deref(), Some("custom-goal"));

        // An installed bundle without a CLI declaration contributes no `goal` command.
        let silent_goal = prepare(
            "kind: Bundle\nschema_version: 2\nidentity: { id: hya/goal, version: 9.0.0, publisher: local }\nnamespace: goal\n",
        );
        let active = resolve_active_bundles_from(&selection, vec![silent_goal], BTreeSet::new());
        let contribs = contributions_of(&active);
        assert!(
            contribs
                .iter()
                .all(|c| !(c.command.name == "goal" && c.command.parent.is_empty())),
            "no bundle declares a `goal` command: {contribs:?}"
        );

        // A third-party bundle can contribute a workflow command.
        let override_workflow = prepare(
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/my-workflow, version: 1.0.0, publisher: acme }\noverrides: hya/workflow\nruntime: { kind: native, abi_version: 3, crate_dir: native, capabilities: [apis] }\ncli:\n  - { name: workflow, api: custom_wf }\n",
        );
        let active =
            resolve_active_bundles_from(&selection, vec![override_workflow], BTreeSet::new());
        let contribs = contributions_of(&active);
        let wf_cmds: Vec<_> = contribs
            .iter()
            .filter(|c| c.command.name == "workflow")
            .collect();
        assert_eq!(wf_cmds.len(), 1);
        assert_eq!(wf_cmds[0].bundle, "acme/my-workflow");
        assert_eq!(wf_cmds[0].command.api.as_deref(), Some("custom_wf"));
    }
}
