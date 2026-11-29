//! A member's own `task` call nests a second generation: both register on
//! the root's roster as residents and link through their parents' members.
//!
//! Moved from `crates/hya-app/tests/it/nested_spawn_tree.rs`; the members are
//! spawned by model `task` calls instead of the core spawn queue.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use hya_multi_agent::model::{Fact, MemberSpawned, RosterStatus, SubagentMode};
use hya_proto::{AgentName, MemberId};
use serde_json::json;

use crate::support::lifecycle::{Harness, Round};
use crate::support::{members, team};

#[tokio::test]
async fn nested_spawn_reaches_root_tree_and_registers_two_generations_in_roster() {
    // `hya-scout` reads with `hya/coding-extras` tools.
    let mut h = Harness::with_bundles(&["hya/coding-extras"]).await;
    let grandchild_directive = h
        .provider
        .script(vec![Round::unfinished("grandchild idle")]);
    let (child, _) = h
        .spawn(vec![
            Round::tool(
                "task",
                json!({
                    "description": "spawn hya-scout",
                    "prompt": grandchild_directive,
                    "subagent_type": "hya-scout",
                    "model": "fake"
                }),
            ),
            Round::unfinished("child idle"),
        ])
        .await;

    h.until(h.root, |root| {
        let team = team(root);
        let descendants: Vec<_> = team
            .roster
            .values()
            .filter(|e| e.session != h.root)
            .collect();
        descendants.len() >= 2 && descendants.iter().all(|e| e.status == RosterStatus::Idle)
    })
    .await;
    h.until(child, |child_projection| {
        members(child_projection).iter().any(|m| m.child.is_some())
    })
    .await;
    let root_projection = h.engine.read_projection(h.root).await.unwrap();
    let child_projection = h.engine.read_projection(child).await.unwrap();
    assert!(
        members(&root_projection)
            .iter()
            .any(|m| m.child == Some(child))
    );
    let grandchild = members(&child_projection)
        .iter()
        .find_map(|m| m.child)
        .expect("grandchild member row");

    // Pending (unlinked) member row does not disrupt descendant roster lookup.
    h.engine
        .store()
        .append_event(
            h.root,
            &Fact::MemberSpawned(MemberSpawned {
                member: MemberId::new(),
                child: None,
                subagent_type: AgentName::new("pending"),
                description: "pending fixture member".to_string(),
                depth: 1,
                directive: String::new(),
                tool_call: None,
            })
            .into_event(h.root),
        )
        .await
        .unwrap();

    let projection = h.engine.read_projection(h.root).await.unwrap();
    h.shutdown().await;
    let team = team(&projection);
    for (session, agent_type) in [
        (child, AgentName::new("hya-task")),
        (grandchild, AgentName::new("hya-scout")),
    ] {
        let entry = team
            .roster
            .values()
            .find(|e| e.session == session)
            .expect("descendant roster entry");
        assert!(!entry.handle.is_empty());
        assert_eq!(entry.agent_type, agent_type);
        assert_eq!(entry.mode, SubagentMode::Resident);
    }
    assert!(
        team.roster
            .values()
            .all(|e| e.session != h.root || e.handle == "main")
    );
}
