//! Build a provider router from hya's own config (`~/.config/hya/config.toml`).
//!
//! Reads TOML: each entry under `providers.<id>` maps to one `HttpProvider`
//! whose protocol is the registered provider kind named by `kind`, and the
//! union of `models` becomes the set hya can address. [`parse`] reads the file;
//! [`resolve`] resolves it against the registered kinds. API keys come from
//! `~/.config/hya/auth/<id>.yaml` (via `hya login`) or an inline `api_key` in
//! the provider block; the kind's protocol decides which headers carry them.
//! OAuth credentials live under `~/.config/hya/auth/` and are auto-refreshed
//! when near expiry. No resolved live model rows → offline.

use std::collections::BTreeMap;
use std::sync::Arc;

use hya_mcp::McpServerConfig;
use hya_plugin::config::PluginEntry;
use hya_provider::{ProviderCatalogSnapshot, ProviderRouter};
use hya_tool::InvocationPolicy;

mod catalog;
pub(crate) mod edit;
mod file;
mod layers;
mod profile;
mod provider;

pub use catalog::{
    DiscoverMode, DiscoveryResult, ParsedConfig, PendingCatalogDiscovery, ProviderRebuild, parse,
    probe_provider, rebuild_providers, refresh_pending_catalogs, resolve, store_discovery,
    unknown_kind,
};
pub use edit::{
    ConfigEditError, ModelEntryOverride, ProviderDeclaration, provider_declarations,
    provider_model_references, remove_model_entry, remove_provider_entry, set_model_entry,
    upsert_oauth_provider, upsert_provider_entry,
};
pub(crate) use file::parse_plugin_config;
pub use file::{
    BundlesConfig, CONFIG_SCHEMA_VERSION, CodeMode, CreatedConfig, EngineSettings,
    active_config_path, configured_builtin_bundles, configured_code_mode, ensure_config_file,
    ensure_config_file_at, expected_config_path, first_run_config_bootstrap,
    load_configured_plugin_ids, resolve_event_bus_capacity, selected_config_path,
    set_cli_config_path,
};
pub use layers::{ConfigSource, EffectiveConfigReport, LayerProvenance, load_effective_config};
pub(crate) use layers::{load_existing_layers, load_layers};
pub use profile::{
    ProfileConfig, ProfileDetail, ProfileSummary, cli_profile, list_profiles, set_cli_profile,
    show_profile,
};
pub use provider::validate_base_url;
pub(crate) use provider::{resolve_secret, unavailable_bundles as unavailable_provider_bundles};

/// Fully loaded Hya config: provider routes, one immutable catalog snapshot,
/// and derived runtime knobs.
pub struct ResolvedConfig {
    /// Ordered HTTP provider routes built from final catalog rows.
    pub router: ProviderRouter,
    /// Shared immutable model/provider startup snapshot.
    pub catalog: Arc<ProviderCatalogSnapshot>,
    /// Row-backed default model id for new sessions.
    pub default_model: String,
    /// Named MCP server configs from `mcp:`.
    pub mcp: BTreeMap<String, McpServerConfig>,
    /// Named plugin entries from `plugins:` (before manifest merge).
    pub plugins: BTreeMap<String, PluginEntry>,
    /// Preferred primary agent id when workdir does not select one.
    pub default_agent: Option<String>,
    /// Compiled tool permission policy (`permission:` block).
    pub permission: InvocationPolicy,
    /// Providers that still need background discovery refresh after startup.
    pub pending_discovery: Vec<PendingCatalogDiscovery>,
    /// Parsed startup settings passed unchanged to the engine builder.
    pub settings: EngineSettings,
}

#[cfg(test)]
mod tests;
