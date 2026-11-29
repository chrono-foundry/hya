//! Native implementation of the unified `hya/agent-channels` built-in bundle
//! exported via Lockstep Native Runtime ABI v2 (ADR-0001, ADR-0016, ADR-0039).
//!
//! Exports:
//! - Managed [`AgentChannelsService`] (`NativeService`)
//! - Model tools: `send` and `list_channel`
//! - `channel://` [`ChannelUriSchemaHandler`] (`UriSchemaHandler`)
//! - `unread-mail-steer` [`UnreadMailSteerHook`] and the team-contract
//!   [`contract_hook::ContractHook`] (`NativeHook`)
//! - Read-only [`AgentChannelsBundleApiHandler`] and `POST /send`
//!   [`send::SendApiHandler`] (`NativeBundleApiHandler`)
//! - [`team_reducer::ChannelsTeamReducer`] (`ProjectionReducer`, observing `hya/multi-agent`)
//!
//! All host interactions flow exclusively through `Arc<dyn HostRuntime>` with
//! zero dependencies on `hya-store`, `sqlx`, `hya-engine`, `hya-server`, `axum`,
//! or `tonic`.

use std::sync::Arc;

/// Native HTTP/gRPC `BundleApi` read endpoints for `hya/agent-channels`.
pub mod api;
/// String contracts with `hya/multi-agent`.
pub mod contract;
/// Admission policy snapshot and headless unread-mail line.
pub mod contract_hook;
/// Native `tool.execute.after` unread-mail steer hook.
pub mod hook;
/// Mail address, channel id, preview, and history types.
pub mod mail;
/// The folded team state and the event payloads it folds.
pub mod model;
/// Declarative AgentSet channel policy evaluation and topology helpers.
pub mod policy;
/// `POST /send`: the send path for other bundles.
pub mod send;
/// Managed [`hya_runtime_abi::NativeService`] owning mailbox & channel operations.
pub mod service;
/// Transient-state and API calls to the team supervisor.
pub mod team_contract;
/// Reducer observing `hya/multi-agent` roster facts.
pub mod team_reducer;
/// Channel templates (`channels/<id>.yaml` assets) and their validation.
pub mod template;
/// Model tools: `send` and `list_channel`.
pub mod tools;
/// Native `channel://` [`hya_runtime_abi::UriSchemaHandler`].
pub mod uri;

pub use api::AgentChannelsBundleApiHandler;
pub use hook::{UNREAD_MAIL_STEER_HOOK_ID, UnreadMailSteerHook, append_steer_notice};
pub use mail::{
    CHANNEL_RANDOM_LEN, ChannelHistoryRead, ChannelKind, ChannelPolicySnapshot, ChannelRow,
    MAIL_PREVIEW_CHARS, MAIN_HANDLE, MailEndpoint, MailKind, MemberStatusRow, SteeredMail,
    is_minted_channel_id, mail_preview, mint_channel_id,
};
pub use policy::{
    AGENT_CHANNELS_PRESET_ID, BIT_FOLLOW_UP, BIT_REPORT, BIT_RESIDENT_MAIL, BIT_SEND, BIT_STEER,
    ChannelPolicy, allows_steer_message, channel_topology, mail_recipient_handles,
    snapshot_allows_bit, snapshot_allows_steer,
};
pub use service::{
    AGENT_CHANNELS_BUNDLE_ID, AGENT_CHANNELS_SERVICE_ID, AgentChannelsService, InboxSummary,
    PreparedSteerNotice, channel_kind_template, format_steer_notice, host_error_to_tool_error,
};
pub use template::{
    ChannelCapability, ChannelParticipant, ChannelParticipantRole, ChannelRetention, ChannelScope,
    ChannelTemplate, ChannelTemplateKind,
};
pub use tools::{ListChannelTool, SendTool};
pub use uri::{ChannelUriSchemaHandler, parse_channel_uri};

/// Register all `hya/agent-channels` services, tools, URI handlers, hooks, APIs, and reducers.
///
/// # Errors
/// A malformed or invalid template among this bundle's own `channels/*.yaml`.
pub fn register_bundle(out: &mut hya_runtime_abi::NativeRegistrations) -> Result<(), String> {
    template::own_templates()?;
    let service = Arc::new(AgentChannelsService::new());
    out.services
        .push(Arc::clone(&service) as Arc<dyn hya_runtime_abi::NativeService>);
    out.tools
        .push(Arc::new(SendTool::new(Arc::clone(&service))) as Arc<dyn hya_tool::Tool>);
    out.tools
        .push(Arc::new(ListChannelTool::new(Arc::clone(&service))) as Arc<dyn hya_tool::Tool>);
    out.uri_schema_handlers
        .push(Arc::new(ChannelUriSchemaHandler::new(Arc::clone(&service)))
            as Arc<dyn hya_runtime_abi::UriSchemaHandler>);
    out.hooks
        .push(Arc::new(UnreadMailSteerHook::new(Arc::clone(&service)))
            as Arc<dyn hya_runtime_abi::NativeHook>);
    out.hooks.push(
        Arc::new(contract_hook::ContractHook::new(Arc::clone(&service)))
            as Arc<dyn hya_runtime_abi::NativeHook>,
    );
    out.api_handlers.push(
        Arc::new(AgentChannelsBundleApiHandler::new(Arc::clone(&service)))
            as Arc<dyn hya_runtime_abi::NativeBundleApiHandler>,
    );
    out.api_handlers
        .push(Arc::new(send::SendApiHandler::new(service))
            as Arc<dyn hya_runtime_abi::NativeBundleApiHandler>);
    out.projection_reducers
        .push(Arc::new(team_reducer::ChannelsTeamReducer)
            as Arc<dyn hya_runtime_abi::ProjectionReducer>);
    Ok(())
}

#[cfg(test)]
mod tests;
