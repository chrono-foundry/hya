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
