//! Full-mode agent runtime on the `crate::core` kernel: session engine, turn
//! loop, extension host, and live event fan-out.
//!
//! This crate owns:
//! - **[`SessionEngine`]** — create/delete sessions, admit prompts, run turns,
//!   compact/summarize, and emit canonical events through the store and bus.
//! - **[`EventBus`]** — in-process broadcast of [`hya_native_v3_wire::domain::Envelope`] for SSE/TUI.
//! - **Extension traits** implemented by the app/plugin layers:
//!   [`HookChain`], [`RuntimeCatalogRefresh`], and [`RuntimeSourceOwner`].
//!
//! Downstream crates wire planes (permission, tools) and plugins; this
//! crate stays free of terminal UI and HTTP routing.

/// Built-ins plus installed bundles resolved as one agent namespace.
pub(crate) mod agent_catalog;
/// Prompt image attachments: limits, validation, and blob-backed storage.
pub(crate) mod attachments;
/// Compiled-in agent definitions (not AgentBundles).
pub(crate) mod builtin_agents;
/// Bundle-registered HTTP endpoints and the host reads behind their capability.
pub mod bundle_apis;
mod bundle_hooks;
/// Live envelope broadcast for observers (SSE, TUI, plugins).
pub(crate) mod bus;
/// Catalog scopes (Global / Directory / Project) and their registry overlays.
pub mod catalog_scope;
/// Model category resolution and member-agent construction.
pub(crate) mod category;
/// Effective reasoning effort resolution shared by request and display layers.
pub(crate) mod effort;
/// Session engine, agent specs, and turn admission.
#[expect(
    clippy::module_inception,
    reason = "kept from the former hya-engine crate"
)]
pub(crate) mod engine;
/// Plugin/host hook dispatch contract and native payload types.
pub mod hooks;

/// Session permission modes (`manual`, `yolo`, bundle-declared approvers).
pub(crate) mod permission_mode;
/// System prompt construction and context file discovery.
pub(crate) mod prompt;
/// Immutable runtime snapshots, sources, and turn bindings.
pub mod runtime_registry;
/// Bundle sidecar lifecycle for executable public packages.
pub(crate) mod sidecar;
/// Filesystem and trusted builtin skill discovery for full-mode hosts.
pub mod skill_catalog;
/// Fenced session appends over `hya-store` v2 claims.
pub(crate) mod store_bridge;
/// Token accounting: local estimation and provider-usage reliability.
pub use hya_native_v3_wire::domain::context_tokens as tokens;

#[cfg(test)]
mod test_support;

pub use agent_catalog::AgentCatalog;
pub use agent_catalog::AgentDefinition;
pub use agent_catalog::AgentOrigin;
pub use builtin_agents::BARE_AGENT_ID;
pub use builtin_agents::MAIN_AGENT_ID;
pub use bundle_apis::ApiMethod;
pub use bundle_apis::ApiPathTemplate;
pub use bundle_apis::ApiScope;
pub use bundle_apis::BundleApiCall;
pub use bundle_apis::BundleApiError;
pub use bundle_apis::BundleApiOutcome;
pub use bundle_apis::BundleApiProvider;
pub use bundle_apis::BundleApiReply;
pub use bundle_apis::BundleApiRequest;
pub use bundle_apis::HostSessionReads;
pub use bundle_apis::PublishedBundleApis;
pub use bundle_apis::SourceApi;
pub use bundle_apis::SourceApis;
pub use bundle_apis::StoreSessionReads;
pub use bundle_apis::UsageScope;
pub use bundle_apis::{MAX_BUNDLE_API_BODY_BYTES, SessionUsageReport};
pub use bus::EventBus;
pub(crate) use bus::SessionActivity;
pub(crate) use bus::SessionActivityObserver;
pub use catalog_scope::CatalogScope;
pub use catalog_scope::ScopeKey;
pub use catalog_scope::ScopeOverlay;
pub use category::CategoryEntry;
pub use category::CategoryRegistry;
pub use category::ResolvedCategory;
pub use category::apply_agent_model_preference;
pub use category::resolve_configured_agent_model;
pub use effort::AgentEffortSource;
pub(crate) use effort::EffectiveEffort;
pub(crate) use effort::EffortSource;
pub(crate) use effort::agent_effort;
pub(crate) use effort::resolve_effort;
pub use engine::AdmittedTurn;
pub use engine::AgentSpec;
pub use engine::BundleRefresh;
pub use engine::CatalogScopeCacheConfig;
pub use engine::ClaimedUserTool;
pub use engine::CreateSession;
pub use engine::DRAIN_DEADLINE;
pub use engine::DrivenTurn;
pub(crate) use engine::DrivenTurnAdmission;
pub use engine::DrivenTurnEnd;
pub use engine::ExplicitModelRoute;
pub use engine::ExplicitModelRouteCandidate;
pub use engine::ExplicitTurnRoute;
pub(crate) use engine::ForkAt;
pub(crate) use engine::ForkError;
pub use engine::MODEL_PROBE_PROMPT;
pub use engine::ModelProbeReply;
pub use engine::ProviderSnapshot;
pub use engine::RevertOutcome;
pub use engine::RevertTarget;
pub use engine::RuntimeCatalogRefresh;
pub use engine::SessionEngine;
pub use engine::ShellTurnOutcome;
pub use engine::SideCallOptions;
pub(crate) use engine::StoreHostAdapter;
pub(crate) use engine::StreamGovernorPolicy;
pub use engine::TurnDrainReport;
pub use engine::TurnLease;
pub use engine::TurnOutcome;
pub use engine::TurnOutcomeWatch;
pub(crate) use engine::fork_cut;
pub use engine::{FencedSidecars, RevertError};
pub use hooks::HookChain;
pub use hooks::HookEntry;
pub use hooks::HookPoint;
pub use hooks::ModelFailureClass;
pub use hooks::NativeHook;
pub use permission_mode::PublishedPermissionMode;
pub use permission_mode::RuntimePermissionMode;
pub(crate) use permission_mode::SessionPermissionMode;
pub(crate) use prompt::context_file_entries;
pub use runtime_registry::AgentModelConfiguration;
pub use runtime_registry::AgentResourcePolicy;
pub use runtime_registry::BundleCommandTemplate;
pub use runtime_registry::RuntimeCandidate;
pub use runtime_registry::RuntimeEffectiveManifest;
pub use runtime_registry::RuntimeRefreshError;
pub use runtime_registry::RuntimeRegistry;
pub use runtime_registry::RuntimeSource;
pub use runtime_registry::RuntimeSourceExport;
pub use runtime_registry::RuntimeSourceId;
pub use runtime_registry::RuntimeSourceKind;
pub use runtime_registry::RuntimeSourceManifest;
pub use runtime_registry::RuntimeSourceOwner;
pub use runtime_registry::SourceSchema;
pub use runtime_registry::TurnBinding;
pub use sidecar::BoundSidecarFactory;
pub use sidecar::SidecarEnvironment;
pub use sidecar::SidecarHandle;
pub use sidecar::SidecarLifecycle;
pub use sidecar::SidecarStart;
pub use store_bridge::SessionStoreExt;
pub use tokens::{
    CalibratedTokenizer, TokenAccounting, TokenAccountingMode, TokenCount, TokenSource, Tokenizer,
};

/// Render a simple role-tagged transcript string from a session projection.
#[must_use]
pub(crate) fn render_transcript(projection: &hya_native_v3_wire::domain::Projection) -> String {
    let mut s = String::new();
    for m in &projection.session.messages {
        let mut text = String::new();
        for p in &m.parts {
            match p {
                hya_native_v3_wire::domain::PartProjection::Text { text: t, .. } => {
                    text.push_str(t)
                }
                hya_native_v3_wire::domain::PartProjection::Tool { name, state, .. } => {
                    text.push_str(&format!("[tool:{name}:{state:?}]"));
                }
                hya_native_v3_wire::domain::PartProjection::Reasoning { .. } => {}
            }
        }
        s.push_str(&format!("[{:?}] {}\n", m.role, text));
    }
    s
}

mod service_activity;
pub use service_activity::PushService;
pub(crate) use service_activity::ServiceLease;
