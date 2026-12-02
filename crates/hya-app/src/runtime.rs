//! Backend runtime bootstrap: config → store → session engine → optional HTTP router.
//!
//! Call [`resolve_runtime`] (or build a [`RuntimeConfig`] offline), open a store with
//! [`open_store`], assemble a [`BuiltSessionEngine`] via [`build_session_engine`], or
//! use [`HyaRuntime::start`] for the full server-ready process path.

use crate::provider_kinds::ProviderKinds;

// allow: SIZE_OK — reviewed Phase 1 keeps backend bootstrap glue in this public API module.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use hya_bundle::BundleCatalog;
use hya_engine::agent_catalog::AgentCatalog;
use hya_engine::{
    AgentSpec, CategoryRegistry, CoreError, DRAIN_DEADLINE, EventBus, RuntimeRegistry,
    SessionEngine, TokenAccounting, TurnDrainReport,
};

// Single discovery/date implementation lives in hya-engine; re-export for callers.
pub use hya_engine::{discover_context_files, today};
use hya_mcp::McpServerConfig;
use hya_plugin::HostInfo;
use hya_plugin::config::PluginSpec;
use hya_proto::{AgentName, FinishCause, ModelRef, OwnerRunId, SessionId};
use hya_provider::{DevProvider, ProviderCatalogSnapshot, ProviderRouter, ReasoningEffort};
use hya_store::SessionStore;
use hya_tool::{
    Action, AskRequest, InteractionPlane, InvocationPolicy, Mode, PermissionModel, PermissionPlane,
    PermissionRules, QuestionRequest, Rule,
};
#[cfg(test)]
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

use crate::agent_model_control::PersistentAgentModelControl;
use crate::bundle_runtime::sidecar::environment::BundleSidecarEnvironment;
use crate::config;
use crate::runtime_extensions_refresh::RuntimeExtensionsRefresh;
use crate::runtime_mcp_control::RuntimeMcpControl;
use crate::runtime_reconcile::{DesiredSource, RuntimeReconciler, SourceId};
use crate::{InstalledBundleRefresh, bundle_registry_path, plugins};

/// Catalog materialization and export validation for Bundle sidecars.
pub use crate::bundle_runtime::sidecar;

/// Agent catalog for a core-only process.
pub fn builtin_agent_catalog() -> anyhow::Result<Arc<AgentCatalog>> {
    catalog_from_prepared(&[])
}

fn catalog_from_prepared(
    prepared: &[&hya_bundle::PreparedCatalog],
) -> anyhow::Result<Arc<AgentCatalog>> {
    let bundles = BundleCatalog::from_verified_catalogs(prepared)?;
    Ok(Arc::new(AgentCatalog::new(Arc::new(bundles))?))
}

/// Resolve the default agent and roster of the selected installed bundles.
///
/// # Errors
/// The registry cannot be read or the bundle catalog has conflicting agents.
pub async fn installed_agent_catalog(
    selection: &hya_bundle::BuiltinBundleSelection,
    pure: bool,
) -> anyhow::Result<Arc<AgentCatalog>> {
    let active = crate::installed_bundle_refresh::resolve_active_bundles(selection, pure).await?;
    catalog_from_prepared(&active.installed.iter().collect::<Vec<_>>())
}

/// Standalone [`hya_tool::ToolRegistry`] containing the six registry-backed
/// standard `hya-bare` tools (`read`, `write`, `edit`, `bash`, `grep`, `skill`).
/// Combined with the two kernel-exclusive primitives (`todo`, `rewrite`), this
/// forms the complete 8-tool `hya-bare` surface (ADR-0039).
#[must_use]
pub fn bare_tool_registry() -> hya_tool::ToolRegistry {
    hya_core::kernel::tools::standard_registry()
}

/// Host identity sent to plugins during `initialize` (`name` + crate version).
pub fn host_info() -> HostInfo {
    HostInfo {
        name: "hya".to_string(),
        version: hya_version::BACKEND_VERSION.to_string(),
    }
}

/// Dev/offline provider router and model id when no live config is usable.
///
/// The router claims only `hya/offline`; an explicit unknown override remains
/// unknown and therefore fails through the normal typed routing error.
pub fn offline_router(model_override: Option<String>) -> (ProviderRouter, String) {
    let router = ProviderRouter::new().with(Arc::new(DevProvider::new()));
    (
        router,
        model_override.unwrap_or_else(|| "hya/offline".to_string()),
    )
}

/// Canonical Harness agent base string (no Environment / AGENTS).
pub const HARNESS_AGENT_BASE: &str = "You are hya, a coding agent.";

/// Built-in root-session agent id used when neither an explicit override nor
/// config `default_agent` selects one. Matches `serve`'s own fallback
/// (`ServerState.default_agent`, then this same built-in agent).
pub const BUILTIN_DEFAULT_AGENT_ID: &str = hya_engine::MAIN_AGENT_ID;

/// Agent base for server and interactive TUI sessions.
///
/// The server has no working directory. The turn harness records initial
/// context from each session's workdir.
pub fn agent_base_with_model(model: &str, reasoning: Option<ReasoningEffort>) -> AgentSpec {
    AgentSpec {
        name: AgentName::new(BUILTIN_DEFAULT_AGENT_ID),
        model: ModelRef::new(model),
        system_prompt: HARNESS_AGENT_BASE.to_string(),
        workdir: PathBuf::new(),
        reasoning,
    }
}

/// The caller's working directory, absolute, for the client-side commands
/// (`hya exec`/`run`/`-p`/`loop`/`goal`) that work where the user runs them.
/// They name it explicitly as their session's workdir; the server never
/// falls back to its own cwd (ADR-0024).
fn caller_workdir() -> PathBuf {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| std::path::absolute(cwd).ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Agent base for server and interactive TUI sessions: the default agent of
/// the catalog `runtime`'s built-in bundle selection composes.
///
/// # Errors
/// The core catalog fails to initialize.
pub fn agent_base_for_runtime(
    runtime: &RuntimeConfig,
    reasoning: Option<ReasoningEffort>,
) -> anyhow::Result<AgentSpec> {
    let catalog = builtin_agent_catalog()?;
    Ok(AgentSpec {
        name: AgentName::new(catalog.default_agent_id()),
        ..agent_base_with_model(&runtime.model, reasoning)
    })
}

/// [`agent_base_for_runtime`] with the caller's working directory, for
/// direct-mode commands.
///
/// # Errors
/// See [`agent_base_for_runtime`].
pub fn agent_for_runtime(
    runtime: &RuntimeConfig,
    reasoning: Option<ReasoningEffort>,
) -> anyhow::Result<AgentSpec> {
    Ok(AgentSpec {
        workdir: caller_workdir(),
        ..agent_base_for_runtime(runtime, reasoning)?
    })
}

/// Agent base for direct-mode commands, with the caller's working directory.
pub fn agent_with_model(model: &str, reasoning: Option<ReasoningEffort>) -> AgentSpec {
    AgentSpec {
        workdir: caller_workdir(),
        ..agent_base_with_model(model, reasoning)
    }
}

/// Agent base for direct `--pure` commands. The pure runtime omits external
/// project instructions when it records the session's initial context.
pub fn agent_with_model_pure(model: &str, reasoning: Option<ReasoningEffort>) -> AgentSpec {
    agent_with_model(model, reasoning)
}

/// Resolve which agent id a headless root session (`exec`/`run`, `-p` goal
/// mode, `loop`, `rpc`) should use, mirroring `serve`'s own precedence:
/// explicit override (a CLI flag, when the caller has one) first, then config
/// `default_agent`, then the bound catalog's default agent.
///
/// Unlike `serve` (which resolves lazily per HTTP session-create request and
/// can silently keep serving other sessions on failure), a headless run has
/// exactly one root session: an unresolvable candidate fails the whole
/// invocation up front with the same typed error `serve` uses
/// (`BundleError::UnknownAgentId`) rather than silently falling back to the
/// built-in agent.
///
/// # Errors
/// Propagates [`SessionEngine::bind_root_runtime`] failures, and returns
/// `CoreError::Bundle(BundleError::UnknownAgentId)` when the resolved
/// candidate is not a selectable agent in the bound catalog.
pub async fn resolve_headless_agent_name(
    engine: &SessionEngine,
    workdir: &Path,
    explicit: Option<&str>,
    default_agent: Option<&str>,
) -> Result<AgentName, CoreError> {
    let binding = engine.bind_root_runtime(workdir).await?;
    let candidate = explicit
        .or(default_agent)
        .unwrap_or_else(|| binding.agent_catalog().default_agent_id());
    binding
        .resolve_agent(candidate)
        .map(|definition| AgentName::new(definition.stable_id))
        .ok_or_else(|| {
            CoreError::bundle(hya_bundle::BundleError::UnknownAgentId {
                agent_id: candidate.to_string(),
            })
        })
}

/// First-run guidance produced when no usable config is found and hya falls
/// back to the offline echo provider.
///
/// It is carried as *data* on [`RuntimeConfig`] rather than printed at the point
/// of resolution: that keeps it out of machine-readable surfaces (JSONL RPC,
/// `exec`/`-p` piping, `serve`), which never call [`OfflineNotice::emit`]. Only
/// interactive startup paths surface it, and always to stderr — never stdout.
pub struct OfflineNotice {
    /// Where a config file is expected (and should be created).
    pub config_path: PathBuf,
}

impl OfflineNotice {
    /// Render the multi-line guidance: what happened, that hya is offline, and
    /// how to connect a real model.
    #[must_use]
    pub fn render(&self) -> String {
        let path = self.config_path.display();
        format!(
            "hya: no usable provider config found at {path}\n\
             hya: running in OFFLINE mode — the built-in provider only echoes input, \
             so models cannot reason or use tools.\n\
             hya: to connect a real model, edit {path} (see docs/configuration.md)\n\
             hya:   and/or save a provider token with `hya auth login <provider>`."
        )
    }

    /// Print the notice to stderr so it never corrupts machine-readable stdout.
    pub fn emit(&self) {
        eprintln!("{}", self.render());
    }
}

/// Resolved provider/MCP/plugin/permission inputs ready to build a session engine.
pub struct RuntimeConfig {
    /// Live model routes (or the canonical offline provider).
    pub router: ProviderRouter,
    /// Shared immutable startup model/provider catalog.
    pub catalog: Arc<ProviderCatalogSnapshot>,
    /// Provider kinds registered by the core and the enabled bundles.
    pub kinds: Arc<ProviderKinds>,
    /// Active request model id for new sessions.
    pub model: String,
    /// MCP server configs to connect at engine build.
    pub mcp: BTreeMap<String, McpServerConfig>,
    /// Plugin specs from `config.toml` (process-wide). Project plugins
    /// (`<root>/.hya/plugins`) load per Project at its first bind.
    pub plugins: Vec<PluginSpec>,
    /// Preferred primary agent when workdir does not select one.
    pub default_agent: Option<String>,
    /// Set when no usable config or live provider was found.
    /// Interactive startup emits it; headless/machine-readable modes ignore it.
    pub offline_notice: Option<OfflineNotice>,
    /// Tool permission policy for the engine.
    pub permission: InvocationPolicy,
    /// Empty-`models` providers awaiting background discovery refresh.
    pub pending_discovery: Vec<crate::config::PendingCatalogDiscovery>,
    /// `--pure`: load no external AGENTS.md context, MCP servers, or plugins.
    /// Websearch keeps its own configuration; builtin tools and the embedded
    /// skill catalog are unaffected.
    pub pure: bool,
    /// Parsed startup settings for engine composition.
    pub settings: config::EngineSettings,
}

/// Opt-in developer environment variable allowing startup to skip missing
/// native bundle libraries (`AbiError::DisabledOrMissing`) with a
/// warning instead of failing closed.
///
/// Only honored in non-installed (Cargo dev) layouts (never when the running
/// executable resides in `<prefix>/bin/`) and only when set to `1` or `true`.
pub const DEV_SKIP_MISSING_BUNDLES_ENV: &str = "HYA_DEV_SKIP_MISSING_BUNDLES";

/// Read a non-empty [`hya_bundle::BUILTIN_BUNDLES_ENV`] value from the process
/// environment.
pub(crate) fn env_builtin_bundles() -> Option<String> {
    std::env::var(hya_bundle::BUILTIN_BUNDLES_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Whether `HYA_DEV_SKIP_MISSING_BUNDLES` is active for `exe_path` and `env_val`.
pub(crate) fn dev_skip_missing_bundles_enabled(
    exe_path: Option<&Path>,
    env_val: Option<&str>,
) -> bool {
    let Some(value) = env_val.map(str::trim) else {
        return false;
    };
    if !(value == "1" || value.eq_ignore_ascii_case("true")) {
        return false;
    }
    if !cfg!(debug_assertions) {
        return false;
    }
    let Some(parent) = exe_path.and_then(Path::parent) else {
        return false;
    };
    parent.file_name().and_then(std::ffi::OsStr::to_str) != Some("bin")
}

fn dev_skip_missing_bundles() -> bool {
    let env_val = std::env::var(DEV_SKIP_MISSING_BUNDLES_ENV).ok();
    let exe_path = std::env::current_exe().ok();
    dev_skip_missing_bundles_enabled(exe_path.as_deref(), env_val.as_deref())
}

/// Startup flags that change what [`resolve_runtime`] composes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeFlags {
    /// `--bare` (`BuiltinBundleProfile::Bare`): disable all built-in
    /// installed and project bundles (including provider kinds), use the 8
    /// standard bare tools (`read`, `write`, `edit`, `bash`, `grep`, `todo`,
    /// `rewrite`, `skill`), core `code-mode` without `agent()`, and the
    /// minimal `hya-bare` default agent while keeping `AGENTS.md`,
    /// filesystem skills, MCP, and user/project bundles and plugins active
    /// (unless `pure` is also set).
    pub bare: bool,
    /// `--bundles <SPEC>`: explicit built-in bundle selection specification
    /// parsed by [`hya_bundle::BuiltinBundleSelection::parse_spec`]. Takes
    /// precedence over `HYA_BUILTIN_BUNDLES` and `config.toml`
    /// `bundles.builtin`; conflicts with `bare`.
    pub bundles: Option<String>,
    /// `--pure`: load no external MCP servers or plugins (config is
    /// cleared), and mark the runtime so engine builds and per-turn guidance
    /// skip external context. Websearch keeps its own configuration; builtin
    /// tools and the embedded skill catalog are unaffected.
    pub pure: bool,
}

impl RuntimeConfig {
    /// When `yolo` is true, force [`PermissionModel::Bypass`].
    #[must_use]
    pub fn with_yolo(mut self, yolo: bool) -> Self {
        if yolo {
            self.permission = self.permission.with_model(PermissionModel::Bypass);
            self.settings.permission_mode_override = Some(PermissionModel::Bypass);
        }
        self
    }

    /// Attach the selected user permission policy independently of providers.
    ///
    /// # Errors
    /// Returns configuration or permissions file validation errors.
    pub fn with_active_permissions(mut self) -> anyhow::Result<Self> {
        let path = config::active_config_path();
        let report = config::load_existing_layers(&path, &[])?;
        let preset = report.settings.file.permission_preset.clone();
        let permissions_path = config::permissions_path_from_report(&path, &report);
        self.settings.permissions_store = Some(Arc::new(config::PermissionsStore::with_preset(
            permissions_path,
            preset.clone(),
        )?));
        self.settings.file.permission_preset = preset;
        Ok(self)
    }

    /// Apply `--bare`, `--bundles`, and `--pure` ([`RuntimeFlags`]) to a
    /// resolved runtime. The provider kinds must already come from the
    /// matching selection.
    #[must_use]
    pub fn with_flags(mut self, flags: RuntimeFlags) -> Self {
        if flags.bare {
            self.settings
                .set_builtin_bundles(hya_bundle::BuiltinBundleSelection::bare());
            self.default_agent = None;
        } else if let Some(spec) = flags.bundles.as_deref()
            && let Ok(selection) = hya_bundle::BuiltinBundleSelection::parse_spec(spec)
        {
            if !selection.is_enabled("hya/core-agents")
                && self.default_agent.as_deref() == Some(BUILTIN_DEFAULT_AGENT_ID)
            {
                self.default_agent = None;
            }
            self.settings.set_builtin_bundles(selection);
        }
        if flags.pure {
            self.mcp.clear();
            self.plugins.clear();
            self.pure = true;
        }
        self
    }
}

/// The built-in bundle selection of a CLI invocation: `--bare` or
/// `--bundles <SPEC>` take highest precedence, then
/// [`hya_bundle::BUILTIN_BUNDLES_ENV`] (`HYA_BUILTIN_BUNDLES`), then
/// `config.toml` `bundles.builtin`.
///
/// # Errors
/// Returns an error when both `bare` and `bundles` are specified, when a
/// `--bundles` or `HYA_BUILTIN_BUNDLES` specification is invalid, or when
/// neither override is set and an existing `config.toml` cannot be read or
/// parsed.
pub fn builtin_selection_for(
    bare: bool,
    bundles: Option<&str>,
) -> anyhow::Result<hya_bundle::BuiltinBundleSelection> {
    if bare && bundles.is_some() {
        anyhow::bail!(
            "`--bare` cannot be combined with `--bundles`; omit `--bare` or pass `--bundles bare`"
        );
    }
    if bare {
        return Ok(hya_bundle::BuiltinBundleSelection::bare());
    }
    if let Some(spec) = bundles {
        return hya_bundle::BuiltinBundleSelection::parse_spec(spec).map_err(Into::into);
    }
    if let Some(spec) = env_builtin_bundles() {
        return hya_bundle::BuiltinBundleSelection::parse_spec(&spec)
            .with_context(|| format!("parse {}={spec:?}", hya_bundle::BUILTIN_BUNDLES_ENV));
    }
    config::configured_builtin_bundles()
}

/// The built-in bundle selection of a CLI invocation without an explicit
/// `--bundles` flag: `--bare`, else `HYA_BUILTIN_BUNDLES`, else `config.toml`
/// `bundles.builtin`.
///
/// # Errors
/// Same as [`builtin_selection_for`].
pub fn builtin_selection(bare: bool) -> anyhow::Result<hya_bundle::BuiltinBundleSelection> {
    builtin_selection_for(bare, None)
}

/// The offline-provider runtime, built without reading `config.toml`: no
/// providers, MCP servers, or plugins, with the provider `kinds` given.
/// `strict` asks before every tool use (the fallback after a configuration
/// error).
#[must_use]
pub fn offline_runtime(
    model_override: Option<String>,
    strict: bool,
    kinds: Arc<ProviderKinds>,
) -> RuntimeConfig {
    let (router, model) = offline_router(model_override);
    let catalog = Arc::new(ProviderCatalogSnapshot::build(
        Vec::new(),
        Vec::new(),
        Some(ModelRef::new("hya/offline")),
    ));
    let router = router.with_catalog_snapshot(Arc::clone(&catalog));
    RuntimeConfig {
        router,
        catalog,
        kinds,
        model,
        mcp: BTreeMap::new(),
        plugins: Vec::new(),
        default_agent: None,
        offline_notice: Some(OfflineNotice {
            config_path: config::active_config_path(),
        }),
        permission: if strict {
            InvocationPolicy::default().with_model(PermissionModel::Strict)
        } else {
            InvocationPolicy::default()
        },
        pending_discovery: Vec::new(),
        settings: config::EngineSettings::default(),
        pure: false,
    }
}

/// Resolve providers and the immutable catalog before returning runtime state.
///
/// The config is parsed first, its bundle selection (bare under
/// `flags.bare`) and the installed bundles (none under `flags.pure`) decide
/// the registered provider kinds, and the providers then resolve against
/// those kinds. A configuration error falls back to the offline provider
/// (with a notice); the kinds stay registered, so provider control can still
/// add a provider.
///
/// # Errors
/// The provider kinds of the selection or the installed bundles could not be
/// registered.
pub async fn resolve_runtime(
    model_override: Option<String>,
    flags: RuntimeFlags,
) -> anyhow::Result<RuntimeConfig> {
    if flags.bare && flags.bundles.is_some() {
        anyhow::bail!(
            "`--bare` cannot be combined with `--bundles`; omit `--bare` or pass `--bundles bare`"
        );
    }
    let parsed = config::parse()?;
    let (selection, overridden) = if flags.bare {
        (hya_bundle::BuiltinBundleSelection::bare(), true)
    } else if let Some(spec) = flags.bundles.as_deref() {
        (hya_bundle::BuiltinBundleSelection::parse_spec(spec)?, true)
    } else if let Some(spec) = env_builtin_bundles() {
        let parsed_env = hya_bundle::BuiltinBundleSelection::parse_spec(&spec)
            .with_context(|| format!("parse {}={spec:?}", hya_bundle::BUILTIN_BUNDLES_ENV))?;
        (parsed_env, true)
    } else {
        let from_config = match &parsed {
            Some(parsed) => parsed.builtin_bundles().clone(),
            None => hya_bundle::BuiltinBundleSelection::default(),
        };
        (from_config, false)
    };
    let kinds = crate::provider_kinds::load(&selection, flags.pure).await?;
    let permission_settings = parsed
        .as_ref()
        .map(config::ParsedConfig::permission_settings);
    let configured = match parsed {
        None => Ok(None),
        Some(parsed) => configured_runtime(model_override.clone(), parsed, Arc::clone(&kinds))
            .await
            .map(Some),
    };
    let mut runtime = match configured {
        Ok(Some(runtime)) => runtime,
        Ok(None) => offline_runtime(model_override, false, kinds),
        Err(error) => {
            eprintln!("hya: config error ({error:#}); using the offline provider");
            offline_runtime(model_override, true, kinds)
        }
    };
    if runtime.settings.permissions_store.is_none() {
        let (store, preset) = match permission_settings {
            Some((store, preset)) => {
                runtime.settings.permission_mode_override = Some(PermissionModel::Strict);
                (store, preset)
            }
            None => (
                Arc::new(config::PermissionsStore::open(
                    config::active_permissions_path()?,
                )?),
                None,
            ),
        };
        runtime.settings.permissions_store = Some(store);
        runtime.settings.file.permission_preset = preset;
    }
    if overridden {
        if !selection.is_enabled("hya/core-agents")
            && runtime.default_agent.as_deref() == Some(BUILTIN_DEFAULT_AGENT_ID)
        {
            runtime.default_agent = None;
        }
        runtime.settings.set_builtin_bundles(selection);
    }
    Ok(runtime.with_flags(flags))
}

/// The runtime of a parsed config resolved against `kinds`.
async fn configured_runtime(
    model_override: Option<String>,
    parsed: config::ParsedConfig,
    kinds: Arc<ProviderKinds>,
) -> anyhow::Result<RuntimeConfig> {
    let cfg = config::resolve(parsed, &kinds).await?;
    let model = model_override
        .or_else(|| std::env::var("HYA_MODEL").ok())
        .unwrap_or_else(|| cfg.default_model.clone());
    let offline_notice = cfg.catalog.notice().map(|_| OfflineNotice {
        config_path: config::active_config_path(),
    });
    Ok(RuntimeConfig {
        router: cfg.router,
        catalog: cfg.catalog,
        kinds,
        model,
        mcp: cfg.mcp,
        plugins: plugins::resolve(cfg.plugins),
        default_agent: cfg.default_agent,
        offline_notice,
        permission: InvocationPolicy::default().with_model(cfg.permission.default_mode()),
        pending_discovery: cfg.pending_discovery,
        settings: cfg.settings,
        pure: false,
    })
}

/// A runtime store open failure with its SQLite or ownership error as the source.
#[derive(Debug, thiserror::Error)]
#[error("{context}")]
pub struct RuntimeStoreOpenError {
    context: String,
    #[source]
    source: hya_store::StoreError,
}

impl RuntimeStoreOpenError {
    /// Whether another runtime owns the database before SQLite opens.
    #[must_use]
    pub fn is_owner_busy(&self) -> bool {
        matches!(self.source, hya_store::StoreError::RuntimeOwnerBusy)
    }

    fn into_anyhow(self) -> anyhow::Error {
        anyhow::Error::new(self.source).context(self.context)
    }
}

/// Reserve ownership and open a SQLite runtime store. File-open failures and
/// timeouts are returned to the caller.
pub async fn open_runtime_store(db: &str) -> Result<SessionStore, RuntimeStoreOpenError> {
    open_runtime_store_with_fallback(db, false).await
}

/// Reserve ownership before opening a runtime store, falling back to memory on
/// open timeout or storage fault. Contention remains an error.
pub async fn open_runtime_store_or_memory(db: &str) -> Result<SessionStore, RuntimeStoreOpenError> {
    let store = open_runtime_store_with_fallback(db, true).await?;
    if let Some((path, reason)) = store.memory_fallback() {
        eprintln!(
            "warning: could not open store at {} ({reason}); running in memory — nothing will be persisted",
            path.display()
        );
    }
    Ok(store)
}

async fn open_runtime_store_with_fallback(
    db: &str,
    fallback: bool,
) -> Result<SessionStore, RuntimeStoreOpenError> {
    let opened = match (db, fallback) {
        ("", _) => SessionStore::connect_memory().await,
        (_, true) => SessionStore::connect_runtime_or_memory(db).await,
        (_, false) => SessionStore::connect_runtime(db).await,
    };
    opened.map_err(|source| RuntimeStoreOpenError {
        context: if db.is_empty() {
            "open in-memory store".to_owned()
        } else {
            format!("open store at {db}")
        },
        source,
    })
}

/// Open a runtime store strictly, returning the failure through `anyhow`.
/// Use [`open_runtime_store`] to handle owner contention directly.
pub async fn open_store(db: &str) -> anyhow::Result<SessionStore> {
    open_runtime_store(db)
        .await
        .map_err(RuntimeStoreOpenError::into_anyhow)
}

/// Open a runtime store with memory fallback, returning failures through
/// `anyhow`. Use [`open_runtime_store_or_memory`] to handle contention directly.
pub async fn open_store_or_memory(db: &str) -> anyhow::Result<SessionStore> {
    open_runtime_store_or_memory(db)
        .await
        .map_err(RuntimeStoreOpenError::into_anyhow)
}

pub use hya_server::RuntimeTaskOwner;

/// Public aggregate returned by [`build_session_engine`].
///
/// Owns engine products plus composition services and request handlers. Not `Clone`.
/// Callers must keep this value until they finish using the engine and then call
/// [`shutdown`](BuiltSessionEngine::shutdown) (or drop for a nonblocking fallback).
#[must_use]
pub struct BuiltSessionEngine {
    engine: Arc<SessionEngine>,
    agent_model_control: PersistentAgentModelControl,
    catalog_refresh: Arc<RuntimeExtensionsRefresh>,
    asks: Option<tokio::sync::mpsc::UnboundedReceiver<AskRequest>>,
    questions: Option<tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>>,
    mcp_control: Arc<dyn hya_server::McpControl>,
    host_runtime: Arc<dyn hya_runtime_abi::HostRuntime>,
    pub(crate) app_host_runtime: Arc<crate::host_runtime::AppHostRuntime>,
    native_services: Arc<[Arc<dyn hya_runtime_abi::NativeService>]>,
    _native_v3: Vec<Arc<hya_tool_loader::LoadedV3>>,
    #[cfg(unix)]
    native_v3_services: Vec<Arc<crate::native_v3::Service>>,
    bundle_commands: Vec<hya_server::BundleCommandTemplate>,
    lifecycle: RuntimeTaskOwner,
    runtime_owner: Option<OwnerRunId>,
}

impl BuiltSessionEngine {
    /// Shared session engine handle.
    #[must_use]
    pub fn engine(&self) -> Arc<SessionEngine> {
        Arc::clone(&self.engine)
    }

    /// Host runtime handle backing ABI v2 native bundles and drivers.
    #[must_use]
    pub fn host_runtime(&self) -> Arc<dyn hya_runtime_abi::HostRuntime> {
        Arc::clone(&self.host_runtime)
    }

    /// The driver registered as `name` (`<bundle-id>:<name>`), or `None`
    /// when no enabled bundle exports it.
    #[must_use]
    pub fn driver(&self, name: &str) -> Option<Arc<dyn hya_runtime_abi::NativeDriver>> {
        self.app_host_runtime.driver(name)
    }

    /// Shared durable Agent model preference control for backend and server surfaces.
    #[must_use]
    pub fn agent_model_control(&self) -> PersistentAgentModelControl {
        self.agent_model_control.clone()
    }

    /// Resolve the effective model for a new root Session without an explicit override.
    ///
    /// The supplied workdir binds one current Agent catalog/preference snapshot.
    /// Configured direct/category policy and an eligible remembered model are
    /// applied before the process base model.
    ///
    /// # Errors
    /// Returns runtime binding, unknown-Agent, or model-control failures.
    pub async fn effective_root_model(
        &self,
        agent: &AgentSpec,
        workdir: &Path,
    ) -> anyhow::Result<ModelRef> {
        let binding = self
            .engine
            .bind_root_runtime(workdir)
            .await
            .context("bind root runtime for Agent model resolution")?;
        self.agent_model_control
            .effective_model(&binding, agent.name.as_str(), &agent.model)
            .context("resolve effective root Agent model")
    }

    /// Take the permission-ask receiver exactly once.
    pub fn take_asks(&mut self) -> Option<tokio::sync::mpsc::UnboundedReceiver<AskRequest>> {
        self.asks.take()
    }

    /// Take the interaction-question receiver exactly once.
    pub fn take_questions(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>> {
        self.questions.take()
    }

    /// MCP control plane handle.
    #[must_use]
    pub fn mcp_control(&self) -> Arc<dyn hya_server::McpControl> {
        Arc::clone(&self.mcp_control)
    }

    /// Admit every daemon restore, then dispatch `runtime.restored`: a
    /// restore turn owns its root lease before a bundle's recovered work can
    /// wake it.
    pub async fn resume_interrupted(
        &self,
        state: &hya_server::AppState,
    ) -> Result<Vec<SessionId>, CoreError> {
        let restored = state.resume_interrupted_turns().await;
        self.engine.notify_runtime_restored().await?;
        Ok(restored)
    }

    /// Graceful stop of every in-flight turn in every session: new turns are
    /// refused, composition intake stops, then active turns are cancelled with
    /// `cause` while every native service stops, all within one
    /// [`DRAIN_DEADLINE`]. The owned future can be passed to a server
    /// shutdown callback. Idempotent; the first cause wins.
    pub fn drain(
        &self,
        cause: FinishCause,
    ) -> impl std::future::Future<Output = TurnDrainReport> + Send + 'static + use<> {
        let engine = self.engine.clone();
        let native_services = Arc::clone(&self.native_services);
        #[cfg(unix)]
        let v3_services = self.native_v3_services.clone();
        #[cfg(unix)]
        let v3_generations = self._native_v3.clone();
        let shutdown = self.lifecycle.shutdown();
        let io_tasks = self.lifecycle.io_tasks.clone();
        async move {
            engine.begin_drain(cause);
            shutdown.await;
            let stops = futures::future::join_all(native_services.iter().map(|service| async {
                if let Err(error) = service.stop().await {
                    tracing::warn!(service = service.id(), %error, "native service stop failed");
                }
            }));
            let stop_v3 = async {
                #[cfg(unix)]
                futures::future::join_all(v3_services.iter().map(|service| async {
                    if let Err(error) = service.stop(cause).await {
                        tracing::warn!(service = service.name(), %error, "v3 service stop failed");
                    }
                }))
                .await;
            };
            let (report, _, ()) =
                tokio::join!(engine.drain_turns(cause, DRAIN_DEADLINE), stops, stop_v3);
            engine.runtime_registry().shutdown_sources().await;
            #[cfg(unix)]
            futures::future::join_all(v3_generations.iter().map(|loaded| async move {
                let report = loaded.shutdown().await;
                if !report.service_errors.is_empty() {
                    tracing::warn!(
                        bundle = loaded.description.bundle_id,
                        ?report,
                        "native v3 service stop failed"
                    );
                }
            }))
            .await;
            io_tasks.close();
            io_tasks.wait().await;
            report
        }
    }

    /// Stop intake, cancel and join admitted handlers, then drain turns and
    /// residents so no late registration can escape the drain. Safe to call repeatedly.
    pub async fn shutdown(&mut self) -> Result<(), CoreError> {
        self.drain(FinishCause::Shutdown).await;
        self.finish_shutdown().await
    }

    async fn finish_shutdown(&mut self) -> Result<(), CoreError> {
        self.engine
            .store()
            .drain_and_report_exit(hya_store::EXIT_DRAIN_TIMEOUT)
            .await;
        if let Some(owner) = self.runtime_owner {
            self.engine.store().release_runtime_owner(owner)?;
            self.runtime_owner = None;
        }
        Ok(())
    }
}

/// Dispatch `runtime.restored`, run a body, and always attempt shutdown.
/// Server embedders admit restore prompts with `resume_interrupted` instead.
pub async fn with_built_session_engine<T, E, F, Fut>(
    mut built: BuiltSessionEngine,
    body: F,
) -> Result<T, E>
where
    F: FnOnce(&mut BuiltSessionEngine) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    E: From<CoreError>,
{
    if let Err(error) = built.engine.notify_runtime_restored().await {
        built.shutdown().await?;
        return Err(error.into());
    }
    let body_result = body(&mut built).await;
    let shutdown_result = built.shutdown().await.map_err(E::from);
    match (body_result, shutdown_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}

/// When true (default), MCP connect runs after the engine is built so HTTP can
/// listen without waiting on child process handshakes. Set `HYA_DEFER_SIDEPLANES=0`
/// to restore the classic await-before-listen path.
fn defer_sideplanes() -> bool {
    match std::env::var("HYA_DEFER_SIDEPLANES") {
        Ok(value) => {
            let text = value.trim();
            !(text.eq_ignore_ascii_case("0")
                || text.eq_ignore_ascii_case("false")
                || text.eq_ignore_ascii_case("off")
                || text.eq_ignore_ascii_case("no"))
        }
        Err(_) => true,
    }
}

#[derive(Clone, Copy)]
struct EngineBuildOptions {
    defer_mcp: bool,
    /// `--pure`: the runtime registry serves builtin skills only and never
    /// reads external skill directories.
    pure: bool,
    /// Load `<root>/.hya/plugins` manifests (always off under `pure`).
    project_plugins: bool,
}

/// Build a fully wired [`SessionEngine`] plus plugin host, MCP, and ask/question channels.
///
/// MCP connect deferral follows process policy (`defer_sideplanes`). Callers must
/// eventually shut down the returned [`BuiltSessionEngine`] (or use
/// [`with_built_session_engine`]).
pub async fn build_session_engine(
    store: SessionStore,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (InvocationPolicy, config::EngineSettings),
) -> anyhow::Result<BuiltSessionEngine> {
    build_session_engine_with_mcp_defer(
        store,
        router,
        agent,
        mcp,
        plugins,
        tool_config,
        EngineBuildOptions {
            defer_mcp: defer_sideplanes(),
            pure: false,
            project_plugins: true,
        },
    )
    .await
}

/// [`build_session_engine`] in `--pure` mode: identical wiring except the
/// runtime registry never discovers external skill directories (the builtin
/// embedded catalog is the whole skill surface).
pub async fn build_session_engine_pure(
    store: SessionStore,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (InvocationPolicy, config::EngineSettings),
) -> anyhow::Result<BuiltSessionEngine> {
    build_session_engine_with_mcp_defer(
        store,
        router,
        agent,
        mcp,
        plugins,
        tool_config,
        EngineBuildOptions {
            defer_mcp: defer_sideplanes(),
            pure: true,
            project_plugins: true,
        },
    )
    .await
}

/// [`build_session_engine`] that loads no project plugins: a read-only
/// command must not run commands from the repository it inspects.
pub async fn build_session_engine_without_project_plugins(
    store: SessionStore,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (InvocationPolicy, config::EngineSettings),
) -> anyhow::Result<BuiltSessionEngine> {
    build_session_engine_with_mcp_defer(
        store,
        router,
        agent,
        mcp,
        plugins,
        tool_config,
        EngineBuildOptions {
            defer_mcp: defer_sideplanes(),
            pure: false,
            project_plugins: false,
        },
    )
    .await
}

/// Seed the engine's cross-model failover plane from configured categories.
///
/// Every candidate position seeds its forward suffix chain (`candidate[k..]`),
/// so members resolved onto a servability-picked candidate — not only the
/// configured preference — keep working failover for their whole lifetime.
/// Single-candidate categories contribute nothing (there is no cross-model
/// step). When two categories share a preferred model the first category in
/// canonical key order wins; identical configs collapse to the same chain.
fn category_model_fallbacks(categories: &CategoryRegistry) -> HashMap<ModelRef, Vec<ModelRef>> {
    let mut fallbacks: HashMap<ModelRef, Vec<ModelRef>> = HashMap::new();
    for (_, candidates) in categories.resolution_candidates() {
        for (offset, candidate) in candidates.iter().enumerate() {
            let forward = candidates[offset..].to_vec();
            if forward.len() > 1 {
                fallbacks.entry(candidate.clone()).or_insert(forward);
            }
        }
    }
    fallbacks
}

/// Whether `bundle` runs a native library at engine time. Provider-only
/// bundles are left out: their kinds register once at config time
/// ([`crate::provider_kinds`]).
fn is_engine_native_bundle(bundle: &hya_bundle::Bundle) -> bool {
    bundle.runtime().is_some_and(|runtime| {
        runtime.kind == hya_bundle::PreparedRuntimeKind::Native
            && matches!(
                runtime.abi_version,
                Some(2 | hya_tool_loader::ABI_VERSION_V3)
            )
            && runtime.capabilities != [hya_bundle::PreparedNativeCapability::Providers]
    })
}

/// Releases a claimed runtime owner on early return, cancellation, or panic
/// until disarmed when ownership transfers into [`BuiltSessionEngine`].
struct RuntimeOwnerGuard {
    store: SessionStore,
    owner: Option<OwnerRunId>,
}

impl RuntimeOwnerGuard {
    fn new(store: SessionStore, owner: OwnerRunId) -> Self {
        Self {
            store,
            owner: Some(owner),
        }
    }

    fn disarm(&mut self) -> Option<OwnerRunId> {
        self.owner.take()
    }
}

impl Drop for RuntimeOwnerGuard {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take()
            && let Err(error) = self.store.release_runtime_owner(owner)
        {
            tracing::warn!(
                owner = ?owner,
                error = %error,
                "failed to release runtime owner during engine startup cleanup"
            );
        }
    }
}

async fn build_session_engine_with_mcp_defer(
    store: SessionStore,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (InvocationPolicy, config::EngineSettings),
    options: EngineBuildOptions,
) -> anyhow::Result<BuiltSessionEngine> {
    let (invocation_policy, settings) = tool_config;
    let store = match settings.file.projection_cache_budget_bytes {
        Some(bytes) => store.with_projection_cache_budget(bytes),
        None => store,
    };
    let lifecycle = RuntimeTaskOwner::new();
    let owner_run_id = OwnerRunId::new();
    store
        .claim_runtime_owner(owner_run_id)
        .context("claim runtime owner before startup recovery")?;
    let mut owner_guard = RuntimeOwnerGuard::new(store.clone(), owner_run_id);
    // Crash recovery: close every assistant turn a dead process left open
    // (`MessageFinished { cancelled, cause: interrupted }`, open tool parts
    // errored, member rows cancelled) before any turn of this process runs.
    // Indexed, so it only touches sessions a crash left mid-turn.
    store
        .recover_interrupted_turns(owner_run_id)
        .await
        .context("close turns a stopped process left open")?;
    crate::startup_trace::mark("interrupted_turns_recovered", None);
    crate::startup_trace::mark("store_recovery", None);
    let builtins = settings.builtin_bundles().clone();
    let categories = Arc::new(settings.categories()?);
    let router = Arc::new(router);
    let app_host_runtime = Arc::new(crate::host_runtime::AppHostRuntime::new(
        store.clone(),
        owner_run_id,
        settings.resolved_config_file(),
        Arc::clone(&router),
        agent.clone(),
        Arc::clone(&categories),
    ));
    let host_runtime: Arc<dyn hya_runtime_abi::HostRuntime> = app_host_runtime.clone();
    let active =
        crate::installed_bundle_refresh::resolve_active_bundles(&builtins, options.pure).await?;
    for (bundle_id, warning) in &active.unsatisfied {
        tracing::warn!(bundle_id = %bundle_id, "{warning}");
    }
    let known_bundle_tools =
        crate::installed_bundle_refresh::known_bundle_tools(&active.all_installed);
    let registry = hya_core::kernel::tools::standard_registry();
    let mut native = crate::native_bundles::NativeInstall::default();
    let mut native_v3 = Vec::new();
    #[cfg(unix)]
    let governor = Arc::new(crate::native_v3::governor::Control::new(
        settings.admission(),
        settings.has_stream_override(),
    ));
    #[cfg(unix)]
    let mut native_v3_apis = Vec::new();
    #[cfg(unix)]
    let mut native_v3_services = Vec::new();
    let mut startup_native_hooks = BTreeMap::new();
    let catalog = catalog_from_prepared(&active.installed.iter().collect::<Vec<_>>())?;
    for prepared in &active.installed {
        for bundle in prepared
            .bundles()
            .iter()
            .filter(|bundle| is_engine_native_bundle(bundle))
        {
            if hya_tool_loader::is_v3_bundle(bundle) {
                #[cfg(unix)]
                {
                    let (loaded, regs, services) = crate::native_v3::load_with_governor(
                        bundle,
                        &app_host_runtime,
                        catalog
                            .bundles()
                            .is_official(&bundle.identity().id)
                            .then_some(&governor),
                    )?;
                    hya_tool_loader::register_v3_tools(&registry, bundle, &loaded)
                        .map_err(anyhow::Error::msg)?;
                    native.add(&app_host_runtime, bundle, regs)?;
                    native_v3_services.extend(services);
                    if let Some((apis, provider)) = crate::native_v3::apis(bundle, &loaded)? {
                        native_v3_apis.push((
                            bundle.identity().id.clone(),
                            hya_engine::SourceApis::from_provider(apis, provider),
                        ));
                    }
                    let entries = crate::native_v3::hooks::entries(
                        bundle,
                        &loaded,
                        &app_host_runtime,
                        !prepared
                            .bundle_permission_modes(&bundle.identity().id)
                            .is_empty(),
                    )?;
                    for entry in &entries {
                        app_host_runtime
                            .declare_native_v3_hook_points(entry.hook().declared_points());
                        native.hooks.push(entry.clone());
                    }
                    startup_native_hooks.insert(bundle.digest().to_owned(), entries);
                    let loaded = Arc::new(loaded);
                    app_host_runtime.register_native_generation(bundle, &loaded);
                    native_v3.push(loaded);
                }
                #[cfg(not(unix))]
                native_v3.push(Arc::new(hya_tool_loader::load_bundle_v3(bundle)?));
                continue;
            }
            let bundle_id = bundle.identity().id.clone();
            let regs = hya_tool_loader::load_installed_native_bundle(
                &registry,
                bundle,
                Arc::clone(&host_runtime),
            );
            let regs = match regs {
                Ok(regs) => regs,
                Err(hya_tool_loader::LoadError::Library {
                    error: hya_runtime_abi::AbiError::DisabledOrMissing { detail, .. },
                    ..
                }) if dev_skip_missing_bundles() => {
                    tracing::warn!(%bundle_id, %detail, "skipping missing native bundle library in dev layout");
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            native.add(&app_host_runtime, bundle, regs)?;
        }
    }

    let project_plugins = if options.pure || !options.project_plugins {
        crate::project_plugins::ProjectPluginSettings::disabled()
    } else {
        let configured = settings.plugin_ids();
        crate::project_plugins::ProjectPluginSettings::new(host_info()).with_configured_ids(
            plugins
                .iter()
                .map(|spec| spec.id.clone())
                .filter(|id| !configured.contains(id)),
        )
    };
    let defer_mcp = options.defer_mcp && !mcp.is_empty();
    let command_bundles = active
        .installed
        .iter()
        .flat_map(|catalog| catalog.bundles());
    let bundle_commands = hya_server::commands_from_bundles(command_bundles)
        .map_err(|error| anyhow::anyhow!("load bundle command templates: {error}"))?;
    let code_mode = settings.code_mode();
    if !options.pure {
        let child_agents = registry.has_permission(hya_tool::ToolPermission::Task);
        if let Some(tool) = crate::code_mode::tool_for_mode(
            code_mode,
            &settings.resolved_config_file(),
            settings.code_judge().cloned(),
            child_agents,
        ) {
            hya_code_mode::register(&registry, tool).context("register core code-mode tool")?;
        }
    }
    let runtime_registry = RuntimeRegistry::new(registry, catalog)
        .with_skill_discovery(hya_engine::skill_catalog::discover, Vec::new);
    let runtime = Arc::new(runtime_registry.with_pure_skills(options.pure));
    runtime.set_known_bundle_tools(known_bundle_tools);
    let reconciler =
        Arc::new(RuntimeReconciler::new(runtime.clone()).with_io_tasks(lifecycle.io_tasks.clone()));
    let mcp_control = Arc::new(RuntimeMcpControl::new(reconciler.clone()));
    let (permission, asks) = if settings.permissions_store.is_some() {
        PermissionPlane::new(PermissionRules::default())
    } else {
        let rules = PermissionRules::new(vec![
            Rule::new(Action::Read, "*", Mode::Allow),
            Rule::new(Action::Glob, "*", Mode::Allow),
            Rule::new(Action::Grep, "*", Mode::Allow),
        ]);
        PermissionPlane::new_with_policy(rules, invocation_policy)
    };
    let permissions = settings
        .permissions_store
        .as_ref()
        .map(|store| {
            let snapshot = store.snapshot();
            let preset = settings.file.permission_preset.clone();
            let mode = settings.permission_mode_override;
            let policy = config::compile_effective_policy(&snapshot, preset.as_deref(), &[], mode)?;
            Ok::<_, anyhow::Error>(crate::project_scope::RuntimePermissions::new(
                store.clone(),
                preset,
                mode,
                permission.with_policy(policy),
                snapshot,
            ))
        })
        .transpose()?;
    if let Some(permissions) = &permissions {
        permissions.refresh_global().await?;
    }
    let permission = permissions
        .as_ref()
        .map_or(permission, |config| config.global().clone());
    let installed_refresh = InstalledBundleRefresh::new(bundle_registry_path())
        .with_builtin_selection(if options.pure {
            hya_bundle::BuiltinBundleSelection::bare()
        } else {
            builtins
        })
        .with_config_file(settings.resolved_config_file())
        .with_io_tasks(lifecycle.io_tasks.clone())
        .with_host_reads(Arc::new(hya_engine::StoreSessionReads::new(store.clone())))
        .with_host_runtime(app_host_runtime.clone());
    #[cfg(unix)]
    let installed_refresh = installed_refresh.with_startup_native_hooks(startup_native_hooks);
    let catalog_refresh = Arc::new(RuntimeExtensionsRefresh::new(
        crate::ProjectScopeRefresh::new(Arc::new(installed_refresh))
            .with_project_plugins(project_plugins)
            .with_permissions(permissions),
        reconciler.clone(),
        options.pure,
    )?);

    let (interaction, questions) = InteractionPlane::new();

    let bus = EventBus::new(crate::config::resolve_event_bus_capacity());
    let sidecar_environment = Arc::new(BundleSidecarEnvironment::production(
        lifecycle.io_tasks.clone(),
    ));
    let token_accounting = settings.token_accounting();
    let (agent_configuration, agent_efforts) =
        settings.agents(&categories, |model| router.resolve(model).is_some())?;
    let engine = SessionEngine::new(store.clone(), router, runtime, permission, bus)
        .with_rewriters(std::mem::take(&mut native.registrations.rewriters))
        .with_post_write_normalizers(std::mem::take(
            &mut native.registrations.post_write_normalizers,
        ));
    #[cfg(not(unix))]
    engine.configure_stream_governor(settings.admission())?;
    let engine_builder = engine
        .with_pure_context(options.pure)
        .with_hook_chain(std::mem::take(&mut native.hooks))
        .with_uri_schema_handlers(
            std::mem::take(&mut native.registrations.uri_schema_handlers),
            Arc::clone(&host_runtime),
        )
        // Stop/start records use this store's runtime-owner claim.
        .with_runtime_owner(owner_run_id)
        .with_global_reasoning(settings.reasoning())
        .with_catalog_scope_cache(settings.scopes())
        .with_catalog_refresh(catalog_refresh.clone())
        .with_sidecar_environment(sidecar_environment.clone())
        .with_fenced_sidecars(app_host_runtime.fenced_sidecars.clone())
        .with_model_categories(categories.clone())
        // Route `categories:` failover chains into the engine's cross-model
        // plane so turn-time pre-stream failures advance through the ordered
        // candidates instead of failing the whole turn.
        .with_model_fallbacks(category_model_fallbacks(&categories))
        .with_token_accounting(TokenAccounting::new(token_accounting))
        .with_exclusive_tool(
            (!options.pure && code_mode == config::CodeMode::Only)
                .then(|| config::CodeMode::TOOL.to_string()),
        )
        .with_interaction(interaction);

    #[cfg(unix)]
    let engine_builder = engine_builder.with_push_services(
        native_v3_services
            .iter()
            .cloned()
            .map(|service| service as Arc<dyn hya_engine::PushService>)
            .collect(),
    );
    let engine = Arc::new(engine_builder);
    app_host_runtime.attach_engine(&engine);
    #[cfg(unix)]
    governor.attach(&engine)?;
    native.register_with(&engine)?;
    #[cfg(unix)]
    {
        let mut reducers = Vec::new();
        for loaded in &native_v3 {
            if let Some(reducer) = loaded.stateful_reducer()? {
                reducers.push(reducer);
            }
        }
        if !reducers.is_empty() {
            engine.store().set_stateful_reducers(reducers)?;
        }
    }
    #[cfg(unix)]
    for (bundle, apis) in native_v3_apis {
        engine
            .runtime_registry()
            .register_native_api_source(&bundle, apis);
    }
    let agent_model_control = PersistentAgentModelControl::load(
        engine.store().clone(),
        owner_run_id,
        engine.runtime_registry(),
        engine.clone(),
    )
    .await
    .context("load Agent model preferences before engine readiness")?
    .with_categories(categories.clone())
    .with_configuration_snapshot(
        crate::agent_model_config::AgentModelConfigFiles::new(settings.resolved_config_file()),
        agent_configuration,
    )
    .await;
    engine
        .runtime_registry()
        .publish_agent_effort_configuration(agent_efforts);
    let plugin_desired = plugins
        .into_iter()
        .map(|spec| DesiredSource::plugin(SourceId::plugin(spec.id.clone()), spec))
        .collect::<Vec<_>>();
    let mcp_desired = mcp
        .iter()
        .map(|(name, config)| DesiredSource::mcp(SourceId::mcp(name.clone()), config.clone()))
        .collect::<Vec<_>>();

    if defer_mcp {
        let plugin_plan = reconciler
            .replace_desired(plugin_desired.clone())
            .context("plan startup plugin reconciliation")?;
        if let Err(error) = reconciler
            .reconcile_plan(plugin_plan, lifecycle.stop.clone())
            .await
        {
            eprintln!("hya: plugin reconciliation rejected ({error})");
        }

        let mut desired = plugin_desired;
        desired.extend(mcp_desired);
        let deferred_plan = reconciler
            .replace_desired(desired)
            .context("plan deferred MCP reconciliation")?;
        let reconciler_bg = reconciler.clone();
        let stop = lifecycle.stop.clone();
        spawn_service(
            "mcp_reconcile",
            lifecycle.tasks.track_future(async move {
                if let Err(error) = reconciler_bg.reconcile_plan(deferred_plan, stop).await {
                    eprintln!("hya: MCP runtime refresh rejected ({error})");
                }
            }),
        );
    } else {
        let mut desired = plugin_desired;
        desired.extend(mcp_desired);
        let plan = reconciler
            .replace_desired(desired)
            .context("plan startup runtime reconciliation")?;
        if let Err(error) = reconciler
            .reconcile_plan(plan, lifecycle.stop.clone())
            .await
        {
            eprintln!("hya: startup runtime reconciliation rejected ({error})");
        }
    }
    crate::startup_trace::mark("engine_runtime", None);
    app_host_runtime.attach_sidecar_environment(Arc::clone(&sidecar_environment));
    let started_services = native.start_services(&host_runtime).await?;
    engine.register_native_services(started_services.clone());
    #[cfg(unix)]
    for (index, service) in native_v3_services.iter().enumerate() {
        if let Err(error) = service.start().await {
            for running in native_v3_services[..index].iter().rev() {
                let _ = running.stop(FinishCause::Shutdown).await;
            }
            for running in started_services.iter().rev() {
                let _ = running.stop().await;
            }
            anyhow::bail!("start native v3 service `{}`: {error}", service.name());
        }
        match service.health().await {
            Ok(health) => tracing::debug!(service = service.name(), ?health, "v3 service health"),
            Err(error) => {
                tracing::warn!(service = service.name(), %error, "v3 service health check failed")
            }
        }
    }
    if !started_services.is_empty() {
        spawn_service(
            "service_projection_pins",
            lifecycle.tasks.track_future(track_service_session_pins(
                Arc::downgrade(&engine),
                engine.bus().subscribe(),
                lifecycle.stop.clone(),
            )),
        );
    }
    let native_services: Arc<[Arc<dyn hya_runtime_abi::NativeService>]> = started_services.into();
    // Release idle Project scopes (and their plugin/bundle processes) even
    // when nothing binds.
    spawn_service(
        "catalog_scope_sweeper",
        lifecycle.tasks.track_future(run_catalog_scope_sweeper(
            Arc::downgrade(&engine),
            lifecycle.stop.clone(),
            CATALOG_SCOPE_SWEEP_PERIOD,
        )),
    );
    Ok(BuiltSessionEngine {
        engine,
        asks: Some(asks),
        questions: Some(questions),
        mcp_control,
        host_runtime,
        app_host_runtime,
        native_services,
        _native_v3: native_v3,
        #[cfg(unix)]
        native_v3_services,
        bundle_commands,
        lifecycle,
        agent_model_control,
        catalog_refresh,
        runtime_owner: owner_guard.disarm(),
    })
}

// The task owns the guards, so cancellation, exit and unwind release them.
async fn track_service_session_pins(
    engine: std::sync::Weak<SessionEngine>,
    mut events: tokio::sync::broadcast::Receiver<hya_proto::Envelope>,
    stop: tokio_util::sync::CancellationToken,
) {
    use std::collections::HashMap;
    use std::time::Duration;
    use tokio::sync::broadcast::error::RecvError;

    let mut pins = HashMap::new();
    let mut discover = tokio::time::interval(Duration::from_secs(1));
    let mut idle = tokio::time::interval(Duration::from_millis(100));
    discover.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    idle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let (rescan, event) = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            _ = discover.tick() => (true, None),
            _ = idle.tick(), if !pins.is_empty() => (false, None),
            received = events.recv() => match received {
                Ok(envelope) => (false, envelope.event.session()),
                Err(RecvError::Lagged(_)) => (true, None),
                Err(RecvError::Closed) => break,
            },
        };
        let Some(engine) = engine.upgrade() else {
            break;
        };
        let sessions = if rescan {
            let mut sessions = engine.store().in_memory_session_ids();
            let indexed = tokio::select! {
                () = stop.cancelled() => break,
                result = engine.store().indexed_session_ids() => result,
            };
            match indexed {
                Ok(indexed) => sessions.extend(indexed),
                Err(error) => tracing::debug!(%error, "could not discover active service sessions"),
            }
            sessions
        } else {
            Default::default()
        };
        for session in event.into_iter().chain(sessions) {
            if engine.has_legacy_service_work(session) {
                if let std::collections::hash_map::Entry::Vacant(entry) = pins.entry(session) {
                    let scope = tokio::select! {
                        () = stop.cancelled() => return,
                        result = engine.acquire_session_catalog(session) => result,
                    };
                    let scope = match scope {
                        Ok(binding) => Some(binding),
                        Err(error) => {
                            tracing::debug!(%session, %error, "could not resolve service catalog scope");
                            None
                        }
                    };
                    entry.insert((engine.store().pin_projection(session), scope));
                }
            } else {
                pins.remove(&session);
            }
        }
        if event.is_none() {
            pins.retain(|session, _| engine.has_legacy_service_work(*session));
        }
    }
}

/// Spawn the long-lived runtime service `name` and record it as a `service`
/// startup mark, so the startup trace names every service a runtime starts.
/// A runtime-owned service passes its task through the owner's
/// `TaskTracker::track_future`. One-shot and per-request tasks are not services.
pub(crate) fn spawn_service<F>(name: &'static str, task: F) -> tokio::task::JoinHandle<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    crate::startup_trace::mark("service", Some(name));
    tokio::spawn(task)
}

/// How often idle catalog scopes are swept.
const CATALOG_SCOPE_SWEEP_PERIOD: std::time::Duration = std::time::Duration::from_secs(60);

/// Periodically evict catalog scopes and idle workspace readers until `stop`
/// fires or the engine is gone.
async fn run_catalog_scope_sweeper(
    engine: std::sync::Weak<SessionEngine>,
    stop: tokio_util::sync::CancellationToken,
    period: std::time::Duration,
) {
    let mut ticks = tokio::time::interval(period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick completes immediately; start sweeping one period in.
    ticks.tick().await;
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            _ = ticks.tick() => {}
        }
        let Some(engine) = engine.upgrade() else {
            break;
        };
        engine.sweep_catalog_scopes();
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            () = engine.sweep_idle_workspace_readers() => {}
        }
    }
}

/// Engine staged for a server host. A host can prepare its discovery metadata
/// before consuming this value to attach the server controls and interaction bridges.
#[must_use]
pub struct ServerEngine {
    built: BuiltSessionEngine,
    agent: Arc<AgentSpec>,
    default_agent: Option<String>,
    pure: bool,
    pending_discovery: Vec<config::PendingCatalogDiscovery>,
    kinds: Arc<ProviderKinds>,
}

impl ServerEngine {
    /// Build the server engine from its resolved provider and tool policy.
    pub async fn build(store: SessionStore, runtime: RuntimeConfig) -> anyhow::Result<Self> {
        // The server retains the base. Per-turn guidance is resolved by the harness.
        let builtin_selection = runtime.settings.builtin_bundles().clone();
        let catalog = installed_agent_catalog(&builtin_selection, runtime.pure).await?;
        let agent = Arc::new(AgentSpec {
            name: AgentName::new(catalog.default_agent_id()),
            ..agent_base_with_model(&runtime.model, None)
        });
        let tool_config = (runtime.permission, runtime.settings);
        let built = build_session_engine_with_mcp_defer(
            store,
            runtime.router,
            &agent,
            runtime.mcp,
            runtime.plugins,
            tool_config,
            EngineBuildOptions {
                defer_mcp: defer_sideplanes(),
                pure: runtime.pure,
                project_plugins: true,
            },
        )
        .await?;
        Ok(Self {
            built,
            agent,
            default_agent: runtime.default_agent,
            pure: runtime.pure,
            pending_discovery: runtime.pending_discovery,
            kinds: runtime.kinds,
        })
    }

    /// Claim the interaction receivers and attach the application control services.
    pub fn assemble(mut self, hosts: hya_server::HostPolicy) -> anyhow::Result<ServerRuntime> {
        let asks = self.built.take_asks().context("asks receiver missing")?;
        let questions = self
            .built
            .take_questions()
            .context("questions receiver missing")?;
        let engine = self.built.engine();
        let provider_manager = crate::ProviderManager::new(Arc::clone(&engine), self.kinds);
        let bundle_commands = self.built.bundle_commands.clone();
        let permissions = crate::permissions_control::PermissionsManager::new(
            engine.clone(),
            self.built.catalog_refresh.clone(),
        );
        let state = hya_server::AppState::new(engine, self.agent)
            .with_permissions_control(Arc::new(permissions))
            .with_provider_control(Arc::new(provider_manager.clone()))
            .with_question_requests(questions)
            .with_mcp_control(self.built.mcp_control())
            .with_agent_model_control(Arc::new(self.built.agent_model_control()))
            .with_default_agent(self.default_agent)
            .with_pure_guidance(self.pure)
            .with_bundle_commands(bundle_commands)
            .with_allowed_hosts(hosts)
            .with_permission_requests(asks);
        Ok(ServerRuntime {
            built: self.built,
            state,
            provider_manager,
            pending_discovery: self.pending_discovery,
        })
    }
}

/// Full application runtime shared by the daemon and in-process servers.
/// Assembled without bundle control; the host attaches one with
/// [`ServerRuntime::with_bundle_control`].
#[must_use]
pub struct ServerRuntime {
    built: BuiltSessionEngine,
    state: hya_server::AppState,
    provider_manager: crate::ProviderManager,
    pending_discovery: Vec<config::PendingCatalogDiscovery>,
}

impl ServerRuntime {
    /// State shared by the server's HTTP and gRPC bindings.
    pub fn app_state(&self) -> &hya_server::AppState {
        &self.state
    }

    /// Attach the host's relay before building a server from this state.
    pub fn with_relay_host(mut self, relay: hya_server::RelayHost) -> Self {
        self.state = self.state.with_relay_host(relay);
        self
    }

    /// Attach the host's bundle management (`ListBundles`, `InstallBundle`,
    /// `UninstallBundle`, `SetBundleEnabled`). Without it those routes answer
    /// `BUNDLE_CONTROL_UNAVAILABLE`.
    pub fn with_bundle_control(mut self, control: Arc<dyn hya_server::BundleControl>) -> Self {
        self.state = self.state.with_bundle_control(control);
        self
    }

    /// Start deferred provider discovery once, under the live control's mutation lock.
    pub fn spawn_provider_catalog_refresh(
        &mut self,
        report_error: impl FnOnce(anyhow::Error) + Send + 'static,
    ) {
        let pending = std::mem::take(&mut self.pending_discovery);
        if pending.is_empty() {
            return;
        }
        let manager = self.provider_manager.clone();
        let state = self.state.clone();
        tokio::spawn(async move {
            match manager.refresh_pending(pending).await {
                Ok(false) => {}
                Ok(true) => state.notify_catalog_updated(),
                Err(error) => report_error(error),
            }
        });
    }

    /// Admit server restores before starting recovered resident episodes.
    pub async fn resume_interrupted(&self) -> Result<Vec<SessionId>, CoreError> {
        self.built.resume_interrupted(&self.state).await
    }

    /// End streams and fence admission, then drain composition, residents, and
    /// server services. Call `on_fenced` immediately after closing server admission
    /// so the host can signal any secondary listeners to stop accepting.
    pub async fn drain(&self, reason: hya_server::ShutdownReason, on_fenced: impl FnOnce()) {
        self.state.streams().close(reason);
        self.state.begin_shutdown();
        on_fenced();
        self.built.drain(FinishCause::Shutdown).await;
        self.state.shutdown().await;
    }

    /// Report the store exit drain and release database ownership. Hosts call
    /// this after `drain`, once their listeners, relay, and discovery are gone.
    pub async fn finish_shutdown(&mut self) -> Result<(), CoreError> {
        self.built.finish_shutdown().await
    }
}

/// Inputs for [`HyaRuntime::start`] (store path, model, and safety flags).
pub struct RuntimeOptions {
    /// Override default model; `None` uses config / offline default.
    pub model: Option<String>,
    /// SQLite path, or empty string for an in-memory store.
    pub db: String,
    /// When true, bypass permission prompts.
    pub yolo: bool,
    /// Override the preferred primary agent id for new sessions.
    pub default_agent: Option<String>,
    /// When true, skip live config and always use the offline dev provider.
    pub force_offline: bool,
}

/// Holds the built engine for the process lifetime so side
/// planes stay connected until the runtime is dropped.
pub struct HyaRuntime {
    router: axum::Router,
    runtime: ServerRuntime,
}

impl HyaRuntime {
    /// Open the store, resolve providers, build the engine, and install the HTTP router.
    /// The router has no bundle control, so the four bundle routes answer
    /// `BUNDLE_CONTROL_UNAVAILABLE`.
    ///
    /// When `force_offline` is set, uses only [`offline_router`]. Otherwise loads
    /// config via [`resolve_runtime`]. `yolo` forces Bypass permissions and logs
    /// a stderr warning. Returns a runtime whose [`HyaRuntime::router`] can be
    /// served with axum (or inspected by embedders).
    pub async fn start(opts: RuntimeOptions) -> anyhow::Result<Self> {
        let store = open_store(&opts.db).await?;
        let exit_store = store.clone();
        match Self::start_with_store(store, opts).await {
            Ok(runtime) => Ok(runtime),
            Err(error) => {
                exit_store
                    .drain_and_report_exit(hya_store::EXIT_DRAIN_TIMEOUT)
                    .await;
                Err(error)
            }
        }
    }

    async fn start_with_store(store: SessionStore, opts: RuntimeOptions) -> anyhow::Result<Self> {
        let runtime = if opts.force_offline {
            let mut runtime = offline_runtime(
                opts.model,
                false,
                crate::provider_kinds::load(&hya_bundle::BuiltinBundleSelection::default(), false)
                    .await?,
            )
            .with_active_permissions()?;
            runtime.default_agent = opts.default_agent;
            runtime
        } else {
            let mut runtime = resolve_runtime(opts.model, RuntimeFlags::default()).await?;
            if opts.default_agent.is_some() {
                runtime.default_agent = opts.default_agent;
            }
            runtime
        }
        .with_yolo(opts.yolo);
        if opts.yolo {
            eprintln!("hya: --yolo bypasses tool permission prompts");
        }
        let runtime = ServerEngine::build(store, runtime)
            .await?
            .assemble(hya_server::HostPolicy::loopback())?;
        if let Err(error) = runtime.app_state().restore_saved_permissions().await {
            tracing::warn!(%error, "failed to restore saved permission grants");
        }
        runtime.resume_interrupted().await?;
        let router = hya_server::router(runtime.app_state().clone());
        Ok(Self { router, runtime })
    }

    /// Shut down server admission, runtime services, and the database owner.
    pub async fn shutdown(&mut self) -> Result<(), CoreError> {
        self.runtime
            .drain(hya_server::ShutdownReason::Stop, || {})
            .await;
        self.runtime.finish_shutdown().await
    }

    /// Axum router for the v1 HTTP surface (from [`hya_server::router`]).
    pub fn router(&self) -> &axum::Router {
        &self.router
    }

    /// Shared session engine for in-process callers (same instance the router uses).
    #[must_use]
    pub fn engine(&self) -> Arc<SessionEngine> {
        self.runtime.built.engine()
    }

    /// Clone of the HTTP `AppState` wrapped by the router.
    #[must_use]
    pub fn app_state(&self) -> hya_server::AppState {
        self.runtime.app_state().clone()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod open_store_tests {
    use super::{HyaRuntime, RuntimeOptions, open_store, open_store_or_memory};

    #[tokio::test]
    async fn open_store_is_strict_while_open_store_or_memory_falls_back() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hya-open-store-split-{}-{}",
            std::process::id(),
            nanos
        ));
        // One directory-db path per check: an open that outlives its timeout
        // keeps that path's owner lock briefly, so the checks must not share it.
        let blocker = |name: &str| {
            let blocker = dir.join(name);
            std::fs::create_dir_all(&blocker).unwrap();
            blocker.to_string_lossy().into_owned()
        };

        let strict_err = match open_store(&blocker("strict")).await {
            Ok(_) => panic!("strict open_store must fail on directory db"),
            Err(err) => err,
        };
        assert!(
            strict_err.to_string().contains("open store"),
            "{strict_err}"
        );

        let runtime_err = match HyaRuntime::start(RuntimeOptions {
            db: blocker("runtime"),
            model: None,
            default_agent: None,
            yolo: false,
            force_offline: true,
        })
        .await
        {
            Ok(_) => panic!("HyaRuntime::start must fail on directory db"),
            Err(err) => err,
        };
        assert!(
            runtime_err.to_string().contains("open store"),
            "{runtime_err}"
        );

        let fallback = match open_store_or_memory(&blocker("fallback")).await {
            Ok(store) => store,
            Err(err) => panic!("open_store_or_memory must fall back on directory db: {err:#}"),
        };
        assert!(fallback.memory_fallback().is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn runtime_owner_guard_releases_on_drop_unless_disarmed() {
        let store = hya_store::SessionStore::connect_memory().await.unwrap();
        let first = hya_proto::OwnerRunId::new();
        store.claim_runtime_owner(first).unwrap();
        {
            let _guard = super::RuntimeOwnerGuard::new(store.clone(), first);
            // While held, another owner cannot claim the store.
            assert!(
                store
                    .claim_runtime_owner(hya_proto::OwnerRunId::new())
                    .is_err()
            );
        }
        // Dropping the guard released `first`, so `second` can now claim cleanly.
        let second = hya_proto::OwnerRunId::new();
        store.claim_runtime_owner(second).unwrap();
        let disarmed = {
            let mut guard = super::RuntimeOwnerGuard::new(store.clone(), second);
            guard.disarm()
        };
        assert_eq!(disarmed, Some(second));
        // Still owned because the guard was disarmed before drop.
        assert!(
            store
                .claim_runtime_owner(hya_proto::OwnerRunId::new())
                .is_err()
        );
        store.release_runtime_owner(second).unwrap();
    }
}
