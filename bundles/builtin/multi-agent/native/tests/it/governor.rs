//! Team limits from `HYA_SUBAGENT_*`: the member stream concurrency cap and
//! the per-team message budget.
//!
//! Moved from `crates/hya-engine/tests/it/subagent_lifecycle.rs`
//! (`governor_enforces_stream_partitions_concurrency_and_max_depth`,
//! concurrency part; `resident_message_budget_kill_cancels_team_and_archives_members`),
//! where the limits were injected as `SubagentLimits`; each test here
//! re-executes itself with the environment set.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::support::lifecycle::{Gate, Harness, Round, isolated_config_in, output};
use crate::support::{send, team};

/// With a cap of two, only two of four members stream at once; a third
/// starts when one of them finishes.
#[tokio::test]
async fn member_streams_are_capped_by_max_concurrency() {
    let test = "member_streams_are_capped_by_max_concurrency";
    if isolated_config_in("governor", test, &[("HYA_SUBAGENT_MAX_CONCURRENCY", "2")]) {
        return;
    }
    let mut h = Harness::new().await;
    let gates: Vec<Arc<Gate>> = (0..4).map(|_| Arc::new(Gate::default())).collect();
    let tasks: Vec<_> = gates
        .iter()
        .enumerate()
        .map(|(i, gate)| {
            let prompt = h
                .provider
                .script(vec![Round::unfinished("done").gated(gate.clone())]);
            json!({"description": format!("m{i}"), "prompt": prompt, "model": "fake"})
        })
        .collect();
    output(&h.tool("task", json!({"tasks": tasks})).await);
    let streaming = |h: &Harness| {
        h.provider
            .captured
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.session != h.root && !request.completion.tools.is_empty())
            .count()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while streaming(&h) < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // A third stream would have to start while two permits are held.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let capped = streaming(&h);
    for gate in &gates {
        gate.release();
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while streaming(&h) < 4 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let all = streaming(&h);
    h.shutdown().await;
    assert_eq!(capped, 2);
    assert!(all >= 4, "{all}");
}

/// Mail past the per-team message budget ends the team: every member is
/// archived.
#[tokio::test]
async fn the_message_budget_ends_the_team_and_archives_its_members() {
    let test = "the_message_budget_ends_the_team_and_archives_its_members";
    if isolated_config_in("governor", test, &[("HYA_SUBAGENT_MESSAGE_BUDGET", "3")]) {
        return;
    }
    let mut h = Harness::new().await;
    let (a, a_h) = h.spawn(vec![Round::unfinished("a idle")]).await;
    h.idle(a, &a_h).await;
    let (b, b_h) = h.spawn(vec![Round::unfinished("b idle")]).await;
    h.idle(b, &b_h).await;
    for i in 0..4 {
        let (from, to) = if i % 2 == 0 {
            (h.root, a_h.as_str())
        } else {
            (a, "main")
        };
        let _ = send(&h.engine, from, to, &format!("ping {i}")).await;
    }
    h.until(h.root, |p| {
        let state = team(p);
        [&a_h, &b_h].iter().all(|handle| {
            !state.roster.contains_key(*handle) && state.archived.contains_key(*handle)
        })
    })
    .await;
    h.shutdown().await;
}
