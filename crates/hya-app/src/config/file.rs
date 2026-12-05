use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use hya_bundle::BuiltinBundleSelection;
use hya_engine::{CategoryEntry, CategoryRegistry, StreamGovernorPolicy, TokenAccountingMode};
use hya_mcp::McpServerConfig;
use hya_plugin::config::PluginEntry;
use hya_provider::ReasoningEffort;
use serde::Deserialize;

use super::provider::ProviderRetryFile;

/// Supported `config.toml` schema version.
pub const CONFIG_SCHEMA_VERSION: u32 = 3;

/// Bundle loading configuration (`bundles:` block in `config.toml` v3).
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default)]
pub struct BundlesConfig {
    /// Installed bundle profile and selective enable/disable lists.
    pub builtin: BuiltinBundleSelection,
    /// Continuous quiescence before a root turn activates newly published bundles.
    pub session_idle_secs: u64,
    /// Inline config tables, keyed by canonical bundle identity.
    #[serde(flatten)]
    pub inline: BTreeMap<String, toml::Table>,
}

impl Default for BundlesConfig {
    fn default() -> Self {
        Self {
            builtin: BuiltinBundleSelection::default(),
            session_idle_secs: 3600,
            inline: BTreeMap::new(),
        }
    }
}

/// Top-level shape of `~/.config/hya/config.toml` (v3).
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileConfig {
    /// Required schema version (`3` only).
    #[serde(default)]
    pub(super) schema_version: Option<u32>,
    /// Selected standalone profile.
    pub(super) profile: Option<String>,
    /// Models catalog path override.
    pub(super) models_file: Option<String>,
    /// User-local permissions file override.
    pub(super) permissions_file: Option<String>,
    /// Named preset in the selected permissions file.
    pub(crate) permission_preset: Option<String>,
    /// Model used when neither `--model` nor `HYA_MODEL` is set.
    #[serde(default)]
    pub(super) default_model: Option<String>,
    /// Global default reasoning effort label.
    #[serde(default)]
    pub(super) reasoning: Option<String>,
    /// Agent selected by default when a workdir does not specify one. Falls back to `build`.
    #[serde(default)]
    pub(super) default_agent: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    providers: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    #[schemars(!default)]
    #[schemars(with = "Option<BTreeMap<String, super::schema::Agent>>")]
    pub(crate) agents: BTreeMap<String, crate::agent_model_config::AgentFileSettings>,
    #[serde(default)]
    #[schemars(!default)]
    #[schemars(with = "Option<BTreeMap<String, super::schema::Mcp>>")]
    pub(super) mcp: BTreeMap<String, McpServerConfig>,
    #[serde(default)]
    #[schemars(!default)]
    #[schemars(with = "Option<BTreeMap<String, super::schema::Plugin>>")]
    pub(crate) plugins: BTreeMap<String, PluginEntry>,
    #[serde(default)]
    #[schemars(schema_with = "super::schema::bundles")]
    pub(crate) bundles: BundlesConfig,
    #[serde(default)]
    pub(super) tools: Option<ToolsConfig>,
    /// Logical model categories: each maps a name (e.g. `deep`) to an ordered
    /// list of concrete `provider/model` refs (first = preferred, rest =
    /// failover). Absent → no categories (agents fall back to their own model).
    #[serde(default)]
    categories: Roles,
    #[serde(default)]
    roles: Roles,
    #[serde(default)]
    #[schemars(skip)]
    permission: Option<serde::de::IgnoredAny>,
    /// Default replay budget for every provider route. Per-provider `retry:`
    /// blocks override individual fields; `HYA_PROVIDER_RETRY_*` env vars win
    /// over both. Absent → [`hya_provider::RetryConfig`] defaults.
    #[serde(default)]
    pub(super) provider_retry: Option<ProviderRetryFile>,
    /// Directory and Project catalog scope cache limits (`catalog_scopes` block).
    /// Absent → [`hya_engine::CatalogScopeCacheConfig`] defaults.
    #[serde(default)]
    catalog_scopes: Option<CatalogScopesFile>,
    /// Context-window settings (`context:` block).
    #[serde(default)]
    context: Option<ContextFile>,
    /// Estimated in-process projection cache budget in bytes (default 1610612736).
    pub(crate) projection_cache_budget_bytes: Option<NonZeroUsize>,
    /// Process-wide stream, step, and leaf tool admission.
    #[serde(default)]
    #[schemars(!default)]
    admission: AdmissionFile,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct AdmissionFile {
    /// Concurrent model streams at depths 0, 1, and 2.
    #[serde(default, deserialize_with = "parse_depth_limits")]
    #[schemars(!default, inner(range(max = 4294967295_u32)))]
    streams: Option<[NonZeroU32; 3]>,
    /// Concurrent steps at depths 0, 1, and 2.
    #[serde(default, deserialize_with = "parse_depth_limits")]
    #[schemars(!default, inner(range(max = 4294967295_u32)))]
    steps: Option<[NonZeroU32; 3]>,
    /// Concurrent leaf calls at depths 0, 1, and 2.
    #[serde(default, deserialize_with = "parse_depth_limits")]
    #[schemars(!default, inner(range(max = 4294967295_u32)))]
    tools: Option<[NonZeroU32; 3]>,
    /// Concurrent leaf calls per session.
    #[schemars(range(max = 4294967295_u32))]
    session_tools: Option<NonZeroU32>,
    /// Waiting slots per depth, separately for streams and steps.
    #[schemars(range(max = 4294967295_u32))]
    queue_capacity: Option<u32>,
    /// Maximum wait for a step or stream slot in milliseconds.
    #[schemars(range(max = 4294967295_u32))]
    wait_timeout_ms: Option<NonZeroU32>,
}

fn parse_depth_limits<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<[NonZeroU32; 3]>, D::Error> {
    let values = Vec::<NonZeroU32>::deserialize(deserializer)?;
    values.try_into().map(Some).map_err(|values: Vec<_>| {
        serde::de::Error::invalid_length(values.len(), &"exactly three depth limits")
    })
}

impl AdmissionFile {
    fn policy(&self) -> StreamGovernorPolicy {
        let mut policy = StreamGovernorPolicy::default();
        for (index, depth) in policy.depths.iter_mut().enumerate() {
            if let Some(limits) = self.streams {
                depth.streams = limits[index].get();
            }
            if let Some(limits) = self.steps {
                depth.steps = limits[index].get();
            }
            if let Some(limits) = self.tools {
                depth.tools = limits[index].get();
            }
        }
        if let Some(limit) = self.session_tools {
            policy.session_tools = limit.get();
        }
        if let Some(limit) = self.queue_capacity {
            policy.queue_capacity = limit;
        }
        if let Some(duration) = self.wait_timeout_ms {
            policy.wait_timeout = Duration::from_millis(u64::from(duration.get()));
        }
        policy
    }
}

/// Immutable on-disk startup settings shared with the engine builder.
#[derive(Debug, Default)]
pub struct EngineSettings {
    pub(crate) startup_provider_kinds: Option<std::sync::Arc<crate::provider_kinds::ProviderKinds>>,
    pub(crate) file: FileConfig,
    pub(super) config_file: Option<PathBuf>,
    pub(crate) permissions_store: Option<std::sync::Arc<super::PermissionsStore>>,
    pub(crate) permission_mode_override: Option<hya_tool::PermissionModel>,
}

impl EngineSettings {
    pub(crate) fn admission(&self) -> StreamGovernorPolicy {
        self.file.admission.policy()
    }

    #[cfg(unix)]
    pub(crate) fn has_stream_override(&self) -> bool {
        self.file.admission.streams.is_some()
    }

    pub(crate) fn load_at(path: &Path) -> anyhow::Result<Self> {
        Ok(super::load_layers(path, &[])?.settings)
    }

    pub(crate) fn load_existing_at(path: &Path) -> anyhow::Result<Self> {
        Ok(super::layers::load_existing_layers(path, &[])?.settings)
    }

    /// Active standalone profile name.
    #[must_use]
    pub fn active_profile(&self) -> &str {
        self.file.profile.as_deref().unwrap_or("default")
    }

    /// Models catalog path override from the base file or active profile.
    #[must_use]
    pub fn models_file(&self) -> Option<&str> {
        self.file.models_file.as_deref()
    }

    /// Permission preset selected by the effective profile.
    #[must_use]
    pub fn permission_preset(&self) -> Option<&str> {
        self.file.permission_preset.as_deref()
    }

    pub(crate) fn resolved_config_file(&self) -> PathBuf {
        self.config_file.clone().unwrap_or_else(active_config_path)
    }

    /// Read a bundle's `config.toml` as a JSON value (`Value::Null` when absent
    /// or unreadable).
    #[must_use]
    pub fn bundle_config_json(&self, bundle_id: &str) -> serde_json::Value {
        crate::bundle_config::BundleConfigResolver::new(
            self.resolved_config_file(),
            BTreeMap::new(),
        )
        .with_inline(self.file.bundles.inline.clone())
        .read(bundle_id)
        .unwrap_or_else(|error| {
            tracing::warn!(%error, bundle_id, "read bundle configuration");
            serde_json::Value::Null
        })
    }

    /// Active built-in bundle selection from `bundles.builtin`.
    #[must_use]
    pub fn builtin_bundles(&self) -> &BuiltinBundleSelection {
        &self.file.bundles.builtin
    }

    /// Idle interval for session bundle activation.
    pub fn bundle_session_idle(&self) -> Duration {
        Duration::from_secs(self.file.bundles.session_idle_secs)
    }

    /// Override the active built-in bundle selection (for example `--bare`).
    pub fn set_builtin_bundles(&mut self, selection: BuiltinBundleSelection) {
        self.file.bundles.builtin = selection;
    }

    pub(crate) fn agents(
        &self,
        categories: &CategoryRegistry,
        is_servable: impl Fn(&hya_proto::ModelRef) -> bool,
    ) -> anyhow::Result<(
        hya_engine::AgentModelConfiguration,
        BTreeMap<String, ReasoningEffort>,
    )> {
        let (mut models, efforts) =
            crate::agent_model_config::agent_configuration(&self.file.agents)?;
        for model in models.builtin.values_mut() {
            if let Some(role) = model.as_str().strip_prefix('@') {
                *model = categories
                    .resolve_servable(role, &is_servable)
                    .with_context(|| format!("unknown agent model role @{role}"))?
                    .model;
            }
        }
        Ok((models, efforts))
    }

    pub(crate) fn categories(&self) -> anyhow::Result<CategoryRegistry> {
        resolve_categories(&self.file)
    }

    /// The token-accounting mode: `config.toml` `context.token_accounting`,
    /// then `HYA_TOKEN_ACCOUNTING` (env wins; an unrecognized value keeps
    /// the file's).
    pub(crate) fn token_accounting(&self) -> TokenAccountingMode {
        resolve_token_accounting(self.file.context.as_ref())
    }

    /// Effective context window cap (in tokens) for compaction thresholds:
    /// `config.toml` `context.compact_max_context`, then
    /// `HYA_COMPACT_MAX_CONTEXT` (env wins; `0` disables the cap and uses each
    /// model's raw `max_context`). Defaults to `400_000`.
    pub(crate) fn compact_max_context(&self) -> u32 {
        resolve_compact_max_context(self.file.context.as_ref())
    }

    pub(crate) fn reasoning(&self) -> Option<ReasoningEffort> {
        self.file
            .reasoning
            .as_deref()
            .and_then(ReasoningEffort::parse)
    }

    pub(crate) fn scopes(&self) -> hya_engine::CatalogScopeCacheConfig {
        resolve_catalog_scope_cache(self.file.catalog_scopes.as_ref())
    }

    pub(crate) fn code_mode(&self) -> CodeMode {
        self.file
            .tools
            .as_ref()
            .map_or_else(CodeMode::default, |tools| tools.code.mode)
    }

    pub(crate) fn code_judge(&self) -> Option<&CodeJudgeConfig> {
        self.file.tools.as_ref()?.code.judge.as_ref()
    }

    pub(crate) fn plugin_ids(&self) -> Vec<String> {
        self.file.plugins.keys().cloned().collect()
    }
}

/// Catalog overlay capacities by tier and the shared idle timeout.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CatalogScopesFile {
    /// Legacy capacity for both tiers, overridden by the corresponding tier setting.
    #[serde(default)]
    max: Option<usize>,
    /// Directory overlay capacity. Defaults to 1024 when neither limit is set.
    #[serde(default)]
    directory_max: Option<usize>,
    /// Project overlay capacity. Defaults to 32 when neither limit is set.
    #[serde(default)]
    project_max: Option<usize>,
    /// Seconds to retain an idle overlay after its last lease ends. Defaults to 1800.
    #[serde(default)]
    idle_ttl_secs: Option<u64>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ToolsConfig {
    #[serde(default)]
    code: CodeToolConfig,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CodeToolConfig {
    #[serde(default)]
    mode: CodeMode,
    judge: Option<CodeJudgeConfig>,
}

/// Jev classifier settings for `models.classify` in Code Mode.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeJudgeConfig {
    /// Jev request URL. Defaults to `https://api.typesafe.ai/v1/systemone`.
    #[schemars(regex(pattern = r"\S"))]
    pub endpoint: Option<String>,
    /// Jev model identifier. Defaults to `jev-1.14.0`.
    #[schemars(regex(pattern = r"\S"))]
    pub model: Option<String>,
    /// Literal credential or a `{env:VAR}` or `{file:path}` reference, resolved on use.
    /// Set exactly one of `api_key` and `api_key_file`.
    #[schemars(regex(pattern = r"\S"))]
    pub api_key: Option<String>,
    /// Absolute path to a credential file, read on use. Mutually exclusive with `api_key`.
    #[schemars(regex(pattern = r"\S"))]
    pub api_key_file: Option<String>,
    /// Request deadline in milliseconds. Defaults to 20,000.
    #[schemars(range(min = 1, max = 3_000_000))]
    pub timeout_ms: Option<u64>,
}

impl CodeJudgeConfig {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.api_key.is_some() != self.api_key_file.is_some(),
            "set exactly one of tools.code.judge.api_key or tools.code.judge.api_key_file"
        );
        for (field, value) in [
            ("endpoint", &self.endpoint),
            ("model", &self.model),
            ("api_key", &self.api_key),
            ("api_key_file", &self.api_key_file),
        ] {
            anyhow::ensure!(
                !value.as_ref().is_some_and(|value| value.trim().is_empty()),
                "tools.code.judge.{field} must not be blank"
            );
        }
        if let Some(path) = &self.api_key_file {
            anyhow::ensure!(
                Path::new(path).is_absolute(),
                "tools.code.judge.api_key_file must be an absolute path"
            );
        }
        if let Some(timeout) = self.timeout_ms {
            anyhow::ensure!(
                (1..=3_000_000).contains(&timeout),
                "tools.code.judge.timeout_ms must be between 1 and 3000000"
            );
        }
        Ok(())
    }
}

/// `tools.code.mode`: whether built-in agents get the code-mode tool, a tool
/// that runs a JavaScript program calling the agent's other tools.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CodeMode {
    /// The tool is not loaded.
    #[default]
    Normal,
    /// The tool is offered next to the agent's other tools.
    WithTools,
    /// The tool is the only one offered; the others are called from programs.
    Only,
}

impl CodeMode {
    /// The tool's name in a built-in agent's view.
    pub const TOOL: &'static str = hya_code_mode::TOOL_NAME;
}

/// `tools.code.mode` of the active config file, for surfaces that run
/// without a composed runtime (bundle listings). An unreadable or invalid
/// file reads as [`CodeMode::Normal`]; starting a runtime reports it.
#[must_use]
pub fn configured_code_mode() -> CodeMode {
    EngineSettings::load_at(&active_config_path())
        .map(|settings| settings.code_mode())
        .unwrap_or_default()
}

/// Installed bundle selection from the active `config.toml`, after applying
/// the active profile. Defaults to [`BuiltinBundleSelection::full`] when
/// neither layer selects bundles.
///
/// # Errors
/// Returns an error when an existing `config.toml` cannot be read or fails
/// TOML or schema validation.
pub fn configured_builtin_bundles() -> anyhow::Result<BuiltinBundleSelection> {
    configured_builtin_bundles_at(&active_config_path())
}

pub(crate) fn configured_builtin_bundles_at(path: &Path) -> anyhow::Result<BuiltinBundleSelection> {
    Ok(EngineSettings::load_at(path)?.file.bundles.builtin)
}

/// `context:` block of `config.toml`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ContextFile {
    /// How window occupancy is measured; `HYA_TOKEN_ACCOUNTING` wins over it.
    #[serde(default)]
    #[schemars(!default)]
    #[schemars(with = "Option<super::schema::Accounting>")]
    token_accounting: Option<TokenAccountingMode>,
    /// Effective window cap in tokens for auto-compaction thresholds (60% Goal
    /// checkpoint, 80% automatic rewrite); `HYA_COMPACT_MAX_CONTEXT` wins over
    /// it. Defaults to `400000`; set `0` to disable the cap and use each
    /// model's raw `max_context`.
    #[serde(default)]
    #[schemars(!default)]
    compact_max_context: Option<u32>,
}

pub(crate) const DEFAULT_CONFIG_TOML: &str = "\
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3
default_model = \"hya/offline\"

[bundles.builtin]
profile = \"full\"
";

static CLI_CONFIG: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// Set the process-wide base config path selected by the CLI.
pub fn set_cli_config_path(path: PathBuf) {
    if let Ok(mut slot) = CLI_CONFIG.write() {
        *slot = Some(path);
    }
}

/// Clear the process-wide CLI base config override (for refined flag scans).
pub fn clear_cli_config_path() {
    if let Ok(mut slot) = CLI_CONFIG.write() {
        *slot = None;
    }
}

/// Explicit config selection, from CLI first and then `HYA_CONFIG`.
#[must_use]
pub fn selected_config_path() -> Option<PathBuf> {
    CLI_CONFIG
        .read()
        .ok()
        .and_then(|slot| slot.clone())
        .or_else(|| {
            std::env::var_os("HYA_CONFIG")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
}

pub(super) fn check_legacy_config(path: &Path) -> anyhow::Result<()> {
    if selected_config_path().is_none() && path == default_config_path() && !path.try_exists()? {
        let legacy = path.with_file_name("config.yaml");
        if legacy.try_exists()? {
            anyhow::bail!(
                "legacy config {} found; run `hya-migration run` to create {}",
                legacy.display(),
                path.display()
            );
        }
    }
    Ok(())
}

pub(crate) fn read_config_at(path: &Path) -> anyhow::Result<Option<FileConfig>> {
    check_legacy_config(path)?;
    read_existing_config_at(path)
}

pub(crate) fn read_existing_config_at(path: &Path) -> anyhow::Result<Option<FileConfig>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => parse_config(&raw)
            .with_context(|| format!("load {}", path.display()))
            .map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Result of creating a brand-new default `config.toml` on first run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedConfig {
    /// Absolute (or resolved) path of the file that was written.
    pub path: PathBuf,
}

pub(super) fn config_path() -> Option<PathBuf> {
    let path = active_config_path();
    path.exists().then_some(path)
}

/// Configuration file currently used by Hya, or its creation path when absent.
#[must_use]
pub fn active_config_path() -> PathBuf {
    selected_config_path().unwrap_or_else(default_config_path)
}

/// Path to use when creating a base configuration, honoring an explicit selection.
#[must_use]
pub fn expected_config_path() -> PathBuf {
    active_config_path()
}

fn default_config_path() -> PathBuf {
    hya_paths::config_dir()
        .unwrap_or_else(|| PathBuf::from("~/.config/hya"))
        .join("config.toml")
}

/// Create the default Hya config file at the resolved location if missing.
///
/// Returns `Ok(Some(...))` only for the first creation. Existing configs are
/// left untouched, including empty files or files without providers.
pub fn ensure_config_file() -> anyhow::Result<Option<CreatedConfig>> {
    if config_path().is_some() {
        return Ok(None);
    }
    let path = active_config_path();
    ensure_config_file_at(&path).map(|created| created.then_some(CreatedConfig { path }))
}

/// Write the default config YAML at `path` when it does not already exist.
///
/// Returns `Ok(true)` if the file was created, `Ok(false)` if it already existed.
pub fn ensure_config_file_at(path: &Path) -> anyhow::Result<bool> {
    check_legacy_config(path)?;
    let _lock = crate::agent_model_config::lock_for(path)?;
    if path.try_exists()? {
        return Ok(false);
    }
    crate::agent_model_config::atomic_replace(path, DEFAULT_CONFIG_TOML, None)?;
    Ok(true)
}

/// Ensure a default Hya config exists; when `interactive`, print a starter
/// notice. Runtime startup never probes or opens foreign product configs.
pub fn first_run_config_bootstrap(interactive: bool) -> anyhow::Result<()> {
    let Some(created) = ensure_config_file().context("create default hya config")? else {
        return Ok(());
    };
    if interactive {
        eprintln!("hya: created default config at {}", created.path.display());
        eprintln!("hya: edit the starter config to add a provider");
    }
    Ok(())
}

pub(super) fn validate_base_config_shape(path: &Path) -> anyhow::Result<()> {
    check_legacy_config(path)?;
    match std::fs::read_to_string(path) {
        Ok(raw) => parse_config_shape(&raw)
            .with_context(|| format!("load {}", path.display()))
            .map(|_| ()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Format a TOML parse error with message and line/column location without
/// quoting raw source lines that might contain adjacent inline secrets.
pub(crate) fn format_toml_error(error: &toml::de::Error, raw: &str) -> String {
    if let Some(span) = error.span() {
        let offset = span.start.min(raw.len());
        let prefix = &raw[..offset];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        let col = prefix
            .rfind('\n')
            .map_or(prefix.chars().count() + 1, |idx| {
                prefix[idx + 1..].chars().count() + 1
            });
        format!("{} (line {line}, column {col})", error.message())
    } else {
        error.message().to_owned()
    }
}

fn parse_config_shape(raw: &str) -> anyhow::Result<FileConfig> {
    let file: FileConfig = toml::from_str(raw).map_err(|error| {
        anyhow::anyhow!("parse hya config.toml: {}", format_toml_error(&error, raw))
    })?;
    anyhow::ensure!(
        file.schema_version == Some(CONFIG_SCHEMA_VERSION),
        "config.toml requires schema_version = 3; run `hya-migration run` to migrate"
    );
    anyhow::ensure!(
        file.providers.is_none(),
        "move [providers] from config.toml to models.toml (schema_version = 1)"
    );
    anyhow::ensure!(
        file.permission.is_none(),
        "move [permission] from config.toml to permissions.toml (schema_version = 1); run `hya-migration run` to migrate"
    );
    for id in file.bundles.inline.keys() {
        crate::bundle_config::split_bundle_id(id)?;
    }
    if let Some(judge) = file
        .tools
        .as_ref()
        .and_then(|tools| tools.code.judge.as_ref())
    {
        judge.validate()?;
    }
    Ok(file)
}

pub(crate) fn parse_config(raw: &str) -> anyhow::Result<FileConfig> {
    let file = parse_config_shape(raw)?;
    resolve_categories(&file)?;
    Ok(file)
}

pub(super) fn resolve_mcp(file: &FileConfig) -> anyhow::Result<BTreeMap<String, McpServerConfig>> {
    let mut out = BTreeMap::new();
    for (id, server) in &file.mcp {
        // The server key is the namespace segment of `mcp__{server}__{tool}`;
        // a malformed key would compose ambiguous or unusable tool names.
        if !hya_mcp::bridge::valid_server_name(id) {
            anyhow::bail!(
                "mcp server name `{id}` must contain only ASCII letters, digits, `-`, and `_`"
            );
        }
        // Resolve secrets at source preparation, so disabled or broken MCP
        // declarations cannot prevent unrelated configuration from loading.
        out.insert(id.clone(), server.clone());
    }
    Ok(out)
}

/// Resolve the live EventBus capacity: `HYA_EVENT_BUS_CAPACITY` if set and valid,
/// otherwise the raised [`hya_engine::bus::DEFAULT_BUS_CAPACITY`]. A larger buffer keeps
/// 100+ concurrently-streaming subagents from lagging subscribers into a resync.
#[must_use]
pub fn resolve_event_bus_capacity() -> usize {
    if let Ok(v) = std::env::var("HYA_EVENT_BUS_CAPACITY")
        && let Ok(parsed) = v.trim().parse::<usize>()
        && parsed > 0
    {
        return parsed;
    }
    hya_engine::bus::DEFAULT_BUS_CAPACITY
}

/// A role declaration accepts a model/alias or an ordered candidate list.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
enum Role {
    Single(String),
    Candidates(Vec<String>),
}

type Roles = BTreeMap<String, Role>;

pub(super) fn resolve_categories(file: &FileConfig) -> anyhow::Result<CategoryRegistry> {
    let roles: BTreeMap<_, _> = file
        .categories
        .iter()
        .chain(&file.roles)
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    let mut entries = std::collections::HashMap::new();
    for name in roles.keys() {
        let mut candidates = Vec::new();
        expand_role(name, &roles, &mut Vec::new(), &mut candidates)?;
        if let Some(entry) = CategoryEntry::from_candidates(&candidates) {
            entries.insert((*name).to_owned(), entry);
        }
    }
    Ok(CategoryRegistry::from_entries(entries))
}

fn expand_role<'a>(
    name: &'a str,
    roles: &BTreeMap<&str, &'a Role>,
    visiting: &mut Vec<&'a str>,
    out: &mut Vec<String>,
) -> anyhow::Result<()> {
    anyhow::ensure!(!visiting.contains(&name), "role alias cycle at @{name}");
    anyhow::ensure!(visiting.len() < 8, "role alias depth exceeds 8 at @{name}");
    let role = roles
        .get(name)
        .copied()
        .with_context(|| format!("unknown role @{name}"))?;
    visiting.push(name);
    let candidates = match role {
        Role::Single(value) => std::slice::from_ref(value),
        Role::Candidates(values) => values,
    };
    for value in candidates {
        if let Some(alias) = value.strip_prefix('@') {
            expand_role(alias, roles, visiting, out)?;
        } else {
            out.push(value.clone());
        }
    }
    visiting.pop();
    Ok(())
}

/// Resolve the catalog scope cache limits from an optional file block;
/// absent fields keep the engine defaults.
fn resolve_catalog_scope_cache(
    file: Option<&CatalogScopesFile>,
) -> hya_engine::CatalogScopeCacheConfig {
    let defaults = hya_engine::CatalogScopeCacheConfig::default();
    hya_engine::CatalogScopeCacheConfig {
        max_directory_scopes: file
            .and_then(|f| f.directory_max.or(f.max))
            .unwrap_or(defaults.max_directory_scopes),
        max_project_scopes: file
            .and_then(|f| f.project_max.or(f.max))
            .unwrap_or(defaults.max_project_scopes),
        idle_ttl: file
            .and_then(|f| f.idle_ttl_secs)
            .map_or(defaults.idle_ttl, std::time::Duration::from_secs),
    }
}

pub(crate) fn parse_plugin_config(
    raw: &str,
) -> anyhow::Result<Vec<hya_plugin::config::PluginSpec>> {
    let file = parse_config(raw)?;
    let declarations = hya_plugin::config::merge(file.plugins.clone(), Vec::new());
    let mut specs = crate::plugins::resolve(file.plugins);
    let resolved = specs
        .iter()
        .map(|spec| spec.id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    // An unavailable adapter is a preparation failure, not a removed entry.
    specs.extend(
        declarations
            .into_iter()
            .filter(|spec| !resolved.contains(&spec.id)),
    );
    Ok(specs)
}

pub(crate) fn configured_plugins(path: &Path) -> anyhow::Result<BTreeMap<String, PluginEntry>> {
    Ok(EngineSettings::load_existing_at(path)?.file.plugins)
}

/// IDs of plugins with a launch declaration in base config.
#[must_use]
pub fn load_configured_plugin_ids() -> Vec<String> {
    configured_plugins(&active_config_path())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(id, entry)| entry.declares_process().then_some(id))
        .collect()
}

/// `config.toml`'s `context.token_accounting`, then `HYA_TOKEN_ACCOUNTING`
/// (env wins); an unrecognized env value keeps the file's mode.
fn resolve_token_accounting(context: Option<&ContextFile>) -> TokenAccountingMode {
    let file = context.and_then(|f| f.token_accounting).unwrap_or_default();
    std::env::var("HYA_TOKEN_ACCOUNTING")
        .ok()
        .and_then(|value| TokenAccountingMode::parse(&value))
        .unwrap_or(file)
}

/// `config.toml`'s `context.compact_max_context`, then
/// `HYA_COMPACT_MAX_CONTEXT` (env wins); an invalid env value keeps the file's
/// setting. Defaults to [`hya_tool::rewrite::DEFAULT_COMPACT_MAX_CONTEXT`].
fn resolve_compact_max_context(context: Option<&ContextFile>) -> u32 {
    let file = context
        .and_then(|f| f.compact_max_context)
        .unwrap_or(hya_tool::rewrite::DEFAULT_COMPACT_MAX_CONTEXT);
    std::env::var("HYA_COMPACT_MAX_CONTEXT")
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(file)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn config_v3_validates_admission_and_resolves_defaults() -> anyhow::Result<()> {
        let file = parse_config(
            "schema_version = 3\n[admission]\nstreams = [1000, 200, 100]\nqueue_capacity = 0",
        )?;
        let policy = file.admission.policy();
        assert_eq!(policy.depths.map(|tier| tier.streams), [1000, 200, 100]);
        assert_eq!(policy.depths.map(|tier| tier.steps), [56, 100, 100]);
        assert_eq!(policy.queue_capacity, 0);
        assert_eq!(policy.wait_timeout, Duration::from_secs(30));
        for invalid in [
            "streams = [0, 1, 1]",
            "streams = [1, 1]",
            "steps = [1, 1, 1, 1]",
            "tools = [1, 1, 4294967296]",
            "queue_capacity = -1",
            "session_tools = 0",
            "wait_timeout_ms = 0",
            "unknown = 3",
        ] {
            assert!(
                parse_config(&format!("schema_version = 3\n[admission]\n{invalid}")).is_err(),
                "{invalid}"
            );
        }
        Ok(())
    }
}
