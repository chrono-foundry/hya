//! `run.headless` pending-work lines: a headless run stays open while the
//! lead has a live member or unread mail, and not after.
//!
//! Moved from the domain rules of `crates/hya-app/src/lead_wrapup.rs`
//! (`pending_holds_for_unread_mail_live_roster_and_active_workflow_only`,
//! parts 1 and 2), which read the core team projection directly and were
//! deleted with the file in B.2; here the lines come from the bundles' hooks.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use hya_engine::hooks::HeadlessRunPhase;
use hya_proto::FinishReason;
use serde_json::json;

use crate::support::lifecycle::{Harness, Round, output};
use crate::support::send;

async fn pending(h: &Harness) -> Vec<String> {
    h.engine
        .headless_run_lines(
            h.root,
            HeadlessRunPhase::TurnEnded {
                finish: FinishReason::Stop,
            },
        )
        .await
}

#[tokio::test]
async fn a_live_member_and_unread_lead_mail_hold_the_headless_run_open() {
    let mut h = Harness::new().await;
    assert!(pending(&h).await.is_empty(), "{:?}", pending(&h).await);
    let (child, handle) = h.spawn(vec![Round::unfinished("worker idle")]).await;
    h.idle(child, &handle).await;
    let live = pending(&h).await;
    assert!(live.iter().any(|line| line.contains(&handle)), "{live:?}");

    send(&h.engine, child, "main", "result for the lead")
        .await
        .unwrap();
    let unread = pending(&h).await;
    assert!(
        unread.iter().any(|line| line.contains("unread")),
        "{unread:?}"
    );
    // `wait` returns new mail once and marks it read.
    output(&h.tool("wait", json!({"timeout_secs": 0})).await);
    let read = pending(&h).await;
    assert!(read.iter().all(|line| !line.contains("unread")), "{read:?}");

    output(&h.tool("archive", json!({"target": handle})).await);
    h.archived(&handle).await;
    let after = pending(&h).await;
    h.shutdown().await;
    assert!(after.is_empty(), "{after:?}");
}
