//! A fenced member's real activation sidecar (`hya/m4-sidecar-probe`, or
//! `hya/m4-sidecar` for recovery): declaration drift on its replacement,
//! loss inside each sidecar hook, its hooks next to plugin hooks, its tool
//! under the permission plane, its rebuild on recovery, and its death after
//! a user stop.
//!
//! Replaces the sidecar cases of `crates/hya-engine/tests/it/report_and_wait.rs`,
//! `crates/hya-app/src/runtime/tests.rs`, and
//! `crates/hya-app/tests/it/resident_lifecycle.rs` that drove mock sidecar
//! factories; each process here is real and is controlled through
//! `SidecarControl` and the probe's control file.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hya_multi_agent::model::{ArchiveReason, Fact, ReportOutcome, SubagentReported};
use hya_plugin::config::PluginSpec;
use hya_plugin::messages::PluginKindWire;
use hya_proto::{Envelope, Event, PartProjection, SessionId};
use hya_provider::CompletionRequest;
use hya_tool::Decision;
use serde_json::{Value, json};

use crate::support::lifecycle::{
    BOUND, Gate, Harness, Round, SidecarControl, crashed_team_in, install_sidecar_bundle,
    install_sidecar_probe_bundle, isolated_sidecar_config_in, request_for, set_probe,
    take_probe_log,
};
use crate::support::{facts, team};

const PROBE: &str = "m4-sidecar-probe";
const WORKER: &str = "m4-sidecar-worker";

fn reported(events: &[Envelope], child: SessionId) -> Vec<SubagentReported> {
    facts(events)
        .into_iter()
        .filter_map(|fact| match fact {
            Fact::SubagentReported(report) if report.child == child => Some(report),
            _ => None,
        })
        .collect()
}

/// Model requests of `session`'s turns (handoff summaries carry no tools).
fn requests(h: &Harness, session: SessionId) -> Vec<CompletionRequest> {
    h.provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.session == session && !r.completion.tools.is_empty())
        .map(|r| r.completion.clone())
        .collect()
}

fn offers_echo(request: &CompletionRequest) -> bool {
    request
        .tools
        .iter()
        .any(|tool| tool.name.as_str() == "echo")
}

fn entries<'a>(log: &'a [Value], key: &str) -> Vec<&'a Value> {
    log.iter().filter_map(|entry| entry.get(key)).collect()
}

async fn says(h: &Harness, child: SessionId, text: &'static str) {
    h.until(child, move |p| {
        p.session.messages.iter().any(|m| {
            m.parts
                .iter()
                .any(|part| matches!(part, PartProjection::Text { text: t, .. } if t == text))
        })
    })
    .await;
}

/// Revive the archived `handle` with mail and wait until a fresh, healthy
/// probe has served the new episode's turn.
async fn revives(h: &Harness, control: &mut SidecarControl, child: SessionId, handle: &str) {
    set_probe(&json!({}));
    let marker = h
        .provider
        .script(vec![Round::unfinished("revived episode")]);
    h.mail(handle, marker).await.unwrap();
    control.started().await;
    says(h, child, "revived episode").await;
    h.idle(child, handle).await;
    assert!(offers_echo(requests(h, child).last().unwrap()));
}

/// The replacement of a lost idle sidecar declares no tools or hooks: its
/// start fails, the member fails once without a model call, and the next
/// mail revives it on a healthy sidecar.
#[tokio::test]
async fn a_replacement_sidecar_that_drifts_fails_the_member_once_and_mail_revives_it() {
    let test = "a_replacement_sidecar_that_drifts_fails_the_member_once_and_mail_revives_it";
    if isolated_sidecar_config_in("sidecar", test) {
        return;
    }
    install_sidecar_probe_bundle().await;
    let mut control = SidecarControl::new().await;
    let mut h = Harness::new().await;
    let (child, handle) = h
        .spawn_agent(PROBE, vec![Round::unfinished("first activation")])
        .await;
    control.started().await;
    h.idle(child, &handle).await;
    assert_eq!(requests(&h, child).len(), 1);

    set_probe(&json!({"drift": true}));
    control.die().await;
    let second = h.provider.script(vec![Round::unfinished("must not run")]);
    h.mail(&handle, format!("DRIFT_SECOND {second}"))
        .await
        .unwrap();
    control.started().await;
    control.stopped().await;
    h.archived(&handle).await;
    let root = h.engine.replay(h.root).await.unwrap();
    let reports = reported(&root, child);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].outcome, ReportOutcome::Failed);
    assert!(
        reports[0].report.contains("declaration"),
        "{}",
        reports[0].report
    );
    assert_eq!(
        requests(&h, child).len(),
        1,
        "the drifted wake reached the model"
    );

    revives(&h, &mut control, child, &handle).await;
    let started: Vec<_> = entries(&take_probe_log(), "started")
        .into_iter()
        .map(|started| started["drift"].as_bool().unwrap())
        .collect();
    assert_eq!(started, [false, true, false]);
    let root = h.engine.replay(h.root).await.unwrap();
    assert_eq!(reported(&root, child).len(), 1);
    h.shutdown().await;
    control.stopped().await;
}

/// The probe exits inside one sidecar hook of the member's turn: the turn
/// records no tool result and no plugin block, the member fails once with
/// "activation sidecar lost", and mail revives it on a fresh sidecar.
#[tokio::test]
async fn sidecar_loss_inside_each_hook_fails_the_member_and_mail_revives_it() {
    let test = "sidecar_loss_inside_each_hook_fails_the_member_and_mail_revives_it";
    if isolated_sidecar_config_in("sidecar", test) {
        return;
    }
    install_sidecar_probe_bundle().await;
    let mut control = SidecarControl::new().await;
    // Events reach the sidecar as fire-and-forget notifications, so a loss
    // inside the `event` hook lands before or after the first model call.
    for (stage, executed, model_calls) in [
        ("before", 0, 1..=1),
        ("after", 1, 1..=1),
        ("event", 0, 0..=1),
    ] {
        set_probe(&json!({"die": stage}));
        let mut h = Harness::new().await;
        let (child, handle) = h
            .spawn_agent(
                PROBE,
                vec![
                    Round::tool("echo", json!({})),
                    Round::unfinished("after echo"),
                ],
            )
            .await;
        control.started().await;
        h.archived(&handle).await;
        control.stopped().await;
        let log = take_probe_log();
        assert_eq!(entries(&log, "died"), [&json!(stage)], "{stage}: {log:?}");
        assert_eq!(entries(&log, "execute").len(), executed, "{stage}: {log:?}");
        let calls = requests(&h, child).len();
        assert!(model_calls.contains(&calls), "{stage}: {calls} model calls");
        let root = h.engine.replay(h.root).await.unwrap();
        let reports = reported(&root, child);
        assert_eq!(reports.len(), 1, "{stage}: {reports:?}");
        assert_eq!(
            (reports[0].outcome, reports[0].report.as_str()),
            (ReportOutcome::Failed, "activation sidecar lost"),
            "{stage}"
        );
        let events = h.engine.replay(child).await.unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(&e.event, Event::ToolResult { .. })),
            "{stage}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                &e.event,
                Event::ToolError { message_text, .. } if message_text.contains("blocked by plugin")
            )),
            "{stage}"
        );

        revives(&h, &mut control, child, &handle).await;
        h.shutdown().await;
        control.stopped().await;
    }
}

fn hook_plugin(log: &Path) -> PluginSpec {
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
        res = {{"protocol_version": 1, "plugin": {{"id": "router", "version": "0.1.0", "kind": "rust"}},
               "hooks": [{{"name": "chat.params"}}, {{"name": "tool.execute.before"}}], "tools": []}}
    elif m == "hook/chat.params":
        res = {{"outcome": "continue", "request": p["request"]}}
    elif m == "hook/tool.execute.before":
        res = {{"outcome": "continue", "input": p["input"]}}
    else:
        res = {{}}
    if m and m.startswith("hook/"):
        with open(log, "a") as f:
            f.write(json.dumps({{"hook": m[5:], "session": p.get("session")}}) + "\n")
    if "id" in msg:
        print(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": res}}), flush=True)
"#,
        log = log.to_str().unwrap()
    );
    PluginSpec {
        id: "router".to_owned(),
        kind: PluginKindWire::Rust,
        command: vec!["python3".into(), "-c".into(), script],
        timeout_ms: Some(4000),
        env: BTreeMap::new(),
        config: Default::default(),
        plugin_dir: None,
        launch: Default::default(),
    }
}

/// The member's sidecar hooks rewrite its tool input and observe only its
/// own session's events, while a plugin's hooks run for the same turn.
#[tokio::test]
async fn sidecar_hooks_rewrite_the_tool_see_only_their_session_and_compose_with_plugin_hooks() {
    let test =
        "sidecar_hooks_rewrite_the_tool_see_only_their_session_and_compose_with_plugin_hooks";
    if isolated_sidecar_config_in("sidecar", test) {
        return;
    }
    install_sidecar_probe_bundle().await;
    let mut control = SidecarControl::new().await;
    let dir = std::env::temp_dir().join(format!("hya-m4-{}", SessionId::new()));
    std::fs::create_dir(&dir).unwrap();
    let plugin_log = dir.join("plugin.jsonl");
    let mut h = Harness::open(dir, None, vec![hook_plugin(&plugin_log)]).await;
    let (child, handle) = h
        .spawn_agent(
            PROBE,
            vec![
                Round::tool("echo", json!({})),
                Round::unfinished("after echo"),
            ],
        )
        .await;
    control.started().await;
    says(&h, child, "after echo").await;
    h.idle(child, &handle).await;
    let events = h.engine.replay(child).await.unwrap();
    let plugin: Vec<Value> = std::fs::read_to_string(&plugin_log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    h.shutdown().await;
    control.stopped().await;

    let results: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::ToolResult { output, .. } => Some(output.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].contains("probe echo"), "{results:?}");
    let log = take_probe_log();
    assert_eq!(entries(&log, "execute"), [&json!({"hooked": true})]);
    let child_id = json!(child);
    assert_eq!(entries(&log, "before"), [&child_id]);
    assert_eq!(entries(&log, "after"), [&child_id]);
    let seen = entries(&log, "event");
    assert!(
        !seen.is_empty() && seen.iter().all(|session| **session == child_id),
        "{seen:?}"
    );
    let plugin_calls = |hook: &str| {
        plugin
            .iter()
            .filter(|call| call["hook"] == hook && call["session"] == child_id)
            .count()
    };
    assert_eq!(
        (
            plugin_calls("chat.params"),
            plugin_calls("tool.execute.before")
        ),
        (2, 1),
        "{plugin:?}"
    );
}

/// Under `manual`, the member's call of its sidecar tool asks: a rejected
/// call never reaches the sidecar and records the denial, an allowed one
/// runs there.
#[tokio::test]
async fn the_sidecar_tool_runs_only_when_the_permission_plane_allows_it() {
    let test = "the_sidecar_tool_runs_only_when_the_permission_plane_allows_it";
    if isolated_sidecar_config_in("sidecar", test) {
        return;
    }
    install_sidecar_probe_bundle().await;
    let mut control = SidecarControl::new().await;
    let mut h = Harness::new().await;
    h.engine
        .set_permission_mode(h.root, "manual")
        .await
        .unwrap();
    let mut asks = h.built.take_asks().unwrap();
    let root = h.root;
    let (member_asks, mut member_ask) = tokio::sync::mpsc::unbounded_channel();
    let answering = tokio::spawn(async move {
        while let Some(ask) = asks.recv().await {
            if ask.session == Some(root) {
                let _ = ask.reply.send(Decision::AllowOnce);
            } else {
                let _ = member_asks.send(ask);
            }
        }
    });
    let (child, handle) = h
        .spawn_agent(
            PROBE,
            vec![
                Round::tool("echo", json!({})),
                Round::tool("echo", json!({})),
                Round::unfinished("after both calls"),
            ],
        )
        .await;
    control.started().await;
    for decision in [Decision::Reject { feedback: None }, Decision::AllowOnce] {
        let ask = tokio::time::timeout(BOUND, member_ask.recv())
            .await
            .expect("the sidecar tool call did not ask")
            .unwrap();
        assert_eq!(ask.session, Some(child));
        ask.reply.send(decision).unwrap();
    }
    says(&h, child, "after both calls").await;
    h.idle(child, &handle).await;
    let events = h.engine.replay(child).await.unwrap();
    let offered = requests(&h, child).iter().all(offers_echo);
    h.shutdown().await;
    control.stopped().await;
    answering.abort();

    assert!(offered);
    assert_eq!(entries(&take_probe_log(), "execute").len(), 1);
    let outcomes: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::ToolResult { output, .. } => Some(format!("ok {output}")),
            Event::ToolError { message_text, .. } => Some(format!("error {message_text}")),
            _ => None,
        })
        .collect();
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert!(
        outcomes[0].starts_with("error ") && outcomes[0].contains("denied"),
        "{outcomes:?}"
    );
    assert!(
        outcomes[1].starts_with("ok ") && outcomes[1].contains("probe echo"),
        "{outcomes:?}"
    );
}

/// The crashed process left a sidecar member mid-turn with mail queued
/// behind that turn. Recovery aborts the interrupted work; the recovered
/// episode starts a new activation sidecar before it drives the queued
/// mail, so the mail's model call already offers the sidecar tool.
#[tokio::test]
async fn recovery_rebuilds_the_members_sidecar_before_its_queued_mail() {
    let test = "recovery_rebuilds_the_members_sidecar_before_its_queued_mail";
    if std::env::var("HYA_M4_CRASH_SEED").as_deref() == Ok(test) {
        let h = Harness::open(
            PathBuf::from(std::env::var_os("HYA_M4_CRASH_DIR").unwrap()),
            None,
            Vec::new(),
        )
        .await;
        let (child, handle) = h
            .spawn_agent(WORKER, vec![Round::unfinished("before the crash")])
            .await;
        h.idle(child, &handle).await;
        let gate = Arc::new(Gate::default());
        let held = h
            .provider
            .script(vec![Round::text("never answered").gated(gate.clone())]);
        h.mail(&handle, format!("IN_FLIGHT_AT_CRASH {held}"))
            .await
            .unwrap();
        gate.arrived().await;
        h.mail(&handle, "QUEUED_FOR_RECOVERY".into()).await.unwrap();
        crash_ready(h.root).await;
    }
    if isolated_sidecar_config_in("sidecar", test) {
        return;
    }
    install_sidecar_bundle().await;
    let mut control = SidecarControl::new().await;
    let mut h = crashed_team_in("sidecar", test).await;
    // The fixture's control socket keeps the crashed process's sidecar alive.
    control.started().await;
    control.die().await;
    let (handle, child) = team(&h.engine.read_projection(h.root).await.unwrap())
        .roster
        .into_iter()
        .find(|(handle, _)| handle.as_str() != "main")
        .map(|(handle, entry)| (handle, entry.session))
        .unwrap();

    let mut observed = h.provider.requests.subscribe();
    let state = hya_server::AppState::new(h.engine.clone(), Arc::new(h.agent.clone()));
    h.built.resume_interrupted(&state).await.unwrap();
    control.started().await;
    let request = request_for(&mut observed, child).await;
    assert!(offers_echo(&request), "{:?}", request.tools);
    assert!(
        serde_json::to_string(&request.messages)
            .unwrap()
            .contains("QUEUED_FOR_RECOVERY")
    );
    h.until(h.root, |p| {
        let team = team(p);
        team.archived
            .get(&handle)
            .is_some_and(|entry| entry.reason == ArchiveReason::Reported)
            || team.cursor(&handle) >= 3
    })
    .await;
    assert_eq!(
        h.engine
            .bind_runtime(&h.dir)
            .unwrap()
            .resolve_agent(WORKER)
            .unwrap()
            .stable_id,
        WORKER
    );
    h.shutdown().await;
    control.shutdown().await;
}

/// Signal the crash fixture that the seeded state is durable, then hang
/// until it kills this process.
async fn crash_ready(root: SessionId) -> ! {
    use tokio::io::AsyncWriteExt;
    let mut ready = tokio::net::TcpStream::connect(std::env::var("HYA_M4_CRASH_READY").unwrap())
        .await
        .unwrap();
    ready
        .write_all(format!("{root}\n").as_bytes())
        .await
        .unwrap();
    std::future::pending().await
}
