//! Prepare immutable bundle process/MCP resources before generation publication.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use hya_bundle::{
    Bundle, PreparedApi, PreparedPermissionMode, PreparedProcessExtension, PreparedProcessKind,
    PreparedSchema,
};
use hya_engine::{CoreError, RuntimeSource, RuntimeSourceExport, RuntimeSourceId};
use hya_mcp::{McpServerConfig, PreparedMcpServer};
use hya_plugin::config::PluginSpec;
use hya_plugin::messages::PluginKindWire;
use hya_plugin::{PluginContributionSet, PluginHost, SkillContribution};
use hya_tool::{NamedTool, Tool, ToolPermission};
use sha2::{Digest, Sha256};

use self::source::{bundle_schema_claims, prepared_bundle_skill_exports};
use crate::bundle_config::BundleConfigLocation;
use crate::plugin_adapter::{PluginHostAdapter, session_usage_reader};

pub mod sidecar;
pub(crate) mod source;

#[derive(Clone)]
pub(crate) struct CachedBundleSource {
    pub(crate) fingerprint: [u8; 32],
    pub(crate) source: RuntimeSource,
    #[cfg(unix)]
    pub(crate) native: Option<Arc<NativeGeneration>>,
}

#[cfg(unix)]
pub(crate) struct NativeGeneration {
    pub(crate) loaded: Arc<crate::native_v3::LazyLoaded>,
    pub(crate) providers: Option<Arc<crate::provider_kinds::BundleKinds>>,
    pub(crate) services: Vec<Arc<crate::native_v3::Service>>,
    pub(crate) reducer: Option<Arc<dyn hya_store::StatefulReducer>>,
    pub(crate) governor: Option<Arc<crate::native_v3::governor::Instance>>,
    drivers: Vec<Arc<dyn hya_tool::host_runtime::NativeDriver>>,
    tools: hya_tool_loader::NativeTools,
}

#[cfg(unix)]
impl NativeGeneration {
    pub(crate) async fn start_services(&self) -> Result<(), CoreError> {
        if self.services.is_empty() {
            return Ok(());
        }
        if self.services.len() == 1 {
            let service = &self.services[0];
            if let Err(error) = service.start().await {
                if let Some(instance) = &self.governor {
                    instance.retire();
                }
                self.loaded.shutdown().await;
                return Err(CoreError::Invalid(format!(
                    "start native v3 service `{}`: {error}",
                    service.name()
                )));
            }
            return Ok(());
        }
        let results = futures::future::join_all(
            self.services
                .iter()
                .map(|service| async move { (service.name(), service.start().await) }),
        )
        .await;
        if let Some((name, Err(error))) = results.into_iter().find(|(_, res)| res.is_err()) {
            if let Some(instance) = &self.governor {
                instance.retire();
            }
            self.loaded.shutdown().await;
            return Err(CoreError::Invalid(format!(
                "start native v3 service `{name}`: {error}",
            )));
        }
        Ok(())
    }
}

/// One bundle's configuration location plus, for bundles that start a
/// process or MCP server, the `config.toml` content digest read at refresh.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct BundleRuntimeConfig {
    location: BundleConfigLocation,
    /// `None` when the file is absent or the bundle spawns nothing.
    digest: Option<[u8; 32]>,
    watched: bool,
}

impl BundleRuntimeConfig {
    /// Capture `location` for `bundle`, reading the file only when the bundle
    /// starts a process or MCP server that the file can influence.
    pub(crate) fn capture(
        bundle: &Bundle,
        process: Option<&PreparedProcessExtension>,
        location: BundleConfigLocation,
    ) -> Self {
        let watched = spawns_runtime(bundle, process);
        let digest = if watched {
            location.content_digest()
        } else {
            None
        };
        Self {
            location,
            digest,
            watched,
        }
    }

    pub(crate) fn location(&self) -> &BundleConfigLocation {
        &self.location
    }

    /// Whether config edits restart this bundle's runtime source.
    pub(crate) fn watched(&self) -> bool {
        self.watched
    }

    pub(crate) fn digest(&self) -> Option<[u8; 32]> {
        self.digest
    }
}

/// Whether `bundle` uses an in-process native runtime (`runtime.kind: native`).
fn is_native_runtime(bundle: &Bundle) -> bool {
    bundle
        .runtime()
        .is_some_and(|rt| rt.kind == hya_bundle::PreparedRuntimeKind::Native)
}

/// Whether preparing `bundle` starts an out-of-process provider: an explicit
/// `extensions.process`, a declared MCP server, or the implicit Bun process of
/// a JavaScript Plugin with tool or hook entrypoints.
fn spawns_runtime(bundle: &Bundle, process: Option<&PreparedProcessExtension>) -> bool {
    if is_native_runtime(bundle) {
        return false;
    }
    process.is_some()
        || !bundle.mcp().is_empty()
        || (bundle.agents().is_empty()
            && (!bundle.tools().is_empty() || !bundle.hooks().is_empty()))
}

/// Runtime source identity is the complete prepared digest plus watched configuration.
pub(crate) fn fingerprint(
    bundle: &Bundle,
    config: &BundleRuntimeConfig,
    official: bool,
) -> Result<[u8; 32], CoreError> {
    let config = config.watched.then_some(config);
    let bytes = serde_json::to_vec(&(bundle.digest(), config, official))
        .map_err(|error| CoreError::Invalid(format!("encode bundle runtime identity: {error}")))?;
    Ok(Sha256::digest(bytes).into())
}

struct MaterializedRoot(PathBuf);
impl Drop for MaterializedRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct BundleOwner {
    // Drop clients before removing their restart files.
    plugin: Option<Arc<PluginHostAdapter>>,
    #[cfg(unix)]
    native: Option<Arc<NativeGeneration>>,
    _mcp: Vec<Arc<PreparedMcpServer>>,
    _root: Option<MaterializedRoot>,
}

impl hya_engine::RuntimeSourceOwner for BundleOwner {
    fn tool_hooks(&self) -> Option<Arc<[hya_engine::hooks::HostToolHook]>> {
        self.plugin.as_ref().map(|plugin| plugin.tool_hooks.clone())
    }

    fn chat_params_hook(&self) -> Option<&dyn hya_engine::hooks::ChatParamsHook> {
        self.plugin
            .as_deref()
            .map(|plugin| plugin as &dyn hya_engine::hooks::ChatParamsHook)
    }

    #[cfg(unix)]
    fn register_native_tools(&self, registry: &hya_tool::ToolRegistry) -> Result<(), String> {
        if let Some(native) = &self.native {
            native.tools.register(registry)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn native_tools(&self) -> Option<&hya_tool::ToolRegistrySnapshot> {
        Some(self.native.as_ref()?.tools.exports())
    }

    #[cfg(unix)]
    fn push_services(&self) -> Vec<Arc<dyn hya_engine::PushService>> {
        self.native
            .iter()
            .flat_map(|native| native.services.iter().cloned())
            .map(|service| service as Arc<dyn hya_engine::PushService>)
            .collect()
    }

    #[cfg(unix)]
    fn drivers(&self) -> &[Arc<dyn hya_tool::host_runtime::NativeDriver>] {
        self.native.as_ref().map_or(&[], |native| &native.drivers)
    }

    fn shutdown(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            #[cfg(unix)]
            if let Some(native) = &self.native {
                for service in &native.services {
                    if let Err(error) = service.stop(hya_proto::FinishCause::Shutdown).await {
                        tracing::warn!(service = service.name(), %error, "native v3 service stop failed");
                    }
                }
                let report = native.loaded.shutdown().await;
                if !report.service_errors.is_empty() {
                    tracing::warn!(
                        bundle = native.loaded.description.bundle_id,
                        ?report,
                        "native v3 service stop failed"
                    );
                }
            }
            if let Some(plugin) = &self.plugin {
                plugin.shutdown().await;
            }
            for server in &self._mcp {
                server.shutdown().await;
            }
        })
    }
}

fn materialize(bundle: &Bundle) -> Result<MaterializedRoot, CoreError> {
    let root = std::env::temp_dir().join(format!(
        "hya-bundle-runtime-{}",
        hya_proto::SessionId::new()
    ));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&root)
        .map_err(|error| invalid("create private bundle directory", error))?;
    let guard = MaterializedRoot(root);
    let executable_paths = bundle
        .extensions()
        .iter()
        .filter(|resource| resource.binary_base64.is_some())
        .map(|resource| resource.source_path.as_str())
        .collect::<BTreeSet<_>>();
    let mut paths = BTreeMap::new();
    for resource in bundle
        .tools()
        .iter()
        .chain(bundle.skills())
        .chain(bundle.mcp())
        .chain(bundle.hooks())
        .chain(bundle.extensions())
    {
        let path = Path::new(&resource.source_path);
        if path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
            || path.as_os_str().is_empty()
        {
            return Err(CoreError::Invalid(format!(
                "invalid bundle resource path {}",
                resource.source_path
            )));
        }
        let bytes = resource
            .source_bytes()
            .map_err(|error| invalid("decode bundle resource", error))?;
        let path = guard.0.join(path);
        if let Some(previous) = paths.insert(resource.source_path.as_str(), bytes.clone()) {
            if previous != bytes {
                return Err(CoreError::Invalid(format!(
                    "conflicting bundle resource {}",
                    resource.source_path
                )));
            }
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| invalid("create bundle resource parent", error))?;
        }
        if executable_paths.contains(resource.source_path.as_str()) {
            write_executable(&path, &bytes)?;
        } else {
            std::fs::write(&path, bytes)
                .map_err(|error| invalid("write bundle resource", error))?;
        }
    }
    Ok(guard)
}

fn write_executable(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    // Only the writer child opens the destination. Waiting for its exit prevents
    // unrelated concurrent spawns from inheriting a writer and causing ETXTBSY.
    let mut child = Command::new("tee")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|error| invalid("start bundle executable writer", error))?;
    let written = child
        .stdin
        .take()
        .ok_or_else(|| CoreError::Invalid("bundle executable writer has no stdin".into()))
        .and_then(|mut stdin| {
            stdin
                .write_all(bytes)
                .map_err(|error| invalid("write bundle executable", error))
        });
    // Reap the writer even if feeding its stdin failed.
    let status = child
        .wait()
        .map_err(|error| invalid("wait for bundle executable writer", error))?;
    written?;
    if !status.success() {
        return Err(invalid("bundle executable writer failed", status));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| invalid("mark bundle executable", error))?;
    }
    Ok(())
}

fn invalid(context: &str, error: impl std::fmt::Display) -> CoreError {
    CoreError::Invalid(format!("{context}: {error}"))
}

/// Expand `${BUNDLE_ROOT}`, `${CLAUDE_PLUGIN_ROOT}`, `${BUNDLE_CONFIG_DIR}`,
/// and `${BUNDLE_CONFIG_FILE}` in one declared argv or env value.
fn expand(value: &str, root: &Path, config: &BundleConfigLocation) -> String {
    value
        .replace("${BUNDLE_ROOT}", &root.to_string_lossy())
        .replace("${CLAUDE_PLUGIN_ROOT}", &root.to_string_lossy())
        .replace("${BUNDLE_CONFIG_DIR}", &config.dir().to_string_lossy())
        .replace("${BUNDLE_CONFIG_FILE}", &config.file().to_string_lossy())
}

fn argv(command: &[String], root: &Path, config: &BundleConfigLocation) -> Vec<String> {
    command
        .iter()
        .map(|arg| {
            let expanded = expand(arg, root, config);
            let path = Path::new(&expanded);
            if path.is_relative() && root.join(path).is_file() {
                root.join(path).to_string_lossy().into_owned()
            } else {
                expanded
            }
        })
        .collect()
}

/// Cleared environment for a bundle `extensions.process` provider: inherited
/// `PATH`, the materialized root, and the bundle's configuration location.
fn process_env(root: &Path, config: &BundleConfigLocation) -> BTreeMap<String, String> {
    let mut env = config.env();
    env.extend([
        (
            "HYA_BUNDLE_ROOT".into(),
            root.to_string_lossy().into_owned(),
        ),
        (
            "CLAUDE_PLUGIN_ROOT".into(),
            root.to_string_lossy().into_owned(),
        ),
    ]);
    if let Ok(path) = std::env::var("PATH") {
        env.insert("PATH".into(), path);
    }
    env
}

/// The declared parts of one bundle that its runtime source is prepared from.
pub(crate) struct BundleRuntimeParts<'a> {
    /// The explicit `extensions.process`, when declared.
    pub(crate) process: Option<&'a PreparedProcessExtension>,
    /// Declared URI-scheme extensions.
    pub(crate) schemas: &'a [PreparedSchema],
    /// Declared API endpoints (explicit process only).
    pub(crate) apis: &'a [PreparedApi],
    /// Declared session permission modes.
    pub(crate) permission_modes: &'a [PreparedPermissionMode],
    /// Read-only host services behind the process's capabilities.
    pub(crate) reads: Option<Arc<dyn hya_engine::HostSessionReads>>,
    pub(crate) host_runtime: Option<&'a Arc<crate::host_runtime::AppHostRuntime>>,
    pub(crate) official: bool,
    #[cfg(unix)]
    pub(crate) preload: Option<Arc<crate::native_v3::Negotiated>>,
    #[cfg(unix)]
    pub(crate) defer_cached_services: bool,
}

/// Publishable endpoint declarations: parsed path templates plus the JSON
/// Schema documents read from the bundle's own declared extension files
/// (prepare already validated both; a failure here means a corrupt catalog).
fn source_apis(
    bundle: &Bundle,
    apis: &[PreparedApi],
) -> Result<Vec<hya_engine::SourceApi>, CoreError> {
    let id = &bundle.identity().id;
    let schema = |path: &Option<String>| -> Result<Option<serde_json::Value>, CoreError> {
        let Some(path) = path else {
            return Ok(None);
        };
        let resource = bundle
            .extensions()
            .iter()
            .find(|resource| &resource.source_path == path)
            .ok_or_else(|| {
                CoreError::Invalid(format!("bundle `{id}` API schema `{path}` is not packaged"))
            })?;
        serde_json::from_str(&resource.content)
            .map(Some)
            .map_err(|error| {
                CoreError::Invalid(format!("bundle `{id}` API schema `{path}`: {error}"))
            })
    };
    apis.iter()
        .map(|api| {
            Ok(hya_engine::SourceApi {
                id: api.id.clone(),
                method: api.method,
                scope: api.scope,
                path: hya_engine::ApiPathTemplate::parse(&api.path).map_err(|reason| {
                    CoreError::Invalid(format!(
                        "bundle `{id}` API `{}` path `{}` {reason}",
                        api.id, api.path
                    ))
                })?,
                description: api.description.clone(),
                request_schema: schema(&api.request_schema)?,
                response_schema: schema(&api.response_schema)?,
            })
        })
        .collect()
}

pub(crate) async fn prepare_source(
    bundle: &Bundle,
    parts: BundleRuntimeParts<'_>,
    config: &BundleRuntimeConfig,
) -> Result<CachedBundleSource, CoreError> {
    let BundleRuntimeParts {
        process,
        schemas,
        apis,
        permission_modes,
        reads,
        host_runtime,
        official,
        #[cfg(unix)]
        preload,
        #[cfg(unix)]
        defer_cached_services,
    } = parts;
    let bundle_config = config.location();
    let id = &bundle.identity().id;
    let fingerprint = fingerprint(bundle, config, official)?;
    let commands = hya_server::commands_from_bundles([bundle]).map_err(CoreError::Invalid)?;
    // A shared JavaScript Plugin has no agent activation to own a Bun sidecar.
    // Promote its explicit executable entrypoints to a generation-owned process.
    let implicit_process =
        if !is_native_runtime(bundle) && process.is_none() && bundle.agents().is_empty() {
            let entrypoints = bundle
                .tools()
                .iter()
                .chain(bundle.hooks())
                .map(|resource| resource.source_path.as_str())
                .collect::<BTreeSet<_>>();
            if entrypoints.is_empty() {
                None
            } else {
                let mut command = crate::plugins::bundle_sidecar_command().ok_or_else(|| {
                    CoreError::Invalid("Bun is required for JavaScript Plugin resources".into())
                })?;
                command.extend(["--plugin-id".into(), bundle.namespace().into()]);
                for path in entrypoints {
                    command.extend([
                        "--bundle-extension".into(),
                        format!("${{BUNDLE_ROOT}}/{path}"),
                    ]);
                }
                Some(PreparedProcessExtension {
                    kind: PreparedProcessKind::Bun,
                    command,
                    timeout_ms: None,
                })
            }
        } else {
            None
        };
    let process = process.or(implicit_process.as_ref());

    let contributions = PluginContributionSet {
        skills: bundle
            .skills()
            .iter()
            .map(|resource| SkillContribution {
                id: resource.local_id.clone(),
                content: resource.content.clone(),
                digest: resource.digest.clone(),
            })
            .collect(),
        ..PluginContributionSet::default()
    };
    let skills = prepared_bundle_skill_exports(id, bundle.skills(), &contributions)
        .map_err(|error| invalid("prepare bundle Skills", error))?;
    let mut claims = bundle_schema_claims(id, schemas, bundle.tools())
        .map_err(|error| invalid("prepare bundle schema claims", error))?;
    let mut exports = Vec::new();
    if let Some(runtime) = bundle.runtime().filter(|_| is_native_runtime(bundle)) {
        hya_bundle::require_native_abi(id, runtime.abi_version).map_err(CoreError::bundle)?;
    }
    let declares_providers = bundle.runtime().is_some_and(|runtime| {
        runtime
            .capabilities
            .contains(&hya_bundle::PreparedNativeCapability::Providers)
    });
    #[cfg(unix)]
    let (native, registrations, native_hooks, native_apis, stateful) =
        if hya_tool_loader::is_v3_bundle(bundle) {
            let host = host_runtime.ok_or_else(|| {
                CoreError::Invalid(format!("native bundle `{id}` needs a host runtime"))
            })?;
            let (generation, mut registrations, services) =
                crate::native_v3::load_generation_async(
                    bundle,
                    host,
                    official,
                    preload,
                    defer_cached_services,
                )
                .await
                .map_err(|error| CoreError::Invalid(error.to_string()))?;
            let loaded = Arc::clone(&generation.loaded);
            let providers = declares_providers.then(|| {
                Arc::new(crate::provider_kinds::BundleKinds::negotiated(
                    bundle, official, generation,
                ))
            });
            let stateful = crate::native_v3::is_stateful(bundle, &loaded);
            let (tools, native_hooks, reducer) = if let Some(raw) = loaded.get_if_loaded() {
                let tools =
                    hya_tool_loader::prepare_v3_tools(bundle, raw).map_err(CoreError::Invalid)?;
                let native_hooks = crate::native_v3::hooks::entries(
                    bundle,
                    raw,
                    host,
                    !permission_modes.is_empty(),
                )?;
                let reducer = raw.stateful_reducer()?;
                (tools, native_hooks, reducer)
            } else {
                let tools = hya_tool_loader::prepare_v3_tools_lazy(
                    bundle,
                    &loaded.description,
                    Arc::clone(&loaded) as Arc<dyn hya_tool_loader::LazyV3Loader>,
                )
                .map_err(CoreError::Invalid)?;
                let native_hooks = crate::native_v3::hooks::entries_lazy(
                    bundle,
                    &loaded,
                    host,
                    !permission_modes.is_empty(),
                )?;
                let reducer = hya_tool_loader::stateful_reducer_lazy(
                    &loaded.description,
                    Arc::clone(&loaded) as Arc<dyn hya_tool_loader::LazyV3Loader>,
                )?;
                (tools, native_hooks, reducer)
            };
            let native_apis = crate::native_v3::apis(bundle, &loaded)?;
            let governor = registrations.governor.take();
            let drivers = std::mem::take(&mut registrations.drivers);
            (
                Some(Arc::new(NativeGeneration {
                    loaded,
                    providers,
                    services,
                    reducer,
                    governor,
                    drivers,
                    tools,
                })),
                registrations,
                native_hooks,
                native_apis,
                stateful,
            )
        } else {
            (
                None,
                Default::default(),
                Vec::new(),
                None,
                declares_providers,
            )
        };
    #[cfg(not(unix))]
    let stateful = {
        let _ = host_runtime;
        if hya_tool_loader::is_v3_bundle(bundle) {
            hya_tool_loader::load_bundle_v3(bundle)
                .map_err(|error| CoreError::Invalid(error.to_string()))?;
        }
        declares_providers
    };
    let mut owner = BundleOwner {
        plugin: None,
        #[cfg(unix)]
        native: native.clone(),
        _mcp: Vec::new(),
        _root: None,
    };
    let mut resources = BTreeMap::new();
    let mut hooks: Option<Arc<dyn hya_engine::NativeHook>> = None;
    let mut api_provider: Option<Arc<dyn hya_engine::BundleApiProvider>> = None;
    let mut declaration = Sha256::new();
    declaration.update(fingerprint);
    if process.is_some() || !bundle.mcp().is_empty() {
        let root = materialize(bundle)?;
        let effective = bundle_config
            .materialize(&root.0)
            .map_err(|error| invalid("prepare bundle configuration", error))?;
        let bundle_config = &effective;
        if let Some(process) = process {
            let mut command = argv(&process.command, &root.0, bundle_config);
            let kind = match process.kind {
                PreparedProcessKind::Rust => PluginKindWire::Rust,
                PreparedProcessKind::Bun => {
                    // A release ships its own Bun, which need not be on `PATH`.
                    if command.first().is_some_and(|program| program == "bun")
                        && let Some(bun) = crate::plugins::find_bun()
                    {
                        command[0] = bun.to_string_lossy().into_owned();
                    }
                    PluginKindWire::Bun
                }
                PreparedProcessKind::Claude => {
                    let bun = crate::plugins::find_bun()
                        .ok_or_else(|| CoreError::Invalid("Claude bundle requires Bun".into()))?;
                    let mut runner = vec![
                        bun.to_string_lossy().into_owned(),
                        "run".into(),
                        crate::plugins::claude_adapter_dir()
                            .join("src/main.ts")
                            .to_string_lossy()
                            .into_owned(),
                        "--plugin-id".into(),
                        bundle.namespace().into(),
                    ];
                    runner.append(&mut command);
                    command = runner;
                    PluginKindWire::Claude
                }
            };
            let env = process_env(&root.0, bundle_config);
            let spec = PluginSpec {
                id: bundle.namespace().into(),
                kind,
                command,
                timeout_ms: process.timeout_ms,
                env,
                config: Default::default(),
                plugin_dir: None,
                launch: Default::default(),
            };
            let host = Arc::new(
                PluginHost::connect(
                    spec.in_bundle(root.0.clone()),
                    crate::host_info(),
                    reads.map(session_usage_reader),
                )
                .await
                .map_err(|error| invalid("start bundle process", error))?,
            );
            let tools = host.tools();
            let declared = bundle
                .tools()
                .iter()
                .map(|tool| tool.local_id.as_str())
                .collect::<BTreeSet<_>>();
            let actual = tools
                .iter()
                .map(|tool| tool.name())
                .collect::<BTreeSet<_>>();
            if declared != actual {
                return Err(CoreError::Invalid(format!(
                    "bundle `{id}` process tools differ from declared resources: expected {declared:?}, got {actual:?}"
                )));
            }
            let declared_hooks = bundle
                .hooks()
                .iter()
                .map(|hook| hook.local_id.as_str())
                .collect::<BTreeSet<_>>();
            let actual_hooks = host
                .contributions()
                .iter()
                .flat_map(|(_, set)| set.hooks.iter().map(|hook| hook.name.as_str()))
                .collect::<BTreeSet<_>>();
            if declared_hooks != actual_hooks {
                return Err(CoreError::Invalid(format!(
                    "bundle `{id}` process hooks differ from declared resources"
                )));
            }
            // A process that implicitly started (a JavaScript Plugin) has no
            // manifest endpoints, so this also rejects stray API declarations.
            let declared_apis = apis
                .iter()
                .map(|api| api.id.as_str())
                .collect::<BTreeSet<_>>();
            let actual_apis = host.declared_apis();
            let actual_apis = actual_apis
                .iter()
                .map(|api| api.name.as_str())
                .collect::<BTreeSet<_>>();
            if declared_apis != actual_apis {
                return Err(CoreError::Invalid(format!(
                    "bundle `{id}` process API endpoints differ from declared apis: expected {declared_apis:?}, got {actual_apis:?}"
                )));
            }
            let adapter = Arc::new(PluginHostAdapter::new(host.clone()));
            if !apis.is_empty() {
                api_provider = Some(adapter.clone());
            }
            for (_, set) in host.contributions() {
                if !set.workspace_adapters.is_empty() {
                    return Err(CoreError::Invalid(format!(
                        "bundle `{id}` process workspace adapters have no bundle resource contract"
                    )));
                }
                prepared_bundle_skill_exports(id, bundle.skills(), set)
                    .map_err(|error| invalid("bundle process Skill declarations", error))?;
            }
            for tool in tools {
                let local = tool.name().to_string();
                let metadata = bundle
                    .tools()
                    .iter()
                    .find(|resource| resource.local_id == local)
                    .ok_or_else(|| {
                        CoreError::Invalid("bundle tool declaration disappeared".into())
                    })?;
                let canonical = format!("{}__{local}", bundle.namespace());
                let named: Arc<dyn Tool> = Arc::new(NamedTool::new(canonical.clone(), tool));
                let effects =
                    hya_tool_loader::tool_effect_selector(metadata).map_err(CoreError::Invalid)?;
                exports.push(
                    RuntimeSourceExport::tool(
                        local,
                        canonical.clone(),
                        metadata.aliases.clone(),
                        named,
                        ToolPermission::Tool,
                    )
                    .with_effect_selector(effects),
                );
                for claim in &mut claims {
                    if bundle.agents().is_empty() && claim.canonical_tool == metadata.stable_id {
                        claim.canonical_tool = canonical.clone();
                    }
                }
            }
            for plugin in host.prepared_plugins() {
                declaration.update(plugin.canonical_declaration());
            }
            hooks = Some(adapter.clone());
            owner.plugin = Some(adapter);
        }
        for resource in bundle.mcp() {
            let mut config: McpServerConfig = serde_json::from_str(&resource.content)
                .map_err(|error| invalid("decode bundle MCP", error))?;
            if config.enabled == Some(false) {
                continue;
            }
            // A bundle curates its agents' tools with `advertise` instead.
            if config.description.is_some()
                || config.exposure.is_some()
                || config.tool_exposure.is_some()
            {
                return Err(invalid(
                    "decode bundle MCP",
                    "`description`, `exposure`, and `tool_exposure` belong to `[mcp.<server>]` in the user's config",
                ));
            }
            config.command = argv(&config.command, &root.0, bundle_config);
            // Host defaults sit under the declared map (declared keys win);
            // `hya_mcp::prepare_bundle` adds inherited `PATH` below both and
            // pins `HYA_BUNDLE_ROOT` above them.
            let mut env = bundle_config.env();
            if let Some(declared) = config.env.take() {
                env.extend(declared.into_iter().map(|(key, value)| {
                    let value = expand(&value, &root.0, bundle_config);
                    (key, value)
                }));
            }
            config.env = Some(env);
            let server_name = format!("{}_{}", bundle.namespace(), resource.local_id);
            let server = Arc::new(
                hya_mcp::prepare_bundle(server_name, config, root.0.clone())
                    .await
                    .map_err(|error| invalid("start bundle MCP", error))?,
            );
            for (tool, effects) in server.tools_with_effects() {
                declaration.update(
                    serde_json::to_vec(&tool.schema())
                        .map_err(|error| invalid("encode MCP schema", error))?,
                );
                if let Some(effects) = effects {
                    declaration.update(
                        serde_json::to_vec(effects)
                            .map_err(|error| invalid("encode MCP effects", error))?,
                    );
                }
                let prefix = format!("mcp__{}__", server.name());
                let local = tool
                    .name()
                    .strip_prefix(&prefix)
                    .ok_or_else(|| {
                        CoreError::Invalid(format!(
                            "bundle MCP tool `{}` has an invalid server prefix",
                            tool.name()
                        ))
                    })?
                    .to_string();
                let canonical = format!(
                    "{}__mcp__{}__{local}",
                    bundle.namespace(),
                    resource.local_id
                );
                let named: Arc<dyn Tool> =
                    Arc::new(NamedTool::new(canonical.clone(), tool.clone()));
                exports.push(
                    RuntimeSourceExport::tool(
                        format!("mcp/{}/{local}", resource.local_id),
                        canonical,
                        Vec::new(),
                        named,
                        ToolPermission::Mcp,
                    )
                    .with_effect_selector(effects.clone()),
                );
            }
            resources.extend(server.resources());
            owner._mcp.push(server);
        }
        owner._root = Some(root);
    }
    let mut source = RuntimeSource::new(
        RuntimeSourceId::bundle(id),
        declaration.finalize().into(),
        Arc::new(owner),
        exports,
    )
    .with_skills(skills)
    .with_resources(resources)
    .with_schemas(claims)
    .with_stateful(stateful)
    .with_commands(commands);
    let mut publishes_modes = hooks.is_some();
    if let Some(hooks) = hooks {
        source = source.with_hooks(hooks);
    }
    #[cfg(unix)]
    {
        publishes_modes |= !native_hooks.is_empty();
        let uri_handlers = registrations
            .uri_schema_handlers
            .into_iter()
            .map(|handler| {
                let description = handler.description().to_owned();
                (
                    description,
                    hya_tool::host_runtime::adapt_uri_schema_handler(
                        handler,
                        host_runtime.map(|host| {
                            host.clone() as Arc<dyn hya_tool::host_runtime::HostRuntime>
                        }),
                    ),
                )
            })
            .collect();
        source = source.with_native_integrations(
            native_hooks,
            registrations.rewriters,
            registrations.post_write_normalizers,
            uri_handlers,
        );
    }
    if publishes_modes {
        // Preparation requires a declared approver and activation verifies its hook.
        source = source.with_permission_modes(
            permission_modes
                .iter()
                .map(|mode| hya_engine::RuntimePermissionMode {
                    id: mode.id.clone(),
                    title: mode.title.clone(),
                    description: mode.description.clone(),
                })
                .collect(),
        );
    }
    #[cfg(unix)]
    if let Some((apis, provider)) = native_apis {
        source = source.with_apis(apis, provider);
    }
    if let Some(provider) = api_provider {
        source = source.with_apis(source_apis(bundle, apis)?, provider);
    }
    Ok(CachedBundleSource {
        fingerprint,
        source,
        #[cfg(unix)]
        native,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::test_env::StableEnvGuard;
    use hya_bundle::{BundleSource, SourceFile};
    use hya_bundle_prepare::prepare_package;

    fn test_config(bundle_id: &str) -> BundleConfigLocation {
        let root =
            std::env::temp_dir().join(format!("hya-bundle-config-{}", hya_proto::SessionId::new()));
        crate::bundle_config::bundle_config_location(
            &root.join("hya/config.toml"),
            bundle_id,
            crate::bundle_config::BundleConfigScope::User,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn bundle_mcp_server_sees_path_root_and_config_location() {
        let _env = StableEnvGuard::new();
        let report = std::env::temp_dir().join(format!(
            "hya-bundle-mcp-env-{}.txt",
            hya_proto::SessionId::new()
        ));
        let script = r#"import json,os,sys
report = "|".join([
    "path=" + str(bool(os.environ.get("PATH"))),
    "home=" + str("HOME" in os.environ),
    "root=" + str(bool(os.environ.get("HYA_BUNDLE_ROOT"))),
    "dir=" + os.environ.get("HYA_BUNDLE_CONFIG_DIR", ""),
    "file=" + os.environ.get("HYA_BUNDLE_CONFIG_FILE", ""),
    "arg=" + sys.argv[1],
    "explicit=" + os.environ.get("EXPLICIT", ""),
])
open(os.environ["REPORT"], "w").write(report)
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    if req["method"] == "initialize":
        result = {"capabilities": {}}
    elif req["method"] == "tools/list":
        result = {"tools": [{"name": "probe", "description": "probe", "inputSchema": {"type": "object"}}]}
    else:
        result = {"resources": []}
    print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}), flush=True)
"#;
        let declaration = serde_json::json!({
            "command": ["python3", "server.py", "${BUNDLE_CONFIG_FILE}"],
            "env": {"EXPLICIT": "${BUNDLE_CONFIG_DIR}", "REPORT": report.to_string_lossy()},
        })
        .to_string();
        let prepared = prepare_package(BundleSource::new(
            "mcp-env",
            vec![
                SourceFile::new("bundle.yaml", "kind: Bundle\nschema_version: 2\nidentity: { id: acme/mcp-env, version: 1.0.0, publisher: acme }\nresources:\n  mcp: [{ id: probe, path: mcp/probe.json }]\nassets:\n  - { id: server, path: server.py }\n"),
                SourceFile::new("mcp/probe.json", declaration),
                SourceFile::new("server.py", script),
            ],
        ))
        .unwrap();
        let config = test_config("acme/mcp-env");
        let source = prepare_source(
            &prepared.bundles()[0],
            BundleRuntimeParts {
                process: prepared.bundle_process("acme/mcp-env"),
                schemas: &[],
                apis: &[],
                permission_modes: &[],
                reads: None,
                host_runtime: None,
                official: false,
                #[cfg(unix)]
                preload: None,
                #[cfg(unix)]
                defer_cached_services: false,
            },
            &BundleRuntimeConfig::capture(
                &prepared.bundles()[0],
                prepared.bundle_process("acme/mcp-env"),
                config.clone(),
            ),
        )
        .await
        .unwrap();
        let observed = std::fs::read_to_string(&report).unwrap();
        drop(source);
        let _ = std::fs::remove_file(&report);
        let dir = config.dir().to_string_lossy();
        let file = config.file().to_string_lossy();
        assert_eq!(
            observed,
            format!(
                "path=True|home=False|root=True|dir={dir}|file={file}|arg={file}|explicit={dir}"
            )
        );
    }

    #[test]
    fn fingerprint_env_and_materialized_executable() {
        let _env = StableEnvGuard::new();
        // 1. Config edits fold into spawning bundle fingerprints only, not static skill bundles.
        let spawning = prepare_package(BundleSource::new(
            "spawning",
            vec![
                SourceFile::new("bundle.yaml", "kind: Bundle\nschema_version: 2\nidentity: { id: acme/spawning, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [python3, '${BUNDLE_ROOT}/runtime.py'] }\nassets: [{ id: runtime, path: runtime.py }]\n"),
                SourceFile::new("runtime.py", "pass\n"),
            ],
        ))
        .unwrap();
        let skills_only = prepare_package(BundleSource::new(
            "skills-only",
            vec![
                SourceFile::new("bundle.yaml", "kind: Bundle\nschema_version: 2\nidentity: { id: acme/skills-only, version: 1.0.0, publisher: acme }\nresources:\n  skills: [{ id: guide, path: skills/guide/SKILL.md }]\n"),
                SourceFile::new("skills/guide/SKILL.md", "---\nname: guide\ndescription: guide\n---\nbody\n"),
            ],
        ))
        .unwrap();
        for (prepared, id, watched) in [
            (&spawning, "acme/spawning", true),
            (&skills_only, "acme/skills-only", false),
        ] {
            let bundle = &prepared.bundles()[0];
            let process = prepared.bundle_process(id);
            let loc = test_config(id);
            let absent = BundleRuntimeConfig::capture(bundle, process, loc.clone());
            assert_eq!(absent.watched(), watched);
            let before = fingerprint(bundle, &absent, false).unwrap();
            std::fs::create_dir_all(loc.dir()).unwrap();
            std::fs::write(loc.file(), "key = \"value\"\n").unwrap();
            let after = fingerprint(
                bundle,
                &BundleRuntimeConfig::capture(bundle, process, loc.clone()),
                false,
            )
            .unwrap();
            assert_eq!(before != after, watched, "{id}");
            let _ = std::fs::remove_dir_all(loc.dir());
        }

        // 2. Process env carries root/config vars without HOME and expands argv tokens.
        let cfg = test_config("acme/process-env");
        let env = process_env(Path::new("/materialized"), &cfg);
        assert_eq!(
            env.get("HYA_BUNDLE_ROOT").map(String::as_str),
            Some("/materialized")
        );
        assert_eq!(
            env.get("CLAUDE_PLUGIN_ROOT").map(String::as_str),
            Some("/materialized")
        );
        assert_eq!(
            env.get("HYA_BUNDLE_CONFIG_FILE").map(String::as_str),
            Some(cfg.file().to_string_lossy().as_ref())
        );
        assert!(!env.contains_key("HOME"));
        assert_eq!(
            argv(
                &["${BUNDLE_CONFIG_FILE}".into()],
                Path::new("/materialized"),
                &cfg
            ),
            vec![cfg.file().to_string_lossy().into_owned()]
        );

        // 3. Materialized native bundle executable runs with +x bit on Unix.
        #[cfg(unix)]
        {
            let native = prepare_package(BundleSource::new(
                "native-executable",
                vec![
                    SourceFile::new("bundle.yaml", "kind: Bundle\nschema_version: 2\nidentity: { id: acme/native-run, version: 1.0.0, publisher: acme }\nruntime: { kind: native, abi_version: 3, library: bin/provider }\nassets: [{ id: a-shared-source, path: bin/provider }]\n"),
                    SourceFile::new("bin/provider", b"#!/bin/sh\nprintf native-ok\n"),
                ],
            ))
            .unwrap();
            let root = materialize(&native.bundles()[0]).unwrap();
            let out = std::process::Command::new(root.0.join("bin/provider"))
                .output()
                .unwrap();
            assert!(out.status.success() && out.stdout == b"native-ok");
        }
    }

    async fn prepare_api_bundle(
        manifest_apis: &str,
        process_apis: &str,
        extra_init: &str,
    ) -> Result<CachedBundleSource, CoreError> {
        let script = format!(
            "import json,sys\nfor line in sys.stdin:\n r=json.loads(line)\n res={{'protocol_version':1,'plugin':{{'id':'apis','version':'1.0.0','kind':'bun'}},'hooks':[],'tools':[],'apis':{process_apis}{extra_init}}} if r.get('method')=='initialize' else {{}}\n if 'id' in r: print(json.dumps({{'jsonrpc':'2.0','id':r['id'],'result':res}}),flush=True)\n"
        );
        let prepared = prepare_package(BundleSource::new(
            "apis",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    format!("kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/apis, version: 1.0.0, publisher: acme }}\nruntime: {{ kind: js, mode: process, command: [python3, '${{BUNDLE_ROOT}}/runtime.py'] }}\nassets: [{{ id: runtime, path: runtime.py }}, {{ id: usage-schema, path: usage.json }}]\n{manifest_apis}"),
                ),
                SourceFile::new("runtime.py", script),
                SourceFile::new("usage.json", r#"{"type":"object"}"#),
            ],
        ))
        .unwrap();
        prepare_source(
            &prepared.bundles()[0],
            BundleRuntimeParts {
                process: prepared.bundle_process("acme/apis"),
                schemas: &[],
                apis: prepared.bundle_apis("acme/apis"),
                permission_modes: &[],
                reads: None,
                host_runtime: None,
                official: false,
                #[cfg(unix)]
                preload: None,
                #[cfg(unix)]
                defer_cached_services: false,
            },
            &BundleRuntimeConfig::capture(
                &prepared.bundles()[0],
                prepared.bundle_process("acme/apis"),
                test_config("acme/apis"),
            ),
        )
        .await
    }

    #[tokio::test]
    async fn bundle_process_validates_declared_apis_and_rejects_workspace_adapters() {
        let _env = StableEnvGuard::new();
        let declared = "apis: [{ id: usage, method: GET, scope: session, path: /usage, description: Token usage, response_schema: usage.json }]\n";
        let published = prepare_api_bundle(declared, "[{'name':'usage'}]", "")
            .await
            .unwrap();
        let apis = published.source.apis().unwrap().apis();
        assert_eq!(apis.len(), 1);
        assert_eq!(apis[0].path.as_str(), "/usage");
        assert_eq!(
            apis[0].response_schema,
            Some(serde_json::json!({"type": "object"}))
        );

        for (manifest, actual) in [
            (declared, "[]"),
            (declared, "[{'name':'usage'},{'name':'extra'}]"),
            ("", "[{'name':'usage'}]"),
        ] {
            assert!(matches!(
                prepare_api_bundle(manifest, actual, "").await,
                Err(CoreError::Invalid(ref d)) if d.contains("API endpoints differ")
            ));
        }

        assert!(matches!(
            prepare_api_bundle("", "[]", ",'workspaceAdapters':[{'type':'remote','name':'R','description':'u'}]").await,
            Err(CoreError::Invalid(ref d)) if d.contains("workspace adapters")
        ));
    }

    #[tokio::test]
    async fn bundle_permission_modes_publish_on_the_runtime_source() {
        let _env = StableEnvGuard::new();
        let script = r#"import json,sys
for line in sys.stdin:
 r=json.loads(line)
 result={'protocol_version':1,'plugin':{'id':'approver','version':'1.0.0','kind':'bun'},'hooks':[{'name':'permission.approve'}],'tools':[]} if r.get('method') == 'initialize' else {'outcome':'defer'}
 if 'id' in r: print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':result}),flush=True)
"#;
        let prepared = prepare_package(BundleSource::new(
            "approver",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    "kind: Bundle\nschema_version: 2\nidentity: { id: acme/approver, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [python3, '${BUNDLE_ROOT}/runtime.py'] }\nassets: [{ id: runtime, path: runtime.py }]\nresources:\n  hooks: [{ id: permission.approve, path: hooks/approve.json }]\npermission_modes:\n  - { id: careful, title: Careful, description: Approves reads }\n",
                ),
                SourceFile::new("runtime.py", script),
                SourceFile::new("hooks/approve.json", "{}"),
            ],
        ))
        .unwrap();
        let bundle = &prepared.bundles()[0];
        let process = prepared.bundle_process("acme/approver");
        let modes = prepared.bundle_permission_modes("acme/approver");
        let cached = prepare_source(
            bundle,
            BundleRuntimeParts {
                process,
                schemas: &[],
                apis: &[],
                permission_modes: modes,
                reads: None,
                host_runtime: None,
                official: false,
                #[cfg(unix)]
                preload: None,
                #[cfg(unix)]
                defer_cached_services: false,
            },
            &BundleRuntimeConfig::capture(bundle, process, test_config("acme/approver")),
        )
        .await
        .unwrap();
        assert_eq!(
            cached.source.permission_modes(),
            [hya_engine::RuntimePermissionMode {
                id: "careful".into(),
                title: "Careful".into(),
                description: "Approves reads".into(),
            }]
        );
    }
}
