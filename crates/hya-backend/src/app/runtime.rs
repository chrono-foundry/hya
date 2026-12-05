//! Backend runtime bootstrap: config → store → session engine → optional HTTP router.
//!
//! Call [`resolve_runtime`] (or build a [`RuntimeConfig`] offline), open a store with
//! [`open_store`], and assemble a [`BuiltSessionEngine`] via [`build_session_engine`]
//! or a server through [`ServerEngine`].

use crate::app::provider_kinds::ProviderKinds;

// allow: SIZE_OK — reviewed Phase 1 keeps backend bootstrap glue in this public API module.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::bundle::BundleCatalog;
use crate::core_kernel::CoreError;
use crate::engine::agent_catalog::AgentCatalog;
use crate::engine::{
    AgentSpec, CategoryRegistry, DRAIN_DEADLINE, EventBus, RuntimeRegistry, SessionEngine,
    TokenAccounting, TurnDrainReport,
};
use anyhow::Context as _;

// Single discovery/date implementation lives in crate::engine; re-export for callers.
use crate::plugin::HostInfo;
use crate::plugin::config::PluginSpec;
use crate::plugin::mcp::McpServerConfig;
use crate::provider::{DevProvider, ProviderCatalogSnapshot, ProviderRouter, ReasoningEffort};
use crate::store::SessionStore;
use crate::tool::{
    Action, AskRequest, InteractionPlane, InvocationPolicy, Mode, PermissionModel, PermissionPlane,
    PermissionRules, QuestionRequest, Rule,
};
use hya_native_v3_wire::domain::{AgentName, FinishCause, ModelRef, OwnerRunId, SessionId};
#[cfg(test)]
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

use crate::app::agent_model_control::PersistentAgentModelControl;
use crate::app::bundle_runtime::sidecar::environment::BundleSidecarEnvironment;
use crate::app::config;
use crate::app::runtime_mcp_control::RuntimeMcpControl;
use crate::app::runtime_reconcile::{DesiredSource, RuntimeReconciler, SourceId};
use crate::app::{InstalledBundleRefresh, bundle_registry_path, plugins};

/// Agent catalog for a core-only process.
pub fn builtin_agent_catalog() -> anyhow::Result<Arc<AgentCatalog>> {
    catalog_from_prepared(&[])
}

fn catalog_from_prepared(
    prepared: &[&crate::bundle::PreparedCatalog],
) -> anyhow::Result<Arc<AgentCatalog>> {
    let bundles = BundleCatalog::from_verified_catalogs(prepared)?;
    Ok(Arc::new(AgentCatalog::new(Arc::new(bundles))?))
}

/// Resolve the default agent and roster of the selected installed bundles.
///
/// # Errors
/// The registry cannot be read or the bundle catalog has conflicting agents.
pub(crate) async fn installed_agent_catalog(
    selection: &crate::bundle::BuiltinBundleSelection,
    pure: bool,
) -> anyhow::Result<Arc<AgentCatalog>> {
    let active =
        crate::app::installed_bundle_refresh::resolve_active_bundles(selection, pure).await?;
    catalog_from_prepared(&active.installed.iter().collect::<Vec<_>>())
}

/// Standalone [`crate::tool::ToolRegistry`] containing the six registry-backed
/// standard `hya-bare` tools (`read`, `write`, `edit`, `bash`, `grep`, `skill`).
/// Combined with the two kernel-exclusive primitives (`todo`, `rewrite`), this
/// forms the complete 8-tool `hya-bare` surface (ADR-0039).
#[must_use]
pub fn bare_tool_registry() -> crate::tool::ToolRegistry {
    crate::core_kernel::kernel::tools::standard_registry()
}

/// Host identity sent to plugins during `initialize` (`name` + crate version).
pub fn host_info() -> HostInfo {
    HostInfo {
        name: "hya".to_string(),
        version: crate::version::BACKEND_VERSION.to_string(),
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
pub(crate) const HARNESS_AGENT_BASE: &str = "You are hya, a coding agent.";

/// Built-in root-session agent id used when neither an explicit override nor
/// config `default_agent` selects one. Matches `serve`'s own fallback
/// (`ServerState.default_agent`, then this same built-in agent).
pub(crate) const BUILTIN_DEFAULT_AGENT_ID: &str = crate::engine::MAIN_AGENT_ID;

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
pub(crate) fn agent_base_for_runtime(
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
pub(crate) fn agent_for_runtime(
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
pub(crate) async fn resolve_headless_agent_name(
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
            CoreError::bundle(crate::bundle::BundleError::UnknownAgentId {
                agent_id: candidate.to_string(),
            })
        })
}

/// First-run guidance produced when no usable config is found and hya falls
/// back to the offline echo provider.
///
/// It is carried as *data* on [`RuntimeConfig`] rather than printed at the point
/// of resolution: that keeps it out of machine-readable surfaces (JSONL RPC,
/// `exec`/`-p` piping, `serve`), which never call [`OfflineNotice::render`]. Only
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
    pub pending_discovery: Vec<crate::app::config::PendingCatalogDiscovery>,
    /// `--pure`: load no external AGENTS.md context, MCP servers, or plugins.
    /// Websearch keeps its own configuration; builtin tools and the embedded
    /// skill catalog are unaffected.
    pub pure: bool,
    /// Parsed startup settings for engine composition.
    pub settings: config::EngineSettings,
    /// Preloaded active bundles from startup resolution so `ServerEngine::build`
    /// and `InstalledBundleRefresh` reuse one `BundleRegistry` open instead of
    /// connecting three times.
    pub(crate) active_bundles: Option<crate::app::installed_bundle_refresh::ActiveBundles>,
}

/// Read a non-empty [`crate::bundle::BUILTIN_BUNDLES_ENV`] value from the process
/// environment.
pub(crate) fn env_builtin_bundles() -> Option<String> {
    std::env::var(crate::bundle::BUILTIN_BUNDLES_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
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
    /// parsed by [`crate::bundle::BuiltinBundleSelection::parse_spec`]. Takes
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
    pub(crate) fn with_yolo(mut self, yolo: bool) -> Self {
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
    pub(crate) fn with_active_permissions(mut self) -> anyhow::Result<Self> {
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
    pub(crate) fn with_flags(mut self, flags: RuntimeFlags) -> Self {
        if flags.bare {
            self.settings
                .set_builtin_bundles(crate::bundle::BuiltinBundleSelection::bare());
            self.default_agent = None;
            self.active_bundles = None;
        } else if let Some(spec) = flags.bundles.as_deref()
            && let Ok(selection) = crate::bundle::BuiltinBundleSelection::parse_spec(spec)
        {
            if !selection.is_enabled("hya/core-agents")
                && self.default_agent.as_deref() == Some(BUILTIN_DEFAULT_AGENT_ID)
            {
                self.default_agent = None;
            }
            self.settings.set_builtin_bundles(selection);
            self.active_bundles = None;
        }
        if flags.pure {
            self.mcp.clear();
            self.plugins.clear();
            self.pure = true;
            self.active_bundles = None;
        }
        self
    }
}

/// The `--bare`/`--bundles`/`HYA_BUILTIN_BUNDLES` selection when one overrides config.
fn selection_override(
    bare: bool,
    bundles: Option<&str>,
) -> anyhow::Result<Option<crate::bundle::BuiltinBundleSelection>> {
    if bare && bundles.is_some() {
        anyhow::bail!(
            "`--bare` cannot be combined with `--bundles`; omit `--bare` or pass `--bundles bare`"
        );
    }
    if bare {
        return Ok(Some(crate::bundle::BuiltinBundleSelection::bare()));
    }
    if let Some(spec) = bundles {
        return Ok(Some(crate::bundle::BuiltinBundleSelection::parse_spec(
            spec,
        )?));
    }
    env_builtin_bundles()
        .map(|spec| {
            crate::bundle::BuiltinBundleSelection::parse_spec(&spec)
                .with_context(|| format!("parse {}={spec:?}", crate::bundle::BUILTIN_BUNDLES_ENV))
        })
        .transpose()
}

/// The built-in bundle selection: flags, then `HYA_BUILTIN_BUNDLES`, then config.
pub(crate) fn builtin_selection_for(
    bare: bool,
    bundles: Option<&str>,
) -> anyhow::Result<crate::bundle::BuiltinBundleSelection> {
    selection_override(bare, bundles)?.map_or_else(config::configured_builtin_bundles, Ok)
}

#[must_use]
pub(crate) fn offline_runtime(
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
        active_bundles: None,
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
        selection_override(true, flags.bundles.as_deref())?;
    }
    let parsed = config::parse()?;
    let overridden = selection_override(flags.bare, flags.bundles.as_deref())?;
    let selection = overridden.clone().unwrap_or_else(|| {
        parsed
            .as_ref()
            .map_or_else(Default::default, |parsed| parsed.builtin_bundles().clone())
    });
    let active_bundles =
        crate::app::installed_bundle_refresh::resolve_active_bundles(&selection, flags.pure)
            .await?;
    let kinds = crate::app::provider_kinds::load_from_active(&active_bundles).await?;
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
    if overridden.is_some() {
        if !selection.is_enabled("hya/core-agents")
            && runtime.default_agent.as_deref() == Some(BUILTIN_DEFAULT_AGENT_ID)
        {
            runtime.default_agent = None;
        }
        runtime.settings.set_builtin_bundles(selection);
    }
    runtime.settings.startup_provider_kinds = Some(Arc::clone(&runtime.kinds));
    let mut runtime = runtime.with_flags(flags);
    runtime.active_bundles = Some(active_bundles);
    Ok(runtime)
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
        active_bundles: None,
    })
}

/// A runtime store open failure with its SQLite or ownership error as the source.
#[derive(Debug, thiserror::Error)]
#[error("{context}")]
pub(crate) struct RuntimeStoreOpenError {
    context: String,
    #[source]
    source: crate::store::StoreError,
}

impl RuntimeStoreOpenError {
    /// Whether another runtime owns the database before SQLite opens.
    #[must_use]
    pub(crate) fn is_owner_busy(&self) -> bool {
        matches!(self.source, crate::store::StoreError::RuntimeOwnerBusy)
    }

    fn into_anyhow(self) -> anyhow::Error {
        anyhow::Error::new(self.source).context(self.context)
    }
}

/// Reserve ownership and open a SQLite runtime store. File-open failures and
/// timeouts are returned to the caller.
pub(crate) async fn open_runtime_store(db: &str) -> Result<SessionStore, RuntimeStoreOpenError> {
    open_runtime_store_with_fallback(db, false).await
}

/// Reserve ownership before opening a runtime store, falling back to memory on
/// open timeout or storage fault. Contention remains an error.
pub(crate) async fn open_runtime_store_or_memory(
    db: &str,
) -> Result<SessionStore, RuntimeStoreOpenError> {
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

use crate::server::RuntimeTaskOwner;

/// Public aggregate returned by [`build_session_engine`].
///
/// Owns engine products plus composition services and request handlers. Not `Clone`.
/// Callers must keep this value until they finish using the engine and then call
/// [`shutdown`](BuiltSessionEngine::shutdown) (or drop for a nonblocking fallback).
#[must_use]
pub struct BuiltSessionEngine {
    engine: Arc<SessionEngine>,
    agent_model_control: PersistentAgentModelControl,
    catalog_refresh: Arc<crate::app::ProjectScopeRefresh>,
    provider_manager: Arc<crate::app::ProviderManager>,
    asks: Option<tokio::sync::mpsc::UnboundedReceiver<AskRequest>>,
    questions: Option<tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>>,
    mcp_control: Arc<dyn crate::server::McpControl>,
    host_runtime: Arc<dyn crate::tool::host_runtime::HostRuntime>,
    pub(crate) app_host_runtime: Arc<crate::app::host_runtime::AppHostRuntime>,
    lifecycle: RuntimeTaskOwner,
    #[cfg(all(unix, test))]
    installed_refresh: Arc<InstalledBundleRefresh>,
    #[cfg(unix)]
    deferred_services_ready: Option<tokio::sync::watch::Receiver<bool>>,
    runtime_owner: Option<OwnerRunId>,
}

impl BuiltSessionEngine {
    /// Shared session engine handle.
    #[must_use]
    pub fn engine(&self) -> Arc<SessionEngine> {
        Arc::clone(&self.engine)
    }

    /// Host runtime handle backing native RPC and drivers.
    #[must_use]
    pub fn host_runtime(&self) -> Arc<dyn crate::tool::host_runtime::HostRuntime> {
        Arc::clone(&self.host_runtime)
    }

    /// The driver registered as `name` (`<bundle-id>:<name>`), or `None`
    /// when no enabled bundle exports it.
    #[must_use]
    pub(crate) fn driver(
        &self,
        name: &str,
    ) -> Option<Arc<dyn crate::tool::host_runtime::NativeDriver>> {
        self.app_host_runtime.driver(name)
    }

    /// Shared durable Agent model preference control for backend and server surfaces.
    #[must_use]
    pub(crate) fn agent_model_control(&self) -> PersistentAgentModelControl {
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
    pub(crate) async fn effective_root_model(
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
    pub(crate) fn take_questions(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>> {
        self.questions.take()
    }

    /// MCP control plane handle.
    #[must_use]
    pub(crate) fn mcp_control(&self) -> Arc<dyn crate::server::McpControl> {
        Arc::clone(&self.mcp_control)
    }

    /// Admit every daemon restore, then dispatch `runtime.restored`: a
    /// restore turn owns its root lease before a bundle's recovered work can
    /// wake it.
    pub(crate) async fn resume_interrupted(
        &self,
        state: &crate::server::AppState,
    ) -> Result<Vec<SessionId>, CoreError> {
        let restored = state.resume_interrupted_turns().await;
        #[cfg(unix)]
        if let Some(mut ready_rx) = self.deferred_services_ready.clone() {
            let engine = Arc::clone(&self.engine);
            let stop = self.lifecycle.stop.clone();
            spawn_service(
                "runtime_restored",
                self.lifecycle.tasks.track_future(async move {
                    while !*ready_rx.borrow_and_update() {
                        if stop.is_cancelled() || ready_rx.changed().await.is_err() {
                            return;
                        }
                    }
                    if stop.is_cancelled() {
                        return;
                    }
                    if let Err(error) = engine.notify_runtime_restored().await {
                        tracing::warn!(%error, "deferred runtime.restored hook failed");
                    }
                }),
            );
            return Ok(restored);
        }
        self.engine.notify_runtime_restored().await?;
        Ok(restored)
    }

    /// Graceful stop of every in-flight turn in every session: new turns are
    /// refused, composition intake stops, then active turns are cancelled with
    /// `cause` while every native service stops, all within one
    /// [`DRAIN_DEADLINE`]. The owned future can be passed to a server
    /// shutdown callback. Idempotent; the first cause wins.
    pub(crate) fn drain(
        &self,
        cause: FinishCause,
    ) -> impl std::future::Future<Output = TurnDrainReport> + Send + 'static + use<> {
        let engine = self.engine.clone();
        let shutdown = self.lifecycle.shutdown();
        let io_tasks = self.lifecycle.io_tasks.clone();
        async move {
            engine.begin_drain(cause);
            shutdown.await;
            let report = engine.drain_turns(cause, DRAIN_DEADLINE).await;
            engine.runtime_registry().shutdown_sources().await;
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
            .drain_and_report_exit(crate::store::EXIT_DRAIN_TIMEOUT)
            .await;
        if let Some(owner) = self.runtime_owner {
            self.engine.store().release_runtime_owner(owner)?;
            self.runtime_owner = None;
        }
        Ok(())
    }
}

/// When true (default), MCP connect runs after the engine is built so HTTP can
/// listen without waiting on child process handshakes. Set `HYA_DEFER_SIDEPLANES=0`
/// to restore the classic await-before-listen path.
fn defer_sideplanes() -> bool {
    std::env::var("HYA_DEFER_SIDEPLANES").map_or(true, |value| {
        !["0", "false", "off", "no"].contains(&value.trim().to_ascii_lowercase().as_str())
    })
}

/// How [`build_session_engine`] composes the engine.
#[derive(Clone, Copy, Debug)]
pub struct EngineBuild {
    /// `--pure`: no MCP, plugins, installed bundles, skills, or Code Mode.
    pub pure: bool,
    /// Load `.hya/plugins` from trusted Project roots.
    pub project_plugins: bool,
    /// Connect MCP servers in a background service (`HYA_DEFER_SIDEPLANES`).
    pub defer_mcp: bool,
    /// Defer `dlopen` + `Service::start` of descriptor-cache-hit native v3
    /// service bundles into a tracked startup background task so HTTP listen
    /// and initial hydration do not block on service shared libraries.
    pub defer_cached_services: bool,
}

impl Default for EngineBuild {
    fn default() -> Self {
        Self {
            pure: false,
            project_plugins: true,
            defer_mcp: defer_sideplanes(),
            defer_cached_services: false,
        }
    }
}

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

/// Claim the store, recover interrupted turns, and assemble the session engine.
pub async fn build_session_engine(
    store: SessionStore,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (InvocationPolicy, config::EngineSettings),
    options: EngineBuild,
) -> anyhow::Result<BuiltSessionEngine> {
    build_session_engine_inner(
        store,
        router,
        agent,
        mcp,
        plugins,
        tool_config,
        options,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn build_session_engine_inner(
    store: SessionStore,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (InvocationPolicy, config::EngineSettings),
    options: EngineBuild,
    preloaded_bundles: Option<crate::app::installed_bundle_refresh::PreloadedRegistry>,
) -> anyhow::Result<BuiltSessionEngine> {
    let (invocation_policy, mut settings) = tool_config;
    let startup_provider_kinds = settings.startup_provider_kinds.take();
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
    crate::app::startup_trace::mark("interrupted_turns_recovered", None);
    crate::app::startup_trace::mark("store_recovery", None);
    let builtins = settings.builtin_bundles().clone();
    let categories = Arc::new(settings.categories()?);
    let router = Arc::new(router);
    let app_host_runtime = crate::app::host_runtime::AppHostRuntime::new(
        store.clone(),
        owner_run_id,
        settings.resolved_config_file(),
        #[cfg(test)]
        Arc::clone(&router),
        agent.clone(),
        Arc::clone(&categories),
    );
    #[cfg(unix)]
    let app_host_runtime =
        app_host_runtime.with_governor(settings.admission(), settings.has_stream_override());
    let app_host_runtime = Arc::new(app_host_runtime);
    let host_runtime: Arc<dyn crate::tool::host_runtime::HostRuntime> = app_host_runtime.clone();
    let registry = crate::core_kernel::kernel::tools::standard_registry();
    let catalog = catalog_from_prepared(&[])?;

    let project_plugins = if options.pure || !options.project_plugins {
        crate::app::project_plugins::ProjectPluginSettings::disabled()
    } else {
        let configured = settings.plugin_ids();
        crate::app::project_plugins::ProjectPluginSettings::new(host_info()).with_configured_ids(
            plugins
                .iter()
                .map(|spec| spec.id.clone())
                .filter(|id| !configured.contains(id)),
        )
    };
    let defer_mcp = options.defer_mcp && !mcp.is_empty();
    let code_mode = settings.code_mode();
    let runtime_registry = RuntimeRegistry::new(registry, catalog)
        .with_skill_discovery(crate::engine::skill_catalog::discover, Vec::new);
    let runtime_registry = if !options.pure
        && let Some(tool) = crate::app::code_mode::tool_for_mode(
            code_mode,
            &settings.resolved_config_file(),
            settings.code_judge().cloned(),
            false,
        ) {
        let agent_tool = crate::app::code_mode::tool_for_mode(
            code_mode,
            &settings.resolved_config_file(),
            settings.code_judge().cloned(),
            true,
        )
        .context("configured code mode must offer an agent tool")?;
        runtime_registry.with_tool_configuration(move |registry| {
            let tool = if registry.has_permission(crate::tool::ToolPermission::Task) {
                Arc::clone(&agent_tool)
            } else {
                Arc::clone(&tool)
            };
            crate::code_mode::register(registry, tool)?;
            Ok(())
        })?
    } else {
        runtime_registry
    };
    let runtime = Arc::new(runtime_registry.with_pure_skills(options.pure));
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
            Ok::<_, anyhow::Error>(crate::app::project_scope::RuntimePermissions::new(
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
            crate::bundle::BuiltinBundleSelection::bare()
        } else {
            builtins
        })
        .with_config_file(settings.resolved_config_file())
        .with_io_tasks(lifecycle.io_tasks.clone())
        .with_host_reads(Arc::new(crate::engine::StoreSessionReads::new(
            store.clone(),
        )))
        .with_host_runtime(app_host_runtime.clone())
        .with_startup_provider_kinds(startup_provider_kinds.clone())
        .with_preloaded_registry(preloaded_bundles)
        .with_defer_cached_services(options.defer_cached_services);
    let installed_refresh = Arc::new(installed_refresh);
    let catalog_refresh = Arc::new(
        crate::app::ProjectScopeRefresh::new(Arc::clone(&installed_refresh))
            .with_project_plugins(project_plugins)
            .with_permissions(permissions)
            .with_config_plugins(reconciler.clone(), options.pure)?,
    );

    let (interaction, questions) = InteractionPlane::new();

    let bus = EventBus::new(crate::app::config::resolve_event_bus_capacity());
    let sidecar_environment = Arc::new(BundleSidecarEnvironment::production(
        lifecycle.io_tasks.clone(),
    ));
    let token_accounting = settings.token_accounting();
    let compact_max_context = settings.compact_max_context();
    let (agent_configuration, agent_efforts) =
        settings.agents(&categories, |model| router.resolve(model).is_some())?;
    let engine = SessionEngine::new(store.clone(), router, runtime, permission, bus);
    #[cfg(not(unix))]
    engine.configure_stream_governor(settings.admission())?;
    let engine_builder = engine
        .with_pure_context(options.pure)
        // Stop/start records use this store's runtime-owner claim.
        .with_runtime_owner(owner_run_id)
        .with_global_reasoning(settings.reasoning())
        .with_catalog_scope_cache(settings.scopes())
        .with_bundle_session_idle(settings.bundle_session_idle())
        .with_catalog_refresh(catalog_refresh.clone())
        .with_sidecar_environment(sidecar_environment.clone())
        .with_fenced_sidecars(app_host_runtime.fenced_sidecars.clone())
        .with_model_categories(categories.clone())
        // Route `categories:` failover chains into the engine's cross-model
        // plane so turn-time pre-stream failures advance through the ordered
        // candidates instead of failing the whole turn.
        .with_model_fallbacks(category_model_fallbacks(&categories))
        .with_token_accounting(TokenAccounting::new(token_accounting))
        .with_compact_max_context(compact_max_context)
        .with_code_tool(
            (!options.pure && code_mode != config::CodeMode::Normal)
                .then(|| config::CodeMode::TOOL.to_string()),
            code_mode == config::CodeMode::Only,
        )
        .with_interaction(interaction);

    let engine = Arc::new(engine_builder);
    let provider_manager = Arc::new(crate::app::ProviderManager::new(
        Arc::clone(&engine),
        startup_provider_kinds.unwrap_or_else(|| Arc::new(ProviderKinds::core())),
    ));
    installed_refresh.attach_providers(&provider_manager);
    app_host_runtime.attach_engine(&engine);
    app_host_runtime.attach_sidecar_environment(Arc::clone(&sidecar_environment));
    #[cfg(unix)]
    app_host_runtime.governor().attach(&engine)?;
    match installed_refresh
        .refresh_watched(&engine.runtime_registry())
        .await
    {
        Ok(_) => {}
        Err(CoreError::BundleRefresh(errors)) => {
            for (bundle_id, error) in errors {
                tracing::warn!(%bundle_id, %error, "initial bundle publication skipped a source");
            }
        }
        Err(error) => return Err(error.into()),
    }
    #[cfg(unix)]
    let deferred_services_ready = {
        let deferred_services = installed_refresh.take_deferred_services();
        if !deferred_services.is_empty() {
            let (all_tx, all_rx) = tokio::sync::watch::channel(false);
            let stop = lifecycle.stop.clone();
            spawn_service(
                "native_v3_services",
                lifecycle.tasks.track_future(async move {
                    futures::future::join_all(deferred_services.into_iter().map(|(native, tx)| {
                        let stop = stop.clone();
                        async move {
                            if !stop.is_cancelled()
                                && let Err(error) = native.start_services().await
                            {
                                tracing::warn!(
                                    bundle = native.loaded.description.bundle_id,
                                    %error,
                                    "deferred native v3 service start failed"
                                );
                            }
                            let _ = tx.send(true);
                        }
                    }))
                    .await;
                    let _ = all_tx.send(true);
                }),
            );
            Some(all_rx)
        } else {
            None
        }
    };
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
        crate::app::agent_model_config::AgentModelConfigFiles::new(settings.resolved_config_file()),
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
    crate::app::startup_trace::mark("engine_runtime", None);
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
        lifecycle,
        agent_model_control,
        catalog_refresh,
        provider_manager,
        #[cfg(all(unix, test))]
        installed_refresh,
        #[cfg(unix)]
        deferred_services_ready,
        runtime_owner: owner_guard.disarm(),
    })
}

/// Spawn the long-lived runtime service `name` and record it as a `service`
/// startup mark, so the startup trace names every service a runtime starts.
/// A runtime-owned service passes its task through the owner's
/// `TaskTracker::track_future`. One-shot and per-request tasks are not services.
pub(crate) fn spawn_service<F>(name: &'static str, task: F) -> tokio::task::JoinHandle<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    crate::app::startup_trace::mark("service", Some(name));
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
}

impl ServerEngine {
    /// Build the server engine from its resolved provider and tool policy.
    pub async fn build(store: SessionStore, mut runtime: RuntimeConfig) -> anyhow::Result<Self> {
        // The server retains the base. Per-turn guidance is resolved by the harness.
        let builtin_selection = runtime.settings.builtin_bundles().clone();
        let (catalog, preloaded_bundles) = match runtime.active_bundles.take() {
            Some(active) => {
                let catalog = catalog_from_prepared(&active.installed.iter().collect::<Vec<_>>())?;
                (catalog, active.preloaded)
            }
            None => (
                installed_agent_catalog(&builtin_selection, runtime.pure).await?,
                None,
            ),
        };
        let agent = Arc::new(AgentSpec {
            name: AgentName::new(catalog.default_agent_id()),
            ..agent_base_with_model(&runtime.model, None)
        });
        let tool_config = (runtime.permission, runtime.settings);
        let built = build_session_engine_inner(
            store,
            runtime.router,
            &agent,
            runtime.mcp,
            runtime.plugins,
            tool_config,
            EngineBuild {
                pure: runtime.pure,
                defer_cached_services: defer_sideplanes(),
                ..EngineBuild::default()
            },
            preloaded_bundles,
        )
        .await?;
        Ok(Self {
            built,
            agent,
            default_agent: runtime.default_agent,
            pure: runtime.pure,
            pending_discovery: runtime.pending_discovery,
        })
    }

    /// Claim the interaction receivers, attach the application control
    /// services, let `configure` add the host's settings (allowed hosts,
    /// relay, bundle control), and start the server state.
    pub fn assemble(
        mut self,
        configure: impl FnOnce(crate::server::AppStateBuilder) -> crate::server::AppStateBuilder,
    ) -> anyhow::Result<ServerRuntime> {
        let asks = self.built.take_asks().context("asks receiver missing")?;
        let questions = self
            .built
            .take_questions()
            .context("questions receiver missing")?;
        let engine = self.built.engine();
        let provider_manager = Arc::clone(&self.built.provider_manager);
        let permissions = crate::app::permissions_control::PermissionsManager::new(
            engine.clone(),
            self.built.catalog_refresh.clone(),
        );
        let state = crate::server::AppState::builder(engine, self.agent)
            .with_permissions_control(Arc::new(permissions))
            .with_provider_control(provider_manager.clone())
            .with_question_requests(questions)
            .with_mcp_control(self.built.mcp_control())
            .with_agent_model_control(self.built.agent_model_control())
            .with_default_agent(self.default_agent)
            .with_pure_guidance(self.pure)
            .with_permission_requests(asks);
        let state = configure(state).build();
        Ok(ServerRuntime {
            built: self.built,
            state,
            provider_manager,
            pending_discovery: self.pending_discovery,
        })
    }
}

/// Full application runtime shared by the daemon and in-process servers.
#[must_use]
pub struct ServerRuntime {
    built: BuiltSessionEngine,
    state: crate::server::AppState,
    provider_manager: Arc<crate::app::ProviderManager>,
    pending_discovery: Vec<config::PendingCatalogDiscovery>,
}

impl ServerRuntime {
    /// State shared by the server's HTTP and gRPC bindings.
    pub fn app_state(&self) -> &crate::server::AppState {
        &self.state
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
    pub(crate) async fn resume_interrupted(&self) -> Result<Vec<SessionId>, CoreError> {
        self.built.resume_interrupted(&self.state).await
    }

    /// End streams and fence admission, then drain composition, residents, and
    /// server services. Call `on_fenced` immediately after closing server admission
    /// so the host can signal any secondary listeners to stop accepting.
    pub async fn drain(&self, reason: crate::server::ShutdownReason, on_fenced: impl FnOnce()) {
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

#[cfg(test)]
mod tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod open_store_tests {
    use super::*;

    async fn open_store_or_memory(db: &str) -> anyhow::Result<SessionStore> {
        open_runtime_store_or_memory(db)
            .await
            .map_err(RuntimeStoreOpenError::into_anyhow)
    }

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

        let fallback = match open_store_or_memory(&blocker("fallback")).await {
            Ok(store) => store,
            Err(err) => panic!("open_store_or_memory must fall back on directory db: {err:#}"),
        };
        assert!(fallback.memory_fallback().is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn runtime_owner_guard_releases_on_drop_unless_disarmed() {
        let store = crate::store::SessionStore::connect_memory().await.unwrap();
        let first = hya_native_v3_wire::domain::OwnerRunId::new();
        store.claim_runtime_owner(first).unwrap();
        {
            let _guard = super::RuntimeOwnerGuard::new(store.clone(), first);
            // While held, another owner cannot claim the store.
            assert!(
                store
                    .claim_runtime_owner(hya_native_v3_wire::domain::OwnerRunId::new())
                    .is_err()
            );
        }
        // Dropping the guard released `first`, so `second` can now claim cleanly.
        let second = hya_native_v3_wire::domain::OwnerRunId::new();
        store.claim_runtime_owner(second).unwrap();
        let disarmed = {
            let mut guard = super::RuntimeOwnerGuard::new(store.clone(), second);
            guard.disarm()
        };
        assert_eq!(disarmed, Some(second));
        // Still owned because the guard was disarmed before drop.
        assert!(
            store
                .claim_runtime_owner(hya_native_v3_wire::domain::OwnerRunId::new())
                .is_err()
        );
        store.release_runtime_owner(second).unwrap();
    }
}
