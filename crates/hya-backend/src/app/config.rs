//! Resolve standalone `models.toml` declarations into live provider routes.
//!
//! [`parse`] reads the base configuration and its selected models file.
//! [`resolve`] combines explicit model metadata with discovery and registry
//! metadata, then routes models through registered protocols. Saved API keys
//! and renewable OAuth credentials come from `auth.json` in the Hya data root.

use std::collections::BTreeMap;
use std::sync::Arc;

use hya_plugin::config::PluginEntry;
use hya_plugin::mcp::McpServerConfig;
use hya_provider::{ProviderCatalogSnapshot, ProviderRouter};
use hya_tool::PermissionPolicy;

mod catalog;
pub(crate) mod edit;
mod file;
mod layers;
mod models_file;
mod profile;

pub mod permissions_file;
pub use permissions_file::*;
mod provider;
pub mod schema;
pub use models_file::{models_path_from_report, validate_models_file};
pub use profile::profile_path;
pub use schema::validate_tui_file;

/// Validate the base file in isolation to preserve source locations in diagnostics.
pub fn validate_base_config(path: &std::path::Path) -> anyhow::Result<()> {
    file::validate_base_config_shape(path)?;
    Ok(())
}

pub use catalog::{
    DiscoverMode, DiscoveryResult, ParsedConfig, PendingCatalogDiscovery, ProviderRebuild, parse,
    probe_provider, rebuild_providers, refresh_pending_catalogs, resolve, store_discovery,
    unknown_kind,
};
pub use edit::{
    ConfigEditError, ModelEntryOverride, ProviderDeclaration, active_models_path,
    provider_declarations, provider_model_references, remove_model_entry, remove_provider_entry,
    set_default_model, set_model_entry, upsert_oauth_provider, upsert_provider_entry,
};
pub use file::{
    BundlesConfig, CONFIG_SCHEMA_VERSION, CodeJudgeConfig, CodeMode, CreatedConfig, EngineSettings,
    active_config_path, clear_cli_config_path, configured_builtin_bundles, configured_code_mode,
    ensure_config_file, ensure_config_file_at, expected_config_path, first_run_config_bootstrap,
    load_configured_plugin_ids, resolve_event_bus_capacity, selected_config_path,
    set_cli_config_path,
};
pub(crate) use file::{format_toml_error, parse_plugin_config};
pub use layers::{ConfigSource, EffectiveConfigReport, LayerProvenance, load_effective_config};
pub(crate) use layers::{load_existing_layers, load_layers};
pub use profile::{
    ProfileConfig, ProfileDetail, ProfileSummary, clear_cli_profile, cli_profile, list_profiles,
    set_cli_profile, show_profile,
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
    /// Compiled user-wide permission policy.
    pub permission: PermissionPolicy,
    /// Providers that still need background discovery refresh after startup.
    pub pending_discovery: Vec<PendingCatalogDiscovery>,
    /// Parsed startup settings passed unchanged to the engine builder.
    pub settings: EngineSettings,
}

#[cfg(test)]
mod tests;
