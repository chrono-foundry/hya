//! The live table of mounted tools, agents and hooks. The engine supplies session
//! lookup and runs turns against these immutable bindings.

pub mod agent_catalog;
pub(crate) mod builtin_agents;
pub mod builtin_contracts;
pub mod bundle_apis;
pub mod catalog_scope;
pub mod chat_params;
mod error;
pub mod hooks;
pub mod hya_bus;
pub mod mount_table;
pub mod permission_mode;
pub mod runtime_registry;
pub mod sidecar;
pub mod skill_catalog;
pub(crate) mod source;
pub(crate) mod tool_hooks;
pub mod usage;

pub use agent_catalog::{AgentCatalog, AgentDefinition, AgentOrigin};
pub use builtin_agents::{BARE_AGENT_ID, MAIN_AGENT_ID};
pub use bundle_apis::*;
pub use error::CoreError;
pub use hooks::*;
pub use permission_mode::*;
pub use runtime_registry::{
    AgentModelConfiguration, AgentResourcePolicy, BuiltinCommand, BundleCommandTemplate,
    CatalogPublisher, IsolatedSource, RuntimeCandidate, RuntimeEffectiveManifest, RuntimeInput,
    RuntimeRefreshError, RuntimeRegistry, RuntimeSnapshot, RuntimeSource, RuntimeSourceExport,
    RuntimeSourceId, RuntimeSourceKind, RuntimeSourceManifest, ScopeDefaults, ScopeOverlay,
    SourceSchema, ToolOffer, TurnBinding, elected_reducers,
};
pub use sidecar::*;
pub use source::{PushService, RuntimeSourceOwner};
pub use usage::*;

#[cfg(test)]
#[path = "../../../../tests/fixtures/tool_schema.rs"]
pub(crate) mod fixtures;
