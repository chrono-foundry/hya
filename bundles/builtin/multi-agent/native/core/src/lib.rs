//! Native implementation of the `hya/multi-agent` built-in bundle exported via
//! Lockstep Native Runtime ABI v2 (ADR-0002, ADR-0015, ADR-0039).
//!
//! Exports:
//! - [`SupervisorService`] (`NativeService`) running the team [`Supervisor`]
//! - Model tools: `list_agents`, `task`, `search_agent`, `archive`, `wait`, and `report`
//! - [`MultiAgentHooks`] (`NativeHook`)
//! - [`SupervisorApiHandler`]: `/members`, `/archive`, `/steer`, and the
//!   member endpoints other bundles call
//!
//! [`MultiAgentService`], [`MultiAgentLifecycleHook`],
//! [`MultiAgentBundleApiHandler`] and [`MultiAgentProjectionReducer`] are not
//! registered; `hya-engine` fixtures wire them until CHR-43 C.
//! - [`fold::TeamReducer`] (`ProjectionReducer`, observing `hya/agent-channels`)
//! - Bounded [`SubagentGovernor`], [`HandleNamer`], [`claims`], and [`handoff`]
//!
//! All host interactions flow exclusively through `Arc<dyn HostRuntime>` with
//! zero dependencies on `hya-store`, `sqlx`, `hya-engine`, `hya-server`, `axum`,
//! or `tonic`.

use std::sync::Arc;

/// Native HTTP/gRPC `BundleApi` handler (`/members`, `/archive`, `/steer`).
pub mod api;
/// Actor claim leases (`bundle_claim`) and team checkpoints (`bundle_state`).
pub mod claims;
/// String contracts with other bundles.
pub mod contract;
/// Reducer folding team facts and observed mail into [`model::TeamState`].
pub mod fold;
/// Bounded subagent stream semaphore governor and fixed depth ceiling.
pub mod governor;
/// Subagent handle naming (`<prefix>-<operator>`) and reservation tracking.
pub mod handle_naming;
/// Model-backed and deterministic degraded terminal handoff generation.
pub mod handoff;
/// Session-lifecycle hook over [`MultiAgentService`] (engine fixtures).
pub mod hook;
/// The supervisor's hook points.
pub mod hooks;
/// `report`, `archive`, and `wait` over the supervisor.
pub mod lifecycle;
/// Durable payloads and folded team state owned by this bundle.
pub mod model;
/// Durable `Event::Extension` projection reducer for `hya/multi-agent`.
pub mod reducer;
/// Managed [`hya_runtime_abi::NativeService`] owning multi-agent supervision.
pub mod service;
/// Member spawning and the `task` tool.
pub mod spawn;
/// Batched durable writes of the supervisor.
pub mod store;
/// Mail-woken team supervisor over the public ABI.
pub mod supervisor;
/// Model tools: `list_agents`, `task`, `search_agent`, and `archive`.
pub mod tools;
/// `wait` parsing and rendering; the `archive` receipt.
pub mod wait;

pub use api::{MultiAgentBundleApiHandler, SupervisorApiHandler};
pub use claims::{
    FencedActorLease, MULTI_AGENT_BUNDLE_ID, TeamCheckpoint, acquire_actor_claim,
    lease_root_session, lease_to_actor_claim, list_active_actor_claims, live_member_claim_count,
    load_team_checkpoint, read_actor_claim, recover_stale_actor_claims, release_actor_claim,
    renew_actor_claim, save_team_checkpoint,
};
pub use governor::{MAX_SUBAGENT_DEPTH, SubagentGovernor, SubagentLimits};
pub use handle_naming::{
    HANDLE_SEED_ENV, HandleNamer, HandleReservation, HandleRng, PAIR_NAME_ATTEMPTS,
    SINGLE_NAME_ATTEMPTS, SplitMix64, mint_leaf, operator_names, team_leaves,
};
pub use handoff::{
    DEFAULT_HANDOFF_MAX_TOKENS, STATE_HANDOFF_TEMPLATE, TerminalHandoff, TerminalHandoffOptions,
    build_handoff_messages, degraded_handoff_doc, degraded_terminal_handoff,
    generate_terminal_handoff,
};
pub use hook::{MULTI_AGENT_LIFECYCLE_HOOK_ID, MultiAgentLifecycleHook};
pub use hooks::MultiAgentHooks;
pub use lifecycle::{ArchiveTool, ReportTool, WaitTool};
pub use reducer::{MultiAgentProjectionReducer, decode_multi_agent_projection};
pub use service::{
    ArchivedAgentRow, MULTI_AGENT_SERVICE_ID, MemberTarget, MembersSnapshot, MultiAgentService,
    SupervisorService, resolve_member_target,
};
pub use spawn::TaskTool;
pub use supervisor::{Supervisor, USER_STEER_PREFIX};
pub use tools::{ListAgentsTool, SearchAgentTool};

/// Register all `hya/multi-agent` services, tools, hooks, API handlers, and reducers into `out`.
pub fn register_bundle(out: &mut hya_runtime_abi::NativeRegistrations) {
    let supervisor = Supervisor::new();
    out.services
        .push(Arc::new(SupervisorService::new(Arc::clone(&supervisor)))
            as Arc<dyn hya_runtime_abi::NativeService>);
    let tools: [Arc<dyn hya_tool::Tool>; 6] = [
        Arc::new(ListAgentsTool),
        Arc::new(TaskTool::new(Arc::clone(&supervisor))),
        Arc::new(SearchAgentTool::new(Arc::clone(&supervisor))),
        Arc::new(ArchiveTool::new(Arc::clone(&supervisor))),
        Arc::new(WaitTool::new(Arc::clone(&supervisor))),
        Arc::new(ReportTool::new(Arc::clone(&supervisor))),
    ];
    out.tools.extend(tools);
    out.hooks
        .push(Arc::new(MultiAgentHooks::new(Arc::clone(&supervisor)))
            as Arc<dyn hya_runtime_abi::NativeHook>);
    out.api_handlers
        .push(Arc::new(SupervisorApiHandler::new(supervisor))
            as Arc<dyn hya_runtime_abi::NativeBundleApiHandler>);
    out.projection_reducers
        .push(Arc::new(fold::TeamReducer) as Arc<dyn hya_runtime_abi::ProjectionReducer>);
    out.hook_points.push(contract::SPAWN_POINT_NAME.to_owned());
}

#[cfg(test)]
mod supervisor_tests;
#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tests;
