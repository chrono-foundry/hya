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

pub use crate::core::{error, kernel};

/// Built-ins plus installed bundles resolved as one agent namespace.
pub mod agent_catalog;
/// Prompt image attachments: limits, validation, and blob-backed storage.
pub mod attachments;
/// Compiled-in agent definitions (not AgentBundles).
pub mod builtin_agents;
/// Bundle-registered HTTP endpoints and the host reads behind their capability.
pub mod bundle_apis;
mod bundle_hooks;
/// Live envelope broadcast for observers (SSE, TUI, plugins).
pub mod bus;
/// Catalog scopes (Global / Directory / Project) and their registry overlays.
pub mod catalog_scope;
/// Model category resolution and member-agent construction.
pub mod category;
/// Effective reasoning effort resolution shared by request and display layers.
pub mod effort;
/// Session engine, agent specs, and turn admission.
#[expect(
    clippy::module_inception,
    reason = "kept from the former hya-engine crate"
)]
pub mod engine;
/// Plugin/host hook dispatch contract and native payload types.
pub mod hooks;

/// Session permission modes (`manual`, `yolo`, bundle-declared approvers).
pub mod permission_mode;
/// System prompt construction and context file discovery.
pub mod prompt;
/// Immutable runtime snapshots, sources, and turn bindings.
pub mod runtime_registry;
/// Bundle sidecar lifecycle for executable public packages.
pub mod sidecar;
/// Filesystem and trusted builtin skill discovery for full-mode hosts.
pub mod skill_catalog;
/// Fenced session appends over `hya-store` v2 claims.
pub mod store_bridge;
/// Token accounting: local estimation and provider-usage reliability.
pub use hya_native_v3_wire::domain::context_tokens as tokens;

#[cfg(test)]
mod test_support;

pub use agent_catalog::{AgentCatalog, AgentDefinition, AgentOrigin};
pub use builtin_agents::{BARE_AGENT_ID, MAIN_AGENT_ID};
pub use bundle_apis::{
    ApiMethod, ApiPathTemplate, ApiScope, BundleApiCall, BundleApiError, BundleApiOutcome,
    BundleApiProvider, BundleApiReply, BundleApiRequest, HostSessionReads,
    MAX_BUNDLE_API_BODY_BYTES, NativeBundleApiProvider, PublishedBundleApis, SessionUsageReport,
    SourceApi, SourceApis, StoreSessionReads, UsageScope, source_apis_from_native_handlers,
};
pub use bus::{EventBus, SessionActivity, SessionActivityObserver};
pub use catalog_scope::{CatalogScope, ScopeKey, ScopeOverlay};
pub use category::{
    CategoryEntry, CategoryRegistry, ResolvedCategory, apply_agent_model_preference,
    eligible_agent_model_preference, resolve_configured_agent_model,
};
pub use effort::{AgentEffortSource, EffectiveEffort, EffortSource, agent_effort, resolve_effort};
pub use engine::{
    AdmissionMetrics, AdmittedTurn, AgentSpec, BundleRefresh, CatalogScopeCacheConfig,
    ClaimedUserTool, CreateSession, DRAIN_DEADLINE, DepthAdmissionMetrics, DepthCapacity,
    DrivenTurn, DrivenTurnAdmission, DrivenTurnEnd, ExplicitModelRoute,
    ExplicitModelRouteCandidate, ExplicitTurnRoute, FencedSidecars, ForkAt, ForkError,
    MAX_DIRTY_BYTES, MAX_DIRTY_FILES, MAX_FILE_BYTES, MAX_SESSION_BLOB_BYTES, MODEL_PROBE_PROMPT,
    ModelProbeReply, ProviderSnapshot, RevertError, RevertOutcome, RevertTarget,
    RuntimeCatalogRefresh, SessionEngine, ShellTurnOutcome, SideCallOptions, StepReservation,
    StoreHostAdapter, StreamGovernorPolicy, TurnDrainReport, TurnLease, TurnOutcome,
    TurnOutcomeWatch, advertise_tool, fork_cut,
};
pub use error::CoreError;
pub use hooks::{HookChain, HookEntry, HookPoint, ModelFailureClass, NativeHook};
pub use permission_mode::{PublishedPermissionMode, RuntimePermissionMode, SessionPermissionMode};
pub use prompt::{
    ContextFileEntry, PromptEnv, context_file_entries, discover_context_files,
    render_environment_and_context, today,
};
pub use runtime_registry::{
    AgentModelConfiguration, AgentResourcePolicy, RuntimeCandidate, RuntimeEffectiveManifest,
    RuntimeRefreshError, RuntimeRegistry, RuntimeSource, RuntimeSourceExport, RuntimeSourceId,
    RuntimeSourceKind, RuntimeSourceManifest, RuntimeSourceOwner, SourceSchema, TurnBinding,
};
pub use sidecar::{
    BoundSidecarFactory, SidecarEnvironment, SidecarHandle, SidecarLifecycle, SidecarStart,
};
pub use store_bridge::SessionStoreExt;
pub use tokens::{
    CalibratedTokenizer, TokenAccounting, TokenAccountingMode, TokenCount, TokenSource, Tokenizer,
};

/// Render a simple role-tagged transcript string from a session projection.
#[must_use]
pub fn render_transcript(projection: &hya_native_v3_wire::domain::Projection) -> String {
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
pub use service_activity::{PushService, ServiceLease};
