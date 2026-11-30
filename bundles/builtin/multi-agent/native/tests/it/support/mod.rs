//! Shared fixtures: the team as this bundle folds it, its durable facts, and
//! the live member claims.
#![allow(clippy::unwrap_used, clippy::expect_used)]

pub mod lifecycle;

use std::collections::BTreeMap;
use std::sync::OnceLock;

use hya_bundle::BuiltinBundleSelection;
use hya_engine::{ApiMethod, BundleApiCall, SessionEngine};
use hya_multi_agent::fold::{fold_fact, fold_mail};
use hya_multi_agent::model::{Fact, MailFact, MailMessage, MemberProjection, TeamState};
use hya_proto::{Envelope, Projection, SessionId};
use hya_runtime_abi::StateEdit;
use hya_store::SessionStore;
use serde_json::{Value, json};
use tokio::sync::{RwLock, RwLockReadGuard};

/// Engine settings that compose, on the bare kernel, this bundle, the
/// `hya/agent-channels` its mail goes through, the `hya/hashline` `read` and
/// `grep` members read `channel://` with in production, the `hya/core-agents`
/// lead (`hya-main`), and `extra`. Each native one is a dev-dependency, so its
/// cdylib comes from the same Cargo invocation.
pub fn settings(extra: &[&str]) -> hya_app::config::EngineSettings {
    hya_bundle_prepare::install_source_preparer();
    let mut settings = hya_app::config::EngineSettings::default();
    settings.set_builtin_bundles(BuiltinBundleSelection {
        enable: [
            "hya/multi-agent",
            "hya/agent-channels",
            "hya/hashline",
            "hya/core-agents",
        ]
        .iter()
        .chain(extra)
        .map(|id| (*id).to_owned())
        .collect(),
        ..BuiltinBundleSelection::bare()
    });
    settings
}

/// [`settings`] backed by an isolated `config_dir` whose `permissions.toml`
/// records `ProjectTrust::All` for `trusted_dir`.
pub fn settings_with_trusted_dir(
    extra: &[&str],
    config_dir: &std::path::Path,
    trusted_dir: &std::path::Path,
) -> hya_app::config::EngineSettings {
    hya_bundle_prepare::install_source_preparer();
    std::fs::create_dir_all(config_dir).unwrap();
    let config_path = config_dir.join("config.toml");
    hya_app::config::set_project_trust(
        &config_path,
        trusted_dir,
        hya_app::config::ProjectTrust::All,
    )
    .unwrap();
    let mut settings = hya_app::config::load_effective_config(&config_path, &[])
        .unwrap()
        .settings;
    settings.set_builtin_bundles(BuiltinBundleSelection {
        enable: [
            "hya/multi-agent",
            "hya/agent-channels",
            "hya/hashline",
            "hya/core-agents",
        ]
        .iter()
        .chain(extra)
        .map(|id| (*id).to_owned())
        .collect(),
        ..BuiltinBundleSelection::bare()
    });
    settings
}

/// Same as [`settings`] but with `hya/agent-channels` omitted, for testing
/// standalone `hya/multi-agent` without the channels bundle.
pub fn settings_without_channels() -> hya_app::config::EngineSettings {
    hya_bundle_prepare::install_source_preparer();
    let mut settings = hya_app::config::EngineSettings::default();
    settings.set_builtin_bundles(BuiltinBundleSelection {
        enable: ["hya/multi-agent", "hya/hashline", "hya/core-agents"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        ..BuiltinBundleSelection::bare()
    });
    settings
}

/// The `hya/multi-agent` state of `projection` (roster, archive, members,
/// handoff; channels and inboxes once the bundle reducer observes mail).
pub fn team(projection: &Projection) -> TeamState {
    TeamState::of(projection).unwrap()
}

/// Member rows `projection`'s session spawned.
pub fn members(projection: &Projection) -> Vec<MemberProjection> {
    team(projection).members
}

/// `hya/multi-agent` facts of a replayed log, in order.
pub fn facts(events: &[Envelope]) -> Vec<Fact> {
    events
        .iter()
        .filter_map(|envelope| Fact::from_event(&envelope.event).map(|(_, fact)| fact))
        .collect()
}

/// Mail a session's `events` delivered to `handle`, read or not: each message
/// is taken as its send lands in the inbox, since the folded inbox drops mail
/// once `handle` takes it in (a consumed cursor, a registration, or the end of
/// a resident turn), which a woken reader may do before the test looks.
pub fn delivered(events: &[Envelope], handle: &str) -> Vec<MailMessage> {
    let decode = |state: &Value| -> TeamState { serde_json::from_value(state.clone()).unwrap() };
    let mut state = json!({});
    let mut delivered = Vec::new();
    for envelope in events {
        if let Some((_, fact)) = Fact::from_event(&envelope.event) {
            fold_fact(&mut StateEdit::new(&mut state).unwrap(), fact).unwrap();
        } else if let Some((_, fact)) = MailFact::from_event(&envelope.event) {
            let before = decode(&state).inbox_len(handle);
            fold_mail(&mut StateEdit::new(&mut state).unwrap(), fact).unwrap();
            let team = decode(&state);
            if team.inbox_len(handle) > before {
                delivered.push(team.inboxes[handle].mail.last().unwrap().clone());
            }
        }
    }
    delivered
}

/// Sessions holding a live member claim.
pub async fn active_members(store: &SessionStore) -> Vec<SessionId> {
    store
        .list_active_bundle_claims(hya_proto::SESSION_FENCE_CLAIMS)
        .await
        .unwrap()
        .into_iter()
        .map(|claim| claim.claim_key.parse().unwrap())
        .collect()
}

/// `POST /send` of `hya/agent-channels` as `sender`: the one send path.
///
/// # Errors
/// The reply's error message when the send is refused.
pub async fn send(
    engine: &SessionEngine,
    sender: SessionId,
    to: &str,
    body: &str,
) -> Result<Value, String> {
    send_body(
        engine,
        sender,
        json!({"to": to, "kind": "message", "body": body}),
    )
    .await
}

/// `POST /send` with an explicit request body.
///
/// # Errors
/// The reply's error message when the send is refused.
pub async fn send_body(
    engine: &SessionEngine,
    sender: SessionId,
    body: Value,
) -> Result<Value, String> {
    let reply = api(
        engine,
        "hya/agent-channels",
        ApiMethod::Post,
        sender,
        "/send",
        body,
    )
    .await;
    if reply.0 == 200 {
        Ok(reply.1)
    } else {
        Err(reply.1["error"]["message"]
            .as_str()
            .map_or_else(|| reply.1.to_string(), str::to_owned))
    }
}

/// One session-scoped BundleApi call; `(status, body)`.
pub async fn api(
    engine: &SessionEngine,
    bundle: &str,
    method: ApiMethod,
    session: SessionId,
    path: &str,
    body: Value,
) -> (u16, Value) {
    let reply = engine
        .invoke_bundle_api(BundleApiCall {
            bundle: bundle.to_owned(),
            method,
            session: Some(session),
            path: path.to_owned(),
            query: BTreeMap::new(),
            body,
        })
        .await
        .unwrap();
    (reply.status, reply.body)
}

static ENV_LOCK: OnceLock<RwLock<()>> = OnceLock::new();

/// Shared gate for tests that read process environment.
pub async fn env_read_lock() -> RwLockReadGuard<'static, ()> {
    ENV_LOCK.get_or_init(|| RwLock::new(())).read().await
}
