//! What this bundle asks of the team supervisor, over transient state and
//! its bundle API instead of host adapters.

use std::collections::BTreeMap;

use hya_bundle::{ApiMethod, BundleCatalog};
use hya_proto::{AgentName, SessionId};

use crate::mail::ChannelPolicySnapshot;
use hya_runtime_abi::{BundleApiInvocation, HostError, HostRuntime};
use serde_json::{Value, json};

use crate::contract::{
    CHANNEL_POLICY_KEY, MAIL_CONSUMED_KEY, MAIL_MARK_KEY, MULTI_AGENT_BUNDLE_ID,
    MailConsumedNotice, REVIVE_PATH, USER_STOPPED_KEY,
};
use crate::policy::ChannelPolicy;
use crate::service::AGENT_CHANNELS_BUNDLE_ID;

/// Whether the user stopped `handle` of the team rooted at `root`.
///
/// # Errors
/// The host's transient-state read.
pub fn stopped_by_user(
    host: &dyn HostRuntime,
    root: SessionId,
    handle: &str,
) -> Result<bool, HostError> {
    Ok(host
        .bundle_storage()
        .get_transient_state(MULTI_AGENT_BUNDLE_ID, root, USER_STOPPED_KEY)?
        .and_then(|value| value.as_array().cloned())
        .is_some_and(|handles| handles.iter().any(|known| known.as_str() == Some(handle))))
}

/// The team's work counter for `session`, when the supervisor publishes one.
///
/// # Errors
/// The host's transient-state read.
pub fn mail_mark(host: &dyn HostRuntime, session: SessionId) -> Result<Option<u64>, HostError> {
    Ok(host
        .bundle_storage()
        .get_transient_state(MULTI_AGENT_BUNDLE_ID, session, MAIL_MARK_KEY)?
        .and_then(|value| value.as_u64()))
}

/// Tell the supervisor `session` consumed mail in-turn as of `mark`.
pub fn mail_consumed(host: &dyn HostRuntime, session: SessionId, mark: u64, incoming: bool) {
    let payload = serde_json::to_value(MailConsumedNotice { mark, incoming }).ok();
    if let Err(error) = host.bundle_storage().set_transient_state(
        AGENT_CHANNELS_BUNDLE_ID,
        session,
        MAIL_CONSUMED_KEY,
        payload,
    ) {
        tracing::debug!(%session, %error, "mail consumption not published");
    }
}

/// The policy snapshot published for `session`.
///
/// # Errors
/// The host's transient-state read, or a malformed snapshot.
pub fn policy(
    host: &dyn HostRuntime,
    session: SessionId,
) -> Result<Option<ChannelPolicySnapshot>, HostError> {
    let Some(value) = host.bundle_storage().get_transient_state(
        AGENT_CHANNELS_BUNDLE_ID,
        session,
        CHANNEL_POLICY_KEY,
    )?
    else {
        return Ok(None);
    };
    serde_json::from_value::<ChannelPolicySnapshot>(value.clone())
        .map(Some)
        .map_err(|error| {
            HostError::Internal(format!(
                "malformed channel policy snapshot ({error}): {value}"
            ))
        })
}

/// Compute and publish `session`'s policy snapshot for `agent`.
///
/// # Errors
/// Catalog resolution or a malformed channel template.
pub async fn publish_policy(
    host: &dyn HostRuntime,
    session: SessionId,
    agent: &AgentName,
) -> Result<(), HostError> {
    let scope = host
        .catalog_reader()
        .resolve_scope_catalog(Some(session), None)
        .await?;
    let catalog = BundleCatalog::from_prepared(&scope.bundles)
        .map_err(|error| HostError::Internal(error.to_string()))?;
    let snapshot = ChannelPolicy::from_bundle_catalog(&catalog)
        .map_err(HostError::Internal)?
        .snapshot_for(agent.as_str());
    let payload = serde_json::to_value(snapshot)
        .map_err(|error| HostError::Internal(format!("encode channel policy snapshot: {error}")))?;
    host.bundle_storage().set_transient_state(
        AGENT_CHANNELS_BUNDLE_ID,
        session,
        CHANNEL_POLICY_KEY,
        Some(payload),
    )
}

/// Evict transient channel policy and consumption state for `session` on
/// session close/deletion so long-lived daemons never retain keys for ended
/// sessions.
pub fn clear_policy(host: &dyn HostRuntime, session: SessionId) {
    for key in [CHANNEL_POLICY_KEY, MAIL_CONSUMED_KEY] {
        if let Err(error) =
            host.bundle_storage()
                .set_transient_state(AGENT_CHANNELS_BUNDLE_ID, session, key, None)
        {
            tracing::debug!(%session, key, %error, "transient channel state not cleared");
        }
    }
}

/// Ask the supervisor to revive the archived direct child `handle` for
/// `mail` that `from_session` sends on `channel`, committing the mail with
/// the revival: its `/send` reply, or `None` when `handle` was already live
/// (nothing is sent then).
///
/// # Errors
/// The supervisor's refusal, or `Unavailable` without `hya/multi-agent`.
pub async fn revive(
    host: &dyn HostRuntime,
    from_session: SessionId,
    handle: &str,
    channel: &str,
    mail: &crate::send::SendRequest,
) -> Result<Option<Value>, HostError> {
    let reply = host
        .extension_registry()
        .invoke_bundle_api(BundleApiInvocation {
            bundle: MULTI_AGENT_BUNDLE_ID.to_owned(),
            method: ApiMethod::Post,
            session: Some(from_session),
            path: REVIVE_PATH.to_owned(),
            query: BTreeMap::new(),
            body: json!({ "handle": handle, "channel": channel, "mail": mail }),
        })
        .await?;
    if !(200..300).contains(&reply.status) {
        let message = reply
            .body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("revival refused")
            .to_owned();
        return Err(match reply.status {
            // A full team (`member capacity exceeded`) stays an overload.
            409 => HostError::Conflict(message),
            503 => HostError::Unavailable(message),
            _ => HostError::InvalidInput(message),
        });
    }
    Ok(reply.body.get("sent").cloned())
}
