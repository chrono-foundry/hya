//! The `task` tool's model-facing contract: its schema, input validation
//! before any spawn, and the single and batch result shapes.
//!
//! Moved from `crates/hya-tool/tests/it/agents_channel.rs`, which drove the
//! core `task` over a `SpawnerPlane`; here the lead's model calls the
//! bundle's `task` and the member rows are read from the team state.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use hya_proto::ToolPartState;
use serde_json::{Value, json};

use crate::support::lifecycle::{Harness, Round, output};
use crate::support::{members, team};

/// The structured error type and message of a refused call.
fn refusal(state: &ToolPartState) -> (String, String) {
    match state {
        ToolPartState::Error {
            message,
            value: Some(value),
            ..
        } => (
            value["error"]["type"].as_str().unwrap().to_owned(),
            message.clone(),
        ),
        _ => panic!("expected a refused call: {state:?}"),
    }
}

#[tokio::test]
async fn task_schema_contracts() {
    let h = Harness::new().await;
    output(&h.tool("list_agents", json!({})).await);
    let schema = h
        .provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.session == h.root)
        .flat_map(|request| request.completion.tools.clone())
        .find(|tool| tool.name.as_str() == "task")
        .expect("the lead is offered `task`");
    let props = &schema.input_schema["properties"];
    assert_eq!(schema.input_schema["required"], json!([]));
    assert_eq!(props["tasks"]["minItems"], 1);
    assert!(props.get("members").is_none());
    assert!(props.get("name").is_none());
    assert!(props["tasks"]["items"]["properties"].get("name").is_none());
    for gone in ["task_id", "background", "resident"] {
        assert!(props.get(gone).is_none(), "{gone} removed");
    }
    assert!(schema.description.contains("<subagent_type>-<operator>"));
    assert!(
        props["subagent_type"]["description"]
            .as_str()
            .unwrap()
            .contains("hya-task")
    );
    for inline in [
        &props["inline_agent"],
        &props["tasks"]["items"]["properties"]["inline_agent"],
    ] {
        let lower = inline["description"].as_str().unwrap().to_ascii_lowercase();
        assert!(lower.contains("request-scoped") || lower.contains("request scoped"));
        assert!(!lower.contains(".md") && !lower.contains("persist"));
        assert!(
            !inline["properties"]
                .as_object()
                .unwrap()
                .contains_key("description")
        );
    }
}

/// The removed `name` parameter and malformed batches are refused as input
/// errors before any member exists.
#[tokio::test]
async fn task_batch_validation_and_removed_name_refuse_before_any_spawn() {
    let h = Harness::new().await;
    for input in [
        json!({"description": "d", "prompt": "p", "name": "scout"}),
        json!({"members": [{"prompt": "scan", "subagent_type": "hya-task"}, {"prompt": "b", "subagent_type": "hya-task", "name": "dev"}]}),
    ] {
        let refused = h.tool("task", input).await;
        let (kind, message) = refusal(&refused);
        assert_eq!(kind, "input", "{refused:?}");
        assert!(
            message.contains("`name` was removed") && message.contains("subagent_type"),
            "{message}"
        );
    }
    for invalid in [
        json!({"tasks": []}),
        json!({"tasks": null, "description": "d", "prompt": "p"}),
        json!({"tasks": [{"prompt": "ok"}, {"prompt": "  "}]}),
        json!({"tasks": [{"prompt": "ok"}], "members": [{"prompt": "other"}]}),
    ] {
        let refused = h.tool("task", invalid.clone()).await;
        assert_eq!(refusal(&refused).0, "input", "{invalid}: {refused:?}");
    }
    let projection = h.engine.read_projection(h.root).await.unwrap();
    assert!(members(&projection).is_empty());
    assert!(
        team(&projection)
            .roster
            .keys()
            .all(|handle| handle == "main")
    );
}

/// A single spawn renders one `<task id model state>` element; a batch (and
/// its `members` alias, and a one-item batch) keeps the batch shape, prefixes
/// the shared context to every prompt and defaults the agent to `hya-task`.
#[tokio::test]
async fn task_single_and_batch_result_shapes_and_shared_context() {
    let mut h = Harness::new().await;
    let single = h.provider.script(vec![Round::unfinished("single idle")]);
    let out = h
        .tool(
            "task",
            json!({"description": "Deep dive", "prompt": single, "model": "fake"}),
        )
        .await;
    let out = output(&out).clone();
    let projection = h.engine.read_projection(h.root).await.unwrap();
    let member = members(&projection).pop().unwrap();
    assert_eq!(member.subagent_type.as_str(), "hya-task");
    assert_eq!(member.directive, single);
    let child = member.child.unwrap();
    assert_eq!(out["metadata"]["status"], "running");
    assert_eq!(out["metadata"]["model"], "fake");
    assert!(
        out["output"].as_str().unwrap().starts_with(&format!(
            "<task id=\"{child}\" model=\"fake\" state=\"running\">"
        )),
        "{out}"
    );

    for field in ["tasks", "members"] {
        let first = h.provider.script(vec![Round::unfinished("first idle")]);
        let second = h.provider.script(vec![Round::unfinished("second idle")]);
        let mut input = json!({"context": "Shared contract"});
        input[field] = json!([
            {"description": "Inspect", "prompt": first, "model": "fake"},
            {"description": "Review", "prompt": second, "subagent_type": "hya-task", "model": "fake"}
        ]);
        let result = h.tool("task", input).await;
        let result: Value = output(&result).clone();
        assert_eq!(result["metadata"]["status"], "running");
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("2 running, 0 failed"),
            "{result}"
        );
        let projection = h.engine.read_projection(h.root).await.unwrap();
        let rows = members(&projection);
        let directives: Vec<_> = rows[rows.len() - 2..]
            .iter()
            .map(|row| (row.subagent_type.as_str().to_owned(), row.directive.clone()))
            .collect();
        assert_eq!(
            directives,
            [
                ("hya-task".to_owned(), format!("Shared contract\n\n{first}")),
                (
                    "hya-task".to_owned(),
                    format!("Shared contract\n\n{second}")
                ),
            ]
        );
    }

    let only = h.provider.script(vec![Round::unfinished("only idle")]);
    let result = h
        .tool(
            "task",
            json!({"tasks": [{"prompt": only, "model": "fake"}]}),
        )
        .await;
    let result = output(&result);
    let handle = result["metadata"]["members"][0]["member"].as_str().unwrap();
    assert!(
        team(&h.engine.read_projection(h.root).await.unwrap())
            .roster
            .contains_key(handle),
        "{result}"
    );
    h.shutdown().await;
}

/// Handles are `<parent>/<subagent_type>-<operator>`: unique within the
/// team, nested under the spawning member, and an archived member's leaf is
/// never handed out again.
/// (`crates/hya-engine/tests/it/subagent_lifecycle.rs::handle_naming_prefix_sanitization_nesting_and_seeded_reproducibility`
/// and `handle_naming_never_reuses_archived_leaf_and_preserves_legacy_counter_handles`,
/// without the seeded operator RNG.)
#[tokio::test]
async fn handles_are_unique_nested_and_never_reuse_an_archived_leaf() {
    let mut h = Harness::new().await;
    let leaf = h.provider.script(vec![Round::unfinished("leaf idle")]);
    let (lead, lead_h) = h
        .spawn(vec![
            Round::tool(
                "task",
                json!({"description": "leaf", "prompt": leaf, "model": "fake"}),
            ),
            Round::unfinished("lead idle"),
        ])
        .await;
    h.idle(lead, &lead_h).await;
    let (first, first_h) = h.spawn(vec![Round::unfinished("first idle")]).await;
    h.idle(first, &first_h).await;
    output(&h.tool("archive", json!({"target": first_h})).await);
    h.archived(&first_h).await;
    let mut later = Vec::new();
    for _ in 0..3 {
        later.push(h.spawn(vec![Round::unfinished("later idle")]).await.1);
    }
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    h.shutdown().await;

    let top: Vec<&String> = std::iter::once(&lead_h)
        .chain(std::iter::once(&first_h))
        .chain(later.iter())
        .collect();
    for handle in &top {
        let leaf = handle
            .strip_prefix("main/")
            .expect("a direct member of main");
        let operator = leaf
            .strip_prefix("hya-task-")
            .expect("named after its agent");
        assert!(!operator.is_empty() && !operator.contains('/'), "{handle}");
    }
    let unique: std::collections::BTreeSet<_> = top.iter().collect();
    assert_eq!(unique.len(), top.len(), "{top:?}");
    assert!(!later.contains(&first_h));
    let nested: Vec<_> = state
        .roster
        .keys()
        .filter(|handle| handle.starts_with(&format!("{lead_h}/")))
        .collect();
    assert_eq!(nested.len(), 1, "{:?}", state.roster.keys());
    assert!(
        nested[0]
            .strip_prefix(&format!("{lead_h}/hya-task-"))
            .is_some_and(|operator| !operator.is_empty()),
        "{nested:?}"
    );
}
