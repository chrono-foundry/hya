//! `crate::server` — Axum HTTP and SSE surface over `crate::core`.
//!
//! Serves the consolidated `hya.v2` contract:
//!
//! - **HTTP/JSON + SSE + WebSocket** — the `/v2` routes generated from the
//!   `hya.v2` IDL (`crates/hya-api`), plus the gRPC binding (`V2Grpc`)
//!   dispatching through the same router.
//! - **One listener** — [`build`] makes a [`Server`] that serves both on
//!   one port (`content-type: application/grpc*` goes to gRPC, everything
//!   else to the HTTP router) from one shared server state.
//!
//! CORS mirrors the request origin and headers and allows any method, behind
//! a guard that accepts only allowed Host names and refuses browser requests
//! that arrive through the relay (`host.rs`). See
//! `docs/protocol/` for the contract, integration guide, and generated
//! reference/OpenAPI.

use axum::Router;
use tower_http::cors::{AllowHeaders, AllowOrigin, Any, CorsLayer};

mod agent_model_control;
mod bundle_control;
mod ephemeral;
mod host;
mod mcp_control;
mod origin;
mod pending;
mod permissions_control;
mod provider_control;
pub(crate) use hya_api::v2::RulePermission;
pub use permissions_control::PermissionsControl;
pub use permissions_control::ProjectTrustView;
pub use permissions_control::StoredRuleView;
pub mod relay_host;
mod runs;
mod runtime_tasks;
mod sanitize;
#[expect(
    clippy::module_inception,
    reason = "kept from the former hya-server crate"
)]
mod server;
mod session_list;
mod state;
mod streams;
mod support;
#[cfg(test)]
#[path = "../../tests/it/server/support/mod.rs"]
mod test_support;
mod v2;

pub use agent_model_control::AGENT_MODEL_CONFIGURED;
pub use agent_model_control::AGENT_MODEL_CONTROL_FAILURE;
pub(crate) use agent_model_control::AGENT_MODEL_INVALID_REQUEST;
pub use agent_model_control::AGENT_MODEL_UNAVAILABLE;
pub use agent_model_control::AgentModelControl;
pub use agent_model_control::AgentModelControlError;
pub use agent_model_control::AgentModelControlFuture;
pub use agent_model_control::AgentModelEffective;
pub use agent_model_control::AgentModelIdentity;
pub use agent_model_control::AgentModelState;
pub use agent_model_control::{AGENT_MODEL_UNKNOWN_AGENT, AgentModelSource};
pub(crate) use bundle_control::BUNDLE_CONFLICT;
pub(crate) use bundle_control::BUNDLE_CONTROL_FAILURE;
pub(crate) use bundle_control::BUNDLE_CONTROL_UNAVAILABLE;
pub(crate) use bundle_control::BUNDLE_IMMUTABLE;
pub(crate) use bundle_control::BUNDLE_INVALID_REQUEST;
pub(crate) use bundle_control::BUNDLE_NOT_FOUND;
pub use bundle_control::BundleControl;
pub use bundle_control::BundleControlError;
pub use bundle_control::BundleControlFuture;
pub use bundle_control::BundleListing;
pub(crate) use bundle_control::BundleListingComponents;
pub use ephemeral::EphemeralGrace;
pub use host::HostPolicy;
pub use mcp_control::McpControl;
pub use origin::Origin;
pub(crate) use provider_control::PROVIDER_CONTROL_FAILURE;
pub(crate) use provider_control::PROVIDER_INVALID_REQUEST;
pub use provider_control::PROVIDER_NOT_FOUND;
pub use provider_control::ProviderChange;
pub use provider_control::ProviderControl;
pub use provider_control::ProviderControlFuture;
pub use provider_control::ProviderDiscoveryReport;
pub use provider_control::ProviderKeySource;
pub use provider_control::ProviderProtocol;
pub use provider_control::ProviderUpsert;
pub use provider_control::{ProviderControlError, ProviderModelOverride, ProviderSettings};
pub use relay_host::RelayHost;
pub use relay_host::RelayHostConfig;
pub use relay_host::RelaySettings;
pub(crate) use runtime_tasks::RuntimeTaskOwner;
pub(crate) use sanitize::display_text;
pub use server::Server;
pub use server::build;
pub use state::AppState;
pub(crate) use state::ServerState;
pub use streams::ShutdownReason;
pub use streams::StreamShutdown;
pub(crate) use support::command_catalog::BundleCommandTemplate;
pub use support::command_catalog::commands_from_bundles;
pub use v2::V2Grpc;

/// Largest `CreateTurn` HTTP JSON body the server reads: room for the 20 MiB
/// prompt-attachment budget after base64 (4/3) plus the rest of the request.
/// A larger body fails in the transport (HTTP 413) before any validation.
pub(crate) const MAX_TURN_REQUEST_BYTES: usize = 32 * 1024 * 1024;

/// Largest `CreateTurn` gRPC message (`TurnServer::max_decoding_message_size`):
/// binary bytes that still fit [`MAX_TURN_REQUEST_BYTES`] once the binding
/// re-encodes them as protojson (base64) for the shared router. A larger
/// message fails with gRPC `out_of_range` before any validation.
pub const MAX_TURN_GRPC_MESSAGE_BYTES: usize = MAX_TURN_REQUEST_BYTES / 4 * 3;

/// Build the full HTTP app: the `/v2` contract routes + CORS, behind the
/// request admission guard (Host allowlist, no browsers over the relay;
/// `host.rs`), which runs first — also for CORS preflights.
///
/// Every router, gRPC binding ([`V2Grpc::new`]), and combined [`Server`]
/// ([`build`]) made from one `AppState` (or its clones) shares one server
/// state, whose background drivers start once. To serve HTTP and gRPC on
/// one listener use [`build`].
pub fn router(state: AppState) -> Router {
    let handlers = state.handlers.clone();
    let hosts = std::sync::Arc::new(state.allowed_hosts());
    let state = state.server_state();
    v2::router()
        .with_state(state)
        .layer(axum::Extension(handlers))
        .layer(axum::middleware::from_fn(v2::directory_header_guard))
        .layer(cors())
        .layer(axum::middleware::from_fn(move |request, next| {
            host::guard(hosts.clone(), request, next)
        }))
}

/// Start the frame hub, busy tracker, ephemeral reaper, and catalog-scope relay.
/// HTTP and gRPC share one of each through [`AppState::server_state`].
pub(crate) fn spawn_background_drivers(
    state: &ServerState,
    busy_updates: tokio::sync::mpsc::UnboundedReceiver<session_list::BusyUpdate>,
) {
    v2::events::spawn_frame_hub(state);
    session_list::spawn_busy_tracker(state, busy_updates);
    spawn_catalog_scope_notices(state);
    ephemeral::spawn_reaper(state.clone());
}

/// Relay every dropped catalog scope
/// ([`crate::engine::SessionEngine::invalidate_catalog_scope`]) as one live
/// `catalogUpdated {projectId}`; a lagged receiver may have missed any
/// Project, so it publishes one global (empty `projectId`) notice. Holds
/// only the receiver and the notice sender, so it ends with the engine.
fn spawn_catalog_scope_notices(state: &ServerState) {
    use tokio::sync::broadcast::error::RecvError;
    let mut invalidations = state.engine.subscribe_catalog_scope_invalidations();
    let notices = state.catalog_updates.clone();
    state.spawn_background(async move {
        loop {
            let project = match invalidations.recv().await {
                Ok(crate::engine::ScopeKey::Project(project)) => Some(project),
                Ok(_) | Err(RecvError::Lagged(_)) => None,
                Err(RecvError::Closed) => break,
            };
            crate::server::state::publish_catalog_updated(&notices, project);
        }
    });
}

fn cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::mirror_request())
        .allow_headers(AllowHeaders::mirror_request())
        .allow_methods(Any)
}

/// Shared HTTP and gRPC error using the stable v2 code table.
pub(crate) use v2::ApiError;
