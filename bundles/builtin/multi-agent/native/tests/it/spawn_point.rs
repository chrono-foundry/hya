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
