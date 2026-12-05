//! Resolve standalone `models.toml` declarations into live provider routes.
//!
//! [`parse`](crate::app::config::parse) reads the base configuration and its
//! selected models file. [`resolve`](crate::app::config::resolve) combines
//! explicit model metadata with discovery and registry metadata, then routes
//! models through registered protocols. Saved API keys
//! and renewable OAuth credentials come from `auth.json` in the Hya data root.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::plugin::config::PluginEntry;
use crate::plugin::mcp::McpServerConfig;
use crate::provider::{ProviderCatalogSnapshot, ProviderRouter};
use crate::tool::PermissionPolicy;

mod catalog;
pub(crate) mod edit;
mod file;
mod layers;
mod models_file;
mod profile;

pub(crate) mod permissions_file;
pub use permissions_file::*;
mod provider;
pub mod schema;
pub use models_file::models_path_from_report;
pub use models_file::validate_models_file;
pub(crate) use profile::profile_path;
pub use schema::validate_tui_file;

/// Validate the base file in isolation to preserve source locations in diagnostics.
pub fn validate_base_config(path: &std::path::Path) -> anyhow::Result<()> {
    file::validate_base_config_shape(path)?;
    Ok(())
}

pub(crate) use catalog::DiscoverMode;
pub(crate) use catalog::DiscoveryResult;
pub use catalog::ParsedConfig;
pub use catalog::PendingCatalogDiscovery;
pub(crate) use catalog::ProviderRebuild;
pub use catalog::parse;
pub(crate) use catalog::probe_provider;
pub(crate) use catalog::rebuild_providers;
pub(crate) use catalog::refresh_pending_catalogs;
pub use catalog::resolve;
pub(crate) use catalog::store_discovery;
pub(crate) use catalog::unknown_kind;
pub use edit::ConfigEditError;
pub use edit::ModelEntryOverride;
pub use edit::ProviderDeclaration;
pub(crate) use edit::active_models_path;
pub use edit::provider_declarations;
pub(crate) use edit::provider_model_references;
pub use edit::remove_model_entry;
pub(crate) use edit::remove_provider_entry;
pub(crate) use edit::set_default_model;
pub use edit::set_model_entry;
pub(crate) use edit::upsert_oauth_provider;
pub use edit::upsert_provider_entry;
pub(crate) use file::CONFIG_SCHEMA_VERSION;
pub(crate) use file::CodeJudgeConfig;
pub(crate) use file::CodeMode;
pub use file::EngineSettings;
pub use file::active_config_path;
pub(crate) use file::clear_cli_config_path;
pub(crate) use file::configured_builtin_bundles;
pub(crate) use file::expected_config_path;
pub(crate) use file::first_run_config_bootstrap;
pub(crate) use file::format_toml_error;
pub(crate) use file::parse_plugin_config;
pub(crate) use file::resolve_event_bus_capacity;
pub(crate) use file::selected_config_path;
pub(crate) use file::set_cli_config_path;
pub use layers::ConfigSource;
pub use layers::EffectiveConfigReport;
pub use layers::load_effective_config;
pub(crate) use layers::{load_existing_layers, load_layers};
pub use profile::show_profile;
pub use profile::{
    ProfileConfig, ProfileDetail, ProfileSummary, clear_cli_profile, cli_profile, list_profiles,
    set_cli_profile,
};
pub(crate) use provider::validate_base_url;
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
