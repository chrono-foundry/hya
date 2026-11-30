//! Integration tests for `hya-app`, built as one binary; each module covers one area.

mod support;

mod agent_model_control;
mod bundle_registry;
mod config_minimal_edit;
mod hashline_fallback;
mod host_turns;
mod installed_bundle_refresh;
mod loop_driver;
mod plugin_adapter;
mod preset_inventory;
mod profiles;
mod project_activity_tool;
mod project_bundles;
mod project_plugins;
mod provider_control;
mod provider_router_bench;
mod resource_view_deny;
mod runtime;
mod session_title;
mod skill;
mod support_fixture_guard;
mod tool_registry_snapshot;
mod workflow_control;
