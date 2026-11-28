//! Mail through `hya/agent-channels` (`POST /send`); without that bundle
//! there is no mail and the callers deliver by prompt instead.

use std::collections::BTreeMap;

use hya_bundle::ApiMethod;
use hya_proto::SessionId;
use hya_runtime_abi::{BundleApiInvocation, HostError, HostRuntime};
use serde_json::{Value, json};

use crate::contract::SEND_PATH;
use crate::model::CHANNELS_BUNDLE_ID;

/// Whether `hya/agent-channels` is loaded.
pub async fn channels_loaded(host: &dyn HostRuntime) -> Result<bool, HostError> {
    host.extension_registry()
        .has_bundle(CHANNELS_BUNDLE_ID)
        .await
}

async fn post_send(
    host: &dyn HostRuntime,
    session: SessionId,
    body: Value,
) -> Result<Value, HostError> {
    let reply = host
        .extension_registry()
        .invoke_bundle_api(BundleApiInvocation {
            bundle: CHANNELS_BUNDLE_ID.to_owned(),
            method: ApiMethod::Post,
            session: Some(session),
            path: SEND_PATH.to_owned(),
            query: BTreeMap::new(),
            body,
        })
        .await?;
    if (200..300).contains(&reply.status) {
        return Ok(reply.body);
    }
    let message = reply
        .body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("mail was refused")
        .to_owned();
    Err(match reply.status {
        400 | 403 => HostError::InvalidInput(message),
        404 => HostError::NotFound(message),
        409 => HostError::Conflict(message),
        503 => HostError::Unavailable(message),
        _ => HostError::Internal(message),
    })
}

/// Send `body` from `from` to the handle `to` (its DM).
pub async fn send(
    host: &dyn HostRuntime,
    from: SessionId,
    to: &str,
    body: &str,
) -> Result<Value, HostError> {
    post_send(
        host,
        from,
        json!({ "to": to, "kind": "message", "body": body }),
    )
    .await
}

/// Send a harness notice to the live member `to` of the team rooted at `root`.
pub async fn notice(
    host: &dyn HostRuntime,
    root: SessionId,
    to: &str,
    body: &str,
) -> Result<Value, HostError> {
    post_send(
        host,
        root,
        json!({ "to": to, "body": body, "harness": true }),
    )
    .await
}

/// Send user steer mail from `from` to `to`; it passes a user stop.
pub async fn steer(
    host: &dyn HostRuntime,
    from: SessionId,
    to: &str,
    body: &str,
) -> Result<Value, HostError> {
    post_send(
        host,
        from,
        json!({ "to": to, "kind": "message", "body": body, "user_steer": true }),
    )
    .await
}
