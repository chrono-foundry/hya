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
use hya_runtime_abi::{
    BundleCatalogSummary, HostBundleStorage, HostCatalogReader, HostError, HostEventBus,
    HostExtensionRegistry, HostModelCaller, HostRuntime, HostSessionStore, HostTurnRunner,
    NativeBundleApiReply, NativeBundleApiRequest, ScopeCatalogSnapshot,
};
use hya_tool::{AgentDef, SkillCatalogEntry};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::installed_bundle_refresh::{
    ActiveBundles, composes_into_catalog, is_shadowed_by, resolve_active_bundles, retain_satisfied,
};

/// One bundle's CLI contribution.
#[derive(Clone, Debug)]
pub struct CliContribution {
    /// Contributing bundle id.
    pub bundle: String,
    /// The declared command.
    pub command: CliCommand,
}

/// The CLI contributions of the active bundles: unshadowed enabled first-party
/// bundles (none with `bare`) and, unless `pure`, enabled satisfied installed
/// bundles, after applying installed-over-first-party shadowing.
///
/// # Errors
/// A first-party bundle or the installed registry fails to load, or an explicit
/// `HYA_BUILTIN_BUNDLES` specification is invalid.
pub async fn cli_contributions(bare: bool, pure: bool) -> anyhow::Result<Vec<CliContribution>> {
    cli_contributions_for(bare, None, pure).await
}

/// [`cli_contributions`] with an explicit `--bundles <SPEC>` override.
///
/// Precedence matches [`crate::builtin_selection_for`], except malformed
/// `config.toml` falls back to default built-ins so `hya --help` and read-only
/// inspection keep working. Explicit `--bundles` or `HYA_BUILTIN_BUNDLES`
/// syntax errors are still returned so typos surface immediately.
///
/// # Errors
/// A `--bundles` / `HYA_BUILTIN_BUNDLES` specification is invalid, or a
/// first-party bundle or the installed registry fails to load.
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
    let active = resolve_active_bundles(&selection, pure)
        .await
        .context("resolve active bundle CLI contributions")?;
    Ok(contributions_of(&active))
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

fn contributions_of(active: &ActiveBundles) -> Vec<CliContribution> {
    active
        .first_party
        .iter()
        .map(|(_, catalog)| *catalog)
        .chain(active.installed.iter())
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
/// Returns `Ok(None)` when the target bundle is not a native ABI v2 bundle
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
    // Read-only catalog inspection must remain usable even when runtime
    // `config.toml` is malformed, while explicit `--bundles`/`HYA_BUILTIN_BUNDLES`
    // errors still surface.
    let selection = resolve_cli_selection(bare, bundles)?;
    let active = resolve_active_bundles(&selection, pure)
        .await
        .context("resolve active bundles for read-only CLI command")?;

    // Resolve the target bundle: installed replacement wins over first-party.
    let installed_target = active
        .installed
        .iter()
        .find(|catalog| catalog.bundles()[0].identity().id == bundle_id);
    let first_party_target = if installed_target.is_none() {
        active
            .first_party
            .iter()
            .find(|(id, _)| *id == bundle_id)
            .copied()
    } else {
        None
    };

    let target_bundle = installed_target
        .map(|catalog| &catalog.bundles()[0])
        .or_else(|| first_party_target.map(|(_, catalog)| &catalog.bundles()[0]))
        .with_context(|| format!("bundle `{bundle_id}` is not active"))?;

    let is_native_v2 = target_bundle
        .runtime()
        .is_some_and(|rt| rt.kind == PreparedRuntimeKind::Native && rt.abi_version == Some(2));
    if !is_native_v2 {
        return Ok(None);
    }

    let snapshot = build_read_only_scope_snapshot(&selection, &active, &cwd, &project_roots, pure)?;
    let host_runtime: Arc<dyn HostRuntime> = Arc::new(ReadOnlyCliHostRuntime {
        noop: hya_tool_loader::noop_host_runtime(),
        config_file: crate::config::active_config_path(),
        snapshot,
    });

    let regs = if let Some(catalog) = installed_target {
        hya_tool_loader::load_installed_native_bundle(
            &hya_tool::ToolRegistry::default(),
            &catalog.bundles()[0],
            Arc::clone(&host_runtime),
        )
        .map_err(anyhow::Error::msg)?
    } else if let Some((fp_id, _)) = first_party_target {
        let mut loaded = hya_tool_loader::load_native_bundles(
            &hya_tool::ToolRegistry::default(),
            &[fp_id],
            Arc::clone(&host_runtime),
        )
        .map_err(|error| anyhow::anyhow!("load native bundle `{fp_id}`: {error}"))?;
        loaded
            .pop()
            .map(|(_, regs)| regs)
            .with_context(|| format!("native bundle `{fp_id}` returned no registrations"))?
    } else {
        anyhow::bail!("bundle `{bundle_id}` is not active");
    };

    let (handler, endpoint) = regs
        .api_handlers
        .into_iter()
        .find_map(|handler| {
            let endpoint = handler
                .endpoints()
                .iter()
                .find(|ep| ep.id == api_id)
                .cloned()?;
            Some((handler, endpoint))
        })
        .with_context(|| format!("bundle `{bundle_id}` serves no API endpoint `{api_id}`"))?;

    anyhow::ensure!(
        endpoint.scope == ApiScope::Global,
        "read-only CLI route `{bundle_id}` `{api_id}` must be Global-scoped"
    );

    let reply = handler
        .handle(NativeBundleApiRequest {
            api: endpoint.id,
            method: endpoint.method,
            scope: endpoint.scope,
            path: endpoint.path,
            path_params: BTreeMap::new(),
            query: BTreeMap::new(),
            body,
            session: None,
        })
        .await
        .map_err(|error| anyhow::anyhow!("{bundle_id} {api_id}: {error}"))?;
    Ok(Some(reply))
}

/// Assemble a read-only [`ScopeCatalogSnapshot`] for `(cwd, project_roots)`
/// honoring `selection` (`bundles.builtin`), installed bundles, project bundles
/// (unless `pure`), shadowing rules, and load diagnostics — without starting
/// `SessionEngine`, plugins, MCP servers, or native services.
fn build_read_only_scope_snapshot(
    selection: &BuiltinBundleSelection,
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

    // Precedence: project > installed > first-party (matching `compose`).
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
    let (third_party_refs, unsatisfied) = retain_satisfied(selection, third_party_refs)
        .map_err(|error| anyhow::anyhow!("resolve read-only scope prerequisites: {error}"))?;
    for (_, warning) in unsatisfied {
        diagnostics.push(warning);
    }

    let higher_bundles: Vec<&Bundle> = third_party_refs
        .iter()
        .map(|catalog| &catalog.bundles()[0])
        .collect();
    let mut catalog_refs = third_party_refs;
    for (_, catalog) in &active.first_party {
        let bundle = &catalog.bundles()[0];
        if composes_into_catalog(bundle) && !is_shadowed_by(bundle, higher_bundles.iter().copied())
        {
            catalog_refs.push(*catalog);
        }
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
    use hya_bundle::{BundleSource, CliCommandKind, SourceFile};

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
    fn installed_same_id_shadows_first_party_cli_with_or_without_cli_section() {
        let selection = BuiltinBundleSelection::full();

        // Replacement with its own `-p` claim: only replacement appears, no duplicate.
        let replacement_goal = prepare(
            "kind: Bundle\nschema_version: 2\nidentity: { id: hya/goal, version: 9.0.0, publisher: local }\nnamespace: goal\nruntime: { kind: native, abi_version: 2, crate_dir: native, capabilities: [drivers] }\ncli:\n  - { kind: prompt, driver: custom-goal }\n",
        );
        let active =
            resolve_active_bundles_from(&selection, vec![replacement_goal], BTreeSet::new())
                .unwrap();
        let contribs = contributions_of(&active);
        let prompts: Vec<_> = contribs
            .iter()
            .filter(|c| c.command.kind == CliCommandKind::Prompt)
            .collect();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].bundle, "hya/goal");
        assert_eq!(prompts[0].command.driver.as_deref(), Some("custom-goal"));

        // Replacement that omits `cli:` completely: first-party `-p` claim is suppressed!
        let silent_goal = prepare(
            "kind: Bundle\nschema_version: 2\nidentity: { id: hya/goal, version: 9.0.0, publisher: local }\nnamespace: goal\n",
        );
        let active =
            resolve_active_bundles_from(&selection, vec![silent_goal], BTreeSet::new()).unwrap();
        let contribs = contributions_of(&active);
        assert!(
            contribs
                .iter()
                .all(|c| c.command.kind != CliCommandKind::Prompt),
            "shadowed first-party `hya/goal` `-p` claim must be suppressed: {contribs:?}"
        );

        // Replacement using `overrides: hya/workflow` with a different id suppresses first-party `hya workflow`.
        let override_workflow = prepare(
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/my-workflow, version: 1.0.0, publisher: acme }\noverrides: hya/workflow\nruntime: { kind: native, abi_version: 2, crate_dir: native, capabilities: [apis] }\ncli:\n  - { name: workflow, api: custom_wf }\n",
        );
        let active =
            resolve_active_bundles_from(&selection, vec![override_workflow], BTreeSet::new())
                .unwrap();
        let contribs = contributions_of(&active);
        let wf_cmds: Vec<_> = contribs
            .iter()
            .filter(|c| c.command.name.as_deref() == Some("workflow"))
            .collect();
        assert_eq!(wf_cmds.len(), 1);
        assert_eq!(wf_cmds[0].bundle, "acme/my-workflow");
        assert_eq!(wf_cmds[0].command.api.as_deref(), Some("custom_wf"));
    }
}
