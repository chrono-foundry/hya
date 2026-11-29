//! Team channels the supervisor creates for its members, used through
//! `hya/agent-channels` `POST /send`.
//!
//! Moved from `crates/hya-engine/src/engine/session_hooks_registration_tests.rs::concurrent_siblings_share_one_group_and_all_receive_announce`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use hya_multi_agent::model::ChannelKind;
use serde_json::json;

use crate::support::lifecycle::{Harness, Round, output};
use crate::support::{send_body, team};

/// Eight siblings spawned in one batch share one unit group channel, and
/// one announcement on it reaches every one of them.
#[tokio::test]
async fn concurrent_siblings_share_one_group_and_all_receive_an_announcement() {
    let mut h = Harness::new().await;
    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let prompt = h.provider.script(vec![Round::unfinished("sibling idle")]);
            json!({"description": format!("sibling {i}"), "prompt": prompt, "model": "fake"})
        })
        .collect();
    output(&h.tool("task", json!({"tasks": tasks})).await);
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    let siblings: Vec<String> = state
        .roster
        .keys()
        .filter(|handle| handle.as_str() != "main")
        .cloned()
        .collect();
    assert_eq!(siblings.len(), 8);
    let groups: Vec<_> = state
        .channels
        .iter()
        .filter(|(_, c)| c.kind == ChannelKind::Group && c.unit.as_deref() == Some("main"))
        .collect();
    assert_eq!(groups.len(), 1, "{groups:?}");
    let (group, view) = groups[0];
    assert!(siblings.iter().all(|handle| view.members.contains(handle)));

    send_body(
        &h.engine,
        h.root,
        json!({"to": format!("#{group}"), "kind": "announcement", "body": "one announcement"}),
    )
    .await
    .unwrap();
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    h.shutdown().await;
    for handle in &siblings {
        assert!(
            state.inboxes[handle]
                .mail
                .iter()
                .any(|mail| mail.body == "one announcement"),
            "{handle} missed the announcement"
        );
    }
}
