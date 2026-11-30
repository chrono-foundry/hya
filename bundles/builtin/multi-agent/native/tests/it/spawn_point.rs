//! The bundle-declared point `hya/multi-agent:spawn` replaces the core
//! `agent.spawn` hook: it is dispatched once per created member with
//! `{parent, child}`, and every observer is reached (observers answer
//! nothing, so dispatch does not stop at the first).
//!
//! Replaces the `agent_spawn` half of
//! `crates/hya-engine/tests/it/permissions_and_tools.rs::session_lifecycle_and_agent_spawn_hooks_fire_best_effort`
//! (plan 5.1 "F adds the declared-point test"), observed by two JSON-RPC
//! plugins subscribed to the point by name.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::Path;

use hya_plugin::config::PluginSpec;
use hya_plugin::messages::PluginKindWire;
use hya_proto::SessionId;
use serde_json::{Value, json};

use crate::support::lifecycle::{Harness, Round};
use crate::support::members;

fn observer(id: &str, log: &Path) -> PluginSpec {
    let script = format!(
        r#"
import json, sys
log = {log:?}
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        res = {{"protocol_version": 1, "plugin": {{"id": "{id}", "version": "0.1.0", "kind": "rust"}},
               "hooks": [{{"name": "hya/multi-agent:spawn"}}], "tools": []}}
        print(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": res}}), flush=True)
    elif m == "hook/hya/multi-agent:spawn":
        with open(log, "a") as f:
            f.write(json.dumps(msg["params"]) + "\n")
        print(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": None}}), flush=True)
    elif "id" in msg:
        print(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": {{}}}}), flush=True)
"#,
        log = log.to_str().unwrap()
    );
    PluginSpec {
        id: id.to_owned(),
        kind: PluginKindWire::Rust,
        command: vec!["python3".into(), "-c".into(), script],
        timeout_ms: Some(4000),
        env: BTreeMap::new(),
        config: Default::default(),
        plugin_dir: None,
        launch: Default::default(),
    }
}

fn calls(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn spawn_point_reaches_every_observer_once_per_member() {
    let dir = std::env::temp_dir().join(format!("hya-m4-{}", SessionId::new()));
    std::fs::create_dir(&dir).unwrap();
    let (first, second) = (dir.join("first.jsonl"), dir.join("second.jsonl"));
    let plugins = vec![observer("first", &first), observer("second", &second)];
    let mut h = Harness::open(dir, None, plugins).await;
    let a = h.provider.script(vec![Round::unfinished("a idle")]);
    let b = h.provider.script(vec![Round::unfinished("b idle")]);
    let spawned = h
        .tool(
            "task",
            json!({"tasks": [
                {"description": "A", "prompt": a, "model": "fake"},
                {"description": "B", "prompt": b, "model": "fake"},
            ]}),
        )
        .await;
    crate::support::lifecycle::output(&spawned);
    let children: Vec<SessionId> = members(&h.engine.read_projection(h.root).await.unwrap())
        .iter()
        .map(|row| row.child.unwrap())
        .collect();
    let (first, second) = (calls(&first), calls(&second));
    h.shutdown().await;

    let expected: Vec<Value> = children
        .iter()
        .map(|child| json!({"parent": h.root, "child": child}))
        .collect();
    assert_eq!(children.len(), 2);
    for observed in [first, second] {
        let mut observed = observed;
        observed.sort_by_key(Value::to_string);
        let mut expected = expected.clone();
        expected.sort_by_key(Value::to_string);
        assert_eq!(observed, expected);
    }
}

/// Reviving an archived member is not a spawn: the point is not dispatched
/// again, and each new episode starts from one context boundary (the
/// handoff) instead of the prior episodes' messages.
/// (`crates/hya-engine/src/engine/session_hooks_registration_tests.rs::revive_boundary_bypasses_user_hooks_keeps_latest_context_and_skips_spawn_hook`.)
#[tokio::test]
async fn revival_skips_the_spawn_point_and_starts_from_one_context_boundary() {
    let dir = std::env::temp_dir().join(format!("hya-m4-{}", SessionId::new()));
    std::fs::create_dir(&dir).unwrap();
    let log = dir.join("observer.jsonl");
    let mut h = Harness::open(dir, None, vec![observer("observer", &log)]).await;
    let (child, handle) = h.spawn(vec![Round::unfinished("first episode")]).await;
    h.idle(child, &handle).await;
    assert_eq!(calls(&log).len(), 1);

    let mut prior = Vec::new();
    for episode in ["second episode", "third episode"] {
        prior.extend(
            h.engine
                .read_projection(child)
                .await
                .unwrap()
                .session
                .messages
                .iter()
                .map(|m| m.id),
        );
        crate::support::lifecycle::output(
            &h.tool(
                "archive",
                json!({"target": handle, "reason": "next episode"}),
            )
            .await,
        );
        h.archived(&handle).await;
        let next = h.provider.script(vec![Round::unfinished(episode)]);
        h.mail(&handle, format!("{episode} {next}")).await.unwrap();
        h.idle(child, &handle).await;
    }
    let observed = calls(&log);
    let request = h
        .provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|request| request.session == child && !request.completion.tools.is_empty())
        .unwrap()
        .completion
        .clone();
    let projection = h.engine.read_projection(child).await.unwrap();
    h.shutdown().await;

    assert_eq!(observed.len(), 1, "{observed:?}");
    let boundary = |text: &str| text.starts_with(hya_provider::COMPACT_CONTEXT_MARKER);
    let boundaries = projection
        .session
        .messages
        .iter()
        .filter(|m| m.role == hya_proto::Role::System)
        .filter(|m| {
            m.parts.iter().any(
                |p| matches!(p, hya_proto::PartProjection::Text { text, .. } if boundary(text)),
            )
        })
        .count();
    assert_eq!(boundaries, 2);
    assert!(request.messages.iter().all(|m| !prior.contains(&m.id())));
    assert_eq!(
        request
            .messages
            .iter()
            .filter(
                |m| matches!(m, hya_proto::Message::System { content, .. } if boundary(content))
            )
            .count(),
        1
    );
}

/// Gap 2 (row 108, `registered_session_start_precedes_hooks_and_batches_initial_mail_wake`):
/// Verifies hook ordering (`hya/multi-agent:spawn` + `message.user.before`),
/// rewritten user text landing durably in the child's user message, AND that
/// additional mail arriving before the child's first wake coalesces into
/// exactly ONE combined wake prompt (never duplicate wakes).
#[tokio::test]
async fn spawn_hook_order_rewritten_user_text_and_single_batched_initial_wake() {
    fn ordering_and_rewrite_plugin(log: &Path) -> PluginSpec {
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
        res = {{"protocol_version": 1, "plugin": {{"id": "order-rewrite", "version": "0.1.0", "kind": "rust"}},
               "hooks": [{{"name": "hya/multi-agent:spawn"}}, {{"name": "message.user.before"}}], "tools": []}}
    elif m == "hook/hya/multi-agent:spawn":
        with open(log, "a") as f:
            f.write(json.dumps({{"kind": "spawn", "child": p.get("child")}}) + "\n")
        res = None
    elif m == "hook/message.user.before":
        text = p["text"]
        with open(log, "a") as f:
            f.write(json.dumps({{"kind": "user", "session": p.get("session"), "text": text}}) + "\n")
        res = {{"outcome": "continue", "text": text + " [rewritten]"}}
    else:
        res = {{}}
    if "id" in msg:
        print(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": res}}), flush=True)
"#,
            log = log.to_str().unwrap()
        );
        PluginSpec {
            id: "order-rewrite".to_owned(),
            kind: PluginKindWire::Rust,
            command: vec!["python3".into(), "-c".into(), script],
            timeout_ms: Some(4000),
            env: BTreeMap::new(),
            config: Default::default(),
            plugin_dir: None,
            launch: Default::default(),
        }
    }

    // 1. Spawn hook fires and `message.user.before` rewrites the child's user prompt durably.
    let dir = std::env::temp_dir().join(format!("hya-m4-{}", SessionId::new()));
    std::fs::create_dir(&dir).unwrap();
    let log = dir.join("events.jsonl");
    let mut h = Harness::open(dir, None, vec![ordering_and_rewrite_plugin(&log)]).await;
    let (child, handle) = h.spawn(vec![Round::unfinished("rewritten idle")]).await;
    h.idle(child, &handle).await;
    let child_proj = h.engine.read_projection(child).await.unwrap();
    let logged = calls(&log);
    h.shutdown().await;

    assert!(
        logged
            .iter()
            .any(|v| v["kind"] == "spawn" && v["child"] == json!(child)),
        "spawn hook missing for child: {logged:?}"
    );
    assert!(
        logged
            .iter()
            .any(|v| v["kind"] == "user" && v["session"] == json!(child)),
        "message.user.before missing for child: {logged:?}"
    );
    assert!(
        child_proj.session.messages.iter().any(|m| {
            m.role == hya_proto::Role::User
                && m.parts.iter().any(|p| {
                    matches!(
                        p,
                        hya_proto::PartProjection::Text { text, .. } if text.contains("[rewritten]")
                    )
                })
        }),
        "rewritten user text did not land in child messages: {:?}",
        child_proj.session.messages
    );

    // 2. When a child's turn lease is held before its first wake and a second
    // mail arrives, both directives coalesce into EXACTLY ONE combined wake.
    let dir2 = std::env::temp_dir().join(format!("hya-m4-{}", SessionId::new()));
    std::fs::create_dir(&dir2).unwrap();
    let log2 = dir2.join("events2.jsonl");
    let mut h2 = Harness::open(dir2, None, vec![ordering_and_rewrite_plugin(&log2)]).await;
    // Park the child first (`deliver: false`), hold its turn lease so mail
    // cannot start a turn yet, mail BOTH "do X" and "do Y too", then release
    // the lease and verify ONE combined wake arrives.
    let spawned = h2
        .engine
        .invoke_bundle_api(hya_engine::BundleApiCall {
            bundle: "hya/multi-agent".into(),
            method: hya_engine::ApiMethod::Post,
            session: Some(h2.root),
            path: "/members/spawn".into(),
            query: BTreeMap::new(),
            body: json!({"caller": "hya-main", "agent": "hya-task", "label": "batched"}),
        })
        .await
        .unwrap();
    assert_eq!(spawned.status, 200, "{}", spawned.body);
    let c2: SessionId = serde_json::from_value(spawned.body["session"].clone()).unwrap();
    let h2_handle = spawned.body["handle"].as_str().unwrap().to_owned();

    let held_lease = h2.engine.try_begin_turn(c2).unwrap();
    let marker = h2.provider.script(vec![Round::unfinished("batched idle")]);
    h2.mail(&h2_handle, format!("do X {marker}")).await.unwrap();
    h2.mail(&h2_handle, "do Y too".into()).await.unwrap();
    // Wait until both mails are durable in the root inbox while `held_lease` prevents any wake.
    h2.until(h2.root, |p| {
        crate::support::team(p).inbox_len(&h2_handle) >= 2
    })
    .await;
    assert!(
        h2.engine
            .read_projection(c2)
            .await
            .unwrap()
            .session
            .messages
            .is_empty(),
        "no wake may commit while the child's turn lease is held"
    );
    drop(held_lease);
    h2.until(c2, |p| {
        p.session
            .messages
            .iter()
            .any(|m| m.role == hya_proto::Role::Assistant && m.finish.is_some())
    })
    .await;
    h2.idle(c2, &h2_handle).await;
    let c2_proj = h2.engine.read_projection(c2).await.unwrap();
    h2.shutdown().await;

    let user_texts: Vec<String> = c2_proj
        .session
        .messages
        .iter()
        .filter(|m| m.role == hya_proto::Role::User)
        .flat_map(|m| {
            m.parts.iter().filter_map(|p| match p {
                hya_proto::PartProjection::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
        })
        .collect();
    let expected =
        format!("[mail from main] do X {marker}\n\n[mail from main] do Y too [rewritten]");
    assert_eq!(
        user_texts,
        vec![expected],
        "expected exactly one coalesced initial wake, got: {user_texts:?}"
    );
}
