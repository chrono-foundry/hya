//! Depth-aware tool visibility (`tool.visibility`): the lead is not offered
//! `report`; members are; the bottom layer at the depth cap
//! ([`hya_multi_agent::MAX_SUBAGENT_DEPTH`]) keeps communicating but is not
//! offered the orchestration tools.
//!
//! Moved from the depth cases of `crates/hya-engine/src/engine/turn/messages.rs`
//! (`advertise_filtering_aliases_and_validation`,
//! `reasoning_variants_depth_cap_and_gpt_apply_patch_rules`), read here from
//! the tools of the real provider requests at each depth.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeSet;

use hya_proto::SessionId;
use serde_json::json;

use crate::support::lifecycle::{Harness, Round};
use crate::support::{members, team};

fn offered(h: &Harness, session: SessionId) -> BTreeSet<String> {
    h.provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.session == session && !request.completion.tools.is_empty())
        .flat_map(|request| request.completion.tools.iter().map(|t| t.name.to_string()))
        .collect()
}

#[tokio::test]
async fn report_is_hidden_at_the_root_and_orchestration_at_the_depth_cap() {
    assert_eq!(hya_multi_agent::MAX_SUBAGENT_DEPTH, 2);
    let mut h = Harness::with_bundles(&["hya/workflow"]).await;
    let leaf = h.provider.script(vec![Round::unfinished("leaf idle")]);
    let (child, handle) = h
        .spawn(vec![
            Round::tool(
                "task",
                json!({"description": "leaf", "prompt": leaf, "model": "fake"}),
            ),
            Round::unfinished("child idle"),
        ])
        .await;
    let root = h.root;
    h.until(root, |p| {
        team(p)
            .roster
            .values()
            .filter(|r| r.session != root)
            .count()
            == 2
    })
    .await;
    let grandchild = members(&h.engine.read_projection(child).await.unwrap())
        .pop()
        .unwrap()
        .child
        .unwrap();
    h.idle(child, &handle).await;
    h.until(grandchild, |p| {
        p.session
            .messages
            .last()
            .is_some_and(|m| m.role == hya_proto::Role::Assistant && m.finish.is_some())
    })
    .await;

    let root = offered(&h, h.root);
    let depth1 = offered(&h, child);
    let depth2 = offered(&h, grandchild);
    h.shutdown().await;

    for name in ["task", "archive", "wait", "list_agents", "workflow", "bash"] {
        assert!(root.contains(name), "root lacks {name}: {root:?}");
    }
    assert!(!root.contains("report"), "{root:?}");
    for name in ["report", "task", "archive", "wait", "workflow", "bash"] {
        assert!(depth1.contains(name), "depth 1 lacks {name}: {depth1:?}");
    }
    for name in ["task", "list_agents", "search_agent", "archive", "workflow"] {
        assert!(!depth2.contains(name), "depth 2 offers {name}: {depth2:?}");
    }
    for name in ["report", "send", "bash", "wait"] {
        assert!(depth2.contains(name), "depth 2 lacks {name}: {depth2:?}");
    }
}

/// Gap 9 (row 142, `team_quick_reference_rules_tool_resolution_and_filtering`):
/// Composed system prompts for root, child, and narrowed bundle agents resolve
/// every referenced tool hint against the turn's actually offered tools and
/// omit guidance for tools not offered to that turn.
#[tokio::test]
async fn composed_prompt_tool_hints_resolve_against_offered_tools_and_filter_narrow_sets() {
    let mut h = Harness::new().await;
    let narrow_pkg = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
        "narrow-prompt-check",
        vec![hya_bundle::SourceFile::new(
            "bundle.yaml",
            "schema_version: 2\nkind: Bundle\nidentity: { id: acme/narrow-prompt, version: 1.0.0, publisher: acme }\nagents:\n  - id: narrow-worker\n    role: subagent\n    resource_view: { allow: [harness:tool/read, harness:tool/grep] }\n",
        )],
    ))
    .unwrap();
    h.publish_packages(&[narrow_pkg]);

    let (child, child_handle) = h.spawn(vec![Round::unfinished("child idle")]).await;
    h.idle(child, &child_handle).await;
    let (narrow, narrow_handle) = h
        .spawn_agent("narrow-worker", vec![Round::unfinished("narrow idle")])
        .await;
    h.idle(narrow, &narrow_handle).await;

    let captured = h.provider.captured.lock().unwrap().clone();
    h.shutdown().await;

    let first_req = |session: SessionId| {
        captured
            .iter()
            .find(|r| r.session == session && !r.completion.tools.is_empty())
            .expect("captured completion request")
            .clone()
    };

    let root_req = first_req(h.root);
    let child_req = first_req(child);
    let narrow_req = first_req(narrow);

    let root_tools: BTreeSet<&str> = root_req
        .completion
        .tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    let child_tools: BTreeSet<&str> = child_req
        .completion
        .tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    let narrow_tools: BTreeSet<&str> = narrow_req
        .completion
        .tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();

    // Verify tool-hint section in each composed prompt only names tools that
    // are actually offered in `completion.tools`.
    for (label, req, offered) in [
        ("root", &root_req, &root_tools),
        ("child", &child_req, &child_tools),
        ("narrow", &narrow_req, &narrow_tools),
    ] {
        let system = req.completion.system.as_deref().unwrap_or("");
        // Extract the `## Tool notes` / tool-hint section if present, or scan
        // tool-hint lines starting with `- ` containing backticked tool names.
        for line in system.lines() {
            let Some(rest) = line.strip_prefix("- `") else {
                continue;
            };
            let Some((tool_name, _)) = rest.split_once('`') else {
                continue;
            };
            let tool_name = tool_name.trim();
            if tool_name.is_empty()
                || tool_name.contains(' ')
                || tool_name.contains("://")
                || tool_name.starts_with('#')
                || tool_name.starts_with('^')
            {
                continue;
            }
            assert!(
                offered.contains(tool_name),
                "{label} composed prompt mentions unoffered tool `{tool_name}` (offered: {offered:?})\nline: {line}"
            );
        }
    }

    let root_system = root_req.completion.system.as_deref().unwrap_or("");
    let child_system = child_req.completion.system.as_deref().unwrap_or("");
    let narrow_system = narrow_req.completion.system.as_deref().unwrap_or("");

    // Root does not receive `report` tool or `report` hint; child does.
    assert!(!root_tools.contains("report"));
    assert!(child_tools.contains("report"));
    assert!(
        child_system.contains("`report`"),
        "child prompt must include report guidance: {child_system}"
    );
    assert!(
        !root_system.contains("- `report`"),
        "root prompt must not include `- `report`` hint: {root_system}"
    );
    // Narrow worker is not offered `task` or `archive` and its prompt must not hint them.
    assert!(!narrow_tools.contains("task"));
    assert!(!narrow_tools.contains("archive"));
    assert!(!narrow_system.contains("- `task`"));
    assert!(!narrow_system.contains("- `archive`"));
}
