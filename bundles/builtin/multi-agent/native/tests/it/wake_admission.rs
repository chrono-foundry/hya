//! A user prompt and a resident wake of the lead never answer each other's
//! prompt: a prompt is admitted under its own turn's claim, so a wake that
//! meets that claim waits for its turn, and the server refuses a prompt that
//! meets a wake's turn without admitting it.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use hya_plugin::config::PluginSpec;
use hya_plugin::messages::PluginKindWire;
use hya_proto::{FinishReason, PartProjection, Role, SessionId};
use hya_runtime_abi::TurnStart;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::support::lifecycle::{BOUND, Gate, Harness, Round};

/// The lead's synthesis wake opens with this directive.
const SYNTHESIS: &str = "TEAM QUIESCED";

/// Roles of `session`'s finished messages in order, without the tool-call
/// rounds that continue an assistant turn.
async fn roles(h: &Harness, session: SessionId) -> Vec<Role> {
    h.engine
        .read_projection(session)
        .await
        .unwrap()
        .session
        .messages
        .iter()
        .filter(|m| {
            m.finish
                .is_some_and(|finish| finish != FinishReason::ToolCalls)
        })
        .map(|m| m.role)
        .collect()
}

/// A plugin that logs each `message.user.before` text, a wake's included,
/// and admits it unchanged.
fn user_text_log(log: &Path) -> PluginSpec {
    let script = format!(
        r#"
import json, sys
log = {log:?}
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    msg = json.loads(line)
    m = msg.get("method")
    p = msg.get("params") or {{}}
    if m == "initialize":
        res = {{"protocol_version": 1, "plugin": {{"id": "user-text", "version": "0.1.0", "kind": "rust"}},
               "hooks": [{{"name": "message.user.before"}}], "tools": []}}
    elif m == "hook/message.user.before":
        with open(log, "a") as f:
            f.write(json.dumps(p["text"]) + "\n")
        res = {{"outcome": "continue", "text": p["text"]}}
    else:
        res = {{}}
    if "id" in msg:
        print(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": res}}), flush=True)
"#,
        log = log.to_str().unwrap()
    );
    PluginSpec {
        id: "user-text".to_owned(),
        kind: PluginKindWire::Rust,
        command: vec!["python3".into(), "-c".into(), script],
        timeout_ms: Some(4000),
        env: BTreeMap::new(),
        plugin_dir: None,
        launch: Default::default(),
    }
}

/// How many wakes of the lead have reached their admission so far.
fn synthesis_attempts(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .matches(SYNTHESIS)
        .count()
}

async fn until_attempts(log: &Path, n: usize) {
    tokio::time::timeout(BOUND, async {
        while synthesis_attempts(log) < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "synthesis wake {n} never reached its admission; user texts: {}",
            std::fs::read_to_string(log).unwrap_or_default()
        )
    });
}

/// A user prompt admitted while the team quiesces is answered once. The
/// lead's synthesis wake reaches its admission between the prompt's
/// admission and the prompt's turn and meets the prompt's claim, so it
/// writes nothing there, instead of answering the prompt and leaving the
/// prompt's turn a second reply on the same history.
#[tokio::test]
async fn a_prompt_admitted_as_the_team_quiesces_is_answered_once() {
    let dir = std::env::temp_dir().join(format!("hya-m4-{}", SessionId::new()));
    std::fs::create_dir(&dir).unwrap();
    let log = dir.join("user-text.jsonl");
    let mut h = Harness::open(dir, None, vec![user_text_log(&log)]).await;
    let (member, handle) = h.spawn(vec![Round::unfinished("member idle")]).await;
    h.idle(member, &handle).await;
    // The first synthesis runs once the spawning turn's end is observed.
    // After it, nothing watches the lead's turns, so the next wake can only
    // learn of a claim from the host when it tries to take the turn.
    until_attempts(&log, 1).await;
    h.until(h.root, |p| {
        p.session
            .messages
            .last()
            .is_some_and(|m| m.role == Role::Assistant && m.finish.is_some())
    })
    .await;
    tokio::time::timeout(BOUND, async {
        while h.engine.turn_active(h.root) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first synthesis never ended");

    let prompt = h.provider.script(vec![Round::text("user answer")]);
    let cancel = CancellationToken::new();
    let admitted = h
        .engine
        .admit_turn(h.root, TurnStart::Always, &cancel, async {
            h.engine
                .admit_user_prompt(h.root, prompt.clone())
                .await
                .map(Some)
        })
        .await
        .unwrap()
        .unwrap();
    // Mail wakes the member; its idle quiesces the team again while the
    // prompt's claim holds the lead, and the second synthesis wake tries the
    // lead's turn inside that window.
    let gate = Arc::new(Gate::default());
    let again = h
        .provider
        .script(vec![Round::unfinished("member again").gated(gate.clone())]);
    h.mail(&handle, again).await.unwrap();
    gate.arrived().await;
    gate.release();
    h.idle(member, &handle).await;
    until_attempts(&log, 2).await;
    let finish = h
        .engine
        .run_admitted_turn(admitted, &h.agent, cancel, &[], None, None)
        .await
        .unwrap();
    assert_eq!(finish, FinishReason::Stop);
    let projection = h.engine.read_projection(h.root).await.unwrap();
    let roles = roles(&h, h.root).await;
    h.shutdown().await;
    // The wake tried the lead's turn inside the window yet wrote nothing
    // there: the prompt's own turn is the next reply after the prompt.
    let after_prompt = projection
        .session
        .messages
        .iter()
        .skip_while(|m| !(m.role == Role::User && has_text(m, &prompt)))
        .skip(1)
        .find(|m| m.role == Role::User || m.finish.is_some_and(|f| f != FinishReason::ToolCalls))
        .unwrap();
    assert!(
        after_prompt.role == Role::Assistant && has_text(after_prompt, "user answer"),
        "{:?}",
        projection.session.messages
    );
    assert!(
        roles
            .windows(2)
            .all(|pair| pair != [Role::Assistant, Role::Assistant]),
        "an assistant reply followed another on the same history: {roles:?}"
    );
}

fn has_text(message: &hya_proto::MessageProjection, needle: &str) -> bool {
    message
        .parts
        .iter()
        .any(|part| matches!(part, PartProjection::Text { text, .. } if text.contains(needle)))
}

/// `POST /v2/sessions/{root}/turns` with a prompt.
async fn create_turn(app: &axum::Router, session: SessionId, text: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("/v2/sessions/{session}/turns"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"prompt": {"text": text, "attachments": []}}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Whether a user message on `session` carries `marker`.
async fn has_user_text(h: &Harness, session: SessionId, marker: &str) -> bool {
    h.engine
        .read_projection(session)
        .await
        .unwrap()
        .session
        .messages
        .iter()
        .any(|m| m.role == Role::User && has_text(m, marker))
}

/// A client prompt that meets the lead's synthesis wake is refused with
/// `session_busy` and nothing admitted (the server has no prompt queue), and
/// the client's next prompt after the wake is answered once.
#[tokio::test]
async fn a_client_prompt_meeting_a_wake_is_refused_unadmitted_and_the_next_is_answered_once() {
    let mut h = Harness::new().await;
    let wake = Arc::new(Gate::default());
    let member = h.provider.script(vec![Round::unfinished("member idle")]);
    let lead = h
        .lead_turn(vec![
            Round::tool(
                "task",
                json!({"description": "member", "prompt": member, "subagent_type": "hya-task", "model": "fake"}),
            ),
            Round::text("lead done"),
            // The synthesis wake answers on the lead's history and takes the
            // lead's script's next round.
            Round::text("synthesis answer").gated(wake.clone()),
        ])
        .await;
    assert_eq!(lead.await.unwrap().unwrap(), FinishReason::Stop);
    wake.arrived().await;
    let state = hya_server::AppState::new(h.engine.clone(), Arc::new(h.agent.clone()))
        .with_auto_title(false);
    let app = hya_server::router(state);

    let refused = h.provider.script(vec![Round::text("never answered")]);
    let (status, body) = create_turn(&app, h.root, &refused).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "session_busy", "{body}");
    assert!(!has_user_text(&h, h.root, &refused).await);

    wake.release();
    tokio::time::timeout(BOUND, async {
        while h.engine.turn_active(h.root) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the wake's turn never ended");
    let prompt = h.provider.script(vec![Round::text("client answer")]);
    let (status, body) = create_turn(&app, h.root, &prompt).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    h.until(h.root, |p| {
        p.session.messages.last().is_some_and(|m| {
            m.role == Role::Assistant && m.finish.is_some() && has_text(m, "client answer")
        })
    })
    .await;
    let projection = h.engine.read_projection(h.root).await.unwrap();
    let refused_admitted = has_user_text(&h, h.root, &refused).await;
    h.shutdown().await;
    assert!(!refused_admitted);
    let after = projection
        .session
        .messages
        .iter()
        .skip_while(|m| !(m.role == Role::User && has_text(m, &prompt)))
        .skip(1)
        .filter(|m| {
            m.finish
                .is_some_and(|finish| finish != FinishReason::ToolCalls)
        })
        .map(|m| m.role)
        .collect::<Vec<_>>();
    assert_eq!(
        after,
        [Role::Assistant],
        "{:?}",
        projection.session.messages
    );
}
