//! `report`, final answers and `wait` through real member turns: what ends
//! an episode, what the report gate refuses, and what the lead's `wait`
//! returns.
//!
//! Moved from `crates/hya-engine/tests/it/report_and_wait.rs`, where the
//! cases drove `ResidentSupervisor::{report_gate, submit_report}` and the
//! core `LifecyclePlane` directly; here members call the bundle's `report`
//! and the lead's model calls `wait`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use hya_multi_agent::model::{ArchiveReason, ChannelKind, Fact, ReportOutcome};
use hya_proto::{Event, FinishReason, PartProjection, Role, SessionId, ToolPartState};
use hya_provider::FakeStep;
use serde_json::{Value, json};

use crate::support::lifecycle::{Gate, Harness, Round, output};
use crate::support::{facts, members, team};

fn report_call(result: &str) -> FakeStep {
    FakeStep::ToolCall {
        name: "report".into(),
        input: json!({"result": result}),
    }
}

/// One round of several tool calls.
fn batch(steps: Vec<FakeStep>) -> Round {
    let mut round = Round::text("");
    round.steps = steps;
    round.steps.push(FakeStep::Finish(FinishReason::ToolCalls));
    round
}

async fn reports(h: &Harness, child: SessionId) -> Vec<(ReportOutcome, String)> {
    facts(&h.engine.replay(h.root).await.unwrap())
        .into_iter()
        .filter_map(|fact| match fact {
            Fact::SubagentReported(report) if report.child == child => {
                Some((report.outcome, report.report))
            }
            _ => None,
        })
        .collect()
}

async fn until_reports(h: &Harness, child: SessionId, count: usize) {
    let mut events = h.engine.bus().subscribe();
    tokio::time::timeout(crate::support::lifecycle::BOUND, async {
        while reports(h, child).await.len() < count {
            events.recv().await.unwrap();
        }
    })
    .await
    .expect("member report not recorded");
}

fn member_requests(h: &Harness, session: SessionId) -> usize {
    h.provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.session == session && !request.completion.tools.is_empty())
        .count()
}

/// The rejection the report gate produced for `child`: the refused `report`
/// result, or the harness notice that follows a refused archive at turn end.
async fn report_rejection(h: &Harness, child: SessionId, handle: &str) -> String {
    let mut found = None;
    let mut events = h.engine.bus().subscribe();
    tokio::time::timeout(crate::support::lifecycle::BOUND, async {
        loop {
            let projection = h.engine.read_projection(child).await.unwrap();
            let refused = projection
                .session
                .messages
                .iter()
                .flat_map(|m| &m.parts)
                .find_map(|part| match part {
                    PartProjection::Tool {
                        name,
                        state: ToolPartState::Error { message, .. },
                        ..
                    } if name.as_str() == "report" && message.contains("report rejected") => {
                        Some(message.clone())
                    }
                    _ => None,
                });
            let noticed = team(&h.engine.read_projection(h.root).await.unwrap())
                .inboxes
                .get(handle)
                .and_then(|inbox| {
                    inbox
                        .mail
                        .iter()
                        .find(|mail| mail.body.contains("report rejected"))
                        .map(|mail| mail.body.clone())
                });
            if let Some(text) = refused.or(noticed) {
                found = Some(text);
                break;
            }
            events.recv().await.unwrap();
        }
    })
    .await
    .expect("the report gate did not refuse");
    found.unwrap()
}

/// A report with mail the member has not read is refused with the channel
/// holding it and every call that reads or answers it; the member stays live
/// and unreported. (`report_gate_rejects_unread_mail_live_children_and_accepts_current_wake_mail`, part 1.)
#[tokio::test]
async fn report_with_unread_mail_is_refused_with_the_ways_to_read_it() {
    let mut h = Harness::new().await;
    let gate = Arc::new(Gate::default());
    let (child, handle) = h
        .spawn(vec![batch(vec![report_call("early")]).gated(gate.clone())])
        .await;
    gate.arrived().await;
    let follow = h.provider.script(vec![Round::unfinished("answered")]);
    h.mail(&handle, format!("one question first {follow}"))
        .await
        .unwrap();
    gate.release();
    let rejection = report_rejection(&h, child, &handle).await;
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    let dm = state
        .channels
        .iter()
        .find(|(_, c)| {
            c.kind == ChannelKind::Dm && c.members.contains("main") && c.members.contains(&handle)
        })
        .unwrap()
        .0
        .clone();
    let reported = reports(&h, child).await;
    h.shutdown().await;
    for needle in [
        "unread mail",
        &format!("#{dm}"),
        &format!("`read channel://{dm}`"),
        "`list_channel`",
        "`send`",
        "`wait`",
    ] {
        assert!(rejection.contains(needle), "missing {needle}: {rejection}");
    }
    assert!(state.roster.contains_key(&handle));
    assert!(reported.is_empty(), "{reported:?}");
}

/// A member with a live child of its own cannot report.
/// (`report_gate_rejects_unread_mail_live_children_and_accepts_current_wake_mail`, part 2.)
#[tokio::test]
async fn report_with_a_live_child_is_refused() {
    let mut h = Harness::new().await;
    let sub = h.provider.script(vec![Round::unfinished("sub idle")]);
    let (child, handle) = h
        .spawn(vec![
            Round::tool(
                "task",
                json!({"description": "sub", "prompt": sub, "model": "fake"}),
            ),
            batch(vec![report_call("done too early")]),
        ])
        .await;
    let rejection = report_rejection(&h, child, &handle).await;
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    let reported = reports(&h, child).await;
    h.shutdown().await;
    assert!(rejection.contains("live children"), "{rejection}");
    assert!(state.roster.contains_key(&handle));
    assert!(reported.is_empty(), "{reported:?}");
}

/// An accepted `report` ends the member's turn after its tool batch (no
/// further model call), a second `report` in the same batch is refused, and
/// the report reaches the lead's inbox, the member row and the archive;
/// mail revives the member for a second episode that reports again.
/// (`accepted_report_ends_turn_after_batch_rejects_duplicate_and_revives`,
/// `report_archives_end_to_end_mints_channels_and_revives_via_handle_and_dm`.)
#[tokio::test]
async fn accepted_report_ends_the_turn_refuses_a_duplicate_archives_and_revives() {
    let mut h = Harness::new().await;
    let (child, handle) = h
        .spawn(vec![batch(vec![
            report_call("first report"),
            report_call("second report"),
        ])])
        .await;
    until_reports(&h, child, 1).await;
    h.archived(&handle).await;
    assert_eq!(member_requests(&h, child), 1);
    let log = h.engine.replay(child).await.unwrap();
    let results: Vec<String> = log
        .iter()
        .filter_map(|e| match &e.event {
            Event::ToolResult { output, .. } => Some(output.to_string()),
            _ => None,
        })
        .collect();
    let errors: Vec<String> = log
        .iter()
        .filter_map(|e| match &e.event {
            Event::ToolError { message_text, .. } => Some(message_text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(results.len() + errors.len(), 2, "{results:?} {errors:?}");
    assert!(
        results[0].contains("Report submitted; it takes effect when this turn ends."),
        "{results:?}"
    );
    assert!(
        results[0].contains("you will receive a harness notice and must report again"),
        "{results:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("already accepted") && e.contains("do not call `report` again")),
        "{errors:?}"
    );

    let projection = h.engine.read_projection(h.root).await.unwrap();
    let state = team(&projection);
    assert_eq!(
        (
            state.archived[&handle].reason,
            state.archived[&handle].session
        ),
        (ArchiveReason::Reported, child)
    );
    assert!(
        state.inboxes["main"]
            .mail
            .iter()
            .any(|mail| mail.body.contains("first report"))
    );
    assert!(
        members(&projection)
            .iter()
            .any(|row| row.summary.contains("first report"))
    );
    let channels = &state.channels;
    assert!(channels.iter().any(|(id, c)| {
        id.starts_with("announce-")
            && c.kind == ChannelKind::Group
            && c.unit.as_deref() == Some("main")
            && c.members.contains("main")
    }));
    let dm = channels
        .iter()
        .find(|(_, c)| c.kind == ChannelKind::Dm && c.members.contains(&handle))
        .unwrap()
        .1;
    assert_eq!((dm.members.len(), &dm.unit), (2, &None));

    let next = h
        .provider
        .script(vec![batch(vec![report_call("report of episode 1")])]);
    h.mail(&handle, format!("continue: check the tests too {next}"))
        .await
        .unwrap();
    until_reports(&h, child, 2).await;
    let bodies: Vec<String> = reports(&h, child).await.into_iter().map(|r| r.1).collect();
    h.shutdown().await;
    assert_eq!(bodies, ["first report", "report of episode 1"]);
}

/// A final answer is delivered as a `done` report, and mail revives the
/// member for another; a final answer given while unread mail arrived during
/// the turn is not delivered until the member handled the mail.
/// (`final_answer_delivers_report_and_revives_while_unread_mail_blocks_until_handled`.)
#[tokio::test]
async fn final_answer_is_the_report_and_unread_mail_defers_it() {
    let mut h = Harness::new().await;
    let (child, handle) = h.spawn(vec![Round::text("answer of episode 0")]).await;
    until_reports(&h, child, 1).await;
    h.archived(&handle).await;
    let next = h.provider.script(vec![Round::text("answer of episode 1")]);
    h.mail(&handle, format!("follow-up {next}")).await.unwrap();
    until_reports(&h, child, 2).await;
    assert_eq!(
        reports(&h, child).await,
        [
            (ReportOutcome::Done, "answer of episode 0".to_owned()),
            (ReportOutcome::Done, "answer of episode 1".to_owned()),
        ]
    );

    let gate = Arc::new(Gate::default());
    let (late, late_h) = h
        .spawn(vec![Round::text("answer of round 0").gated(gate.clone())])
        .await;
    gate.arrived().await;
    let handled = h.provider.script(vec![Round::text("answer of round 1")]);
    h.mail(&late_h, format!("mail during the turn {handled}"))
        .await
        .unwrap();
    gate.release();
    until_reports(&h, late, 1).await;
    let bodies: Vec<String> = reports(&h, late).await.into_iter().map(|r| r.1).collect();
    h.shutdown().await;
    assert_eq!(bodies, ["answer of round 1"]);
}

/// An empty final answer, or one cut by the length limit, leaves the member
/// idle on the roster with nothing reported.
/// (`empty_or_length_cut_final_answer_leaves_member_idle_unreported`.)
#[tokio::test]
async fn empty_or_length_cut_final_answer_leaves_the_member_idle_unreported() {
    let mut h = Harness::new().await;
    for (round, finish) in [
        (Round::text(""), FinishReason::Stop),
        (Round::unfinished("the marker is in"), FinishReason::Length),
    ] {
        let (child, handle) = h.spawn(vec![round]).await;
        h.idle(child, &handle).await;
        let finishes: Vec<_> = h
            .engine
            .replay(child)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.event {
                Event::MessageFinished {
                    role: Role::Assistant,
                    finish,
                    ..
                } => Some(finish),
                _ => None,
            })
            .collect();
        assert_eq!(finishes, [finish]);
        assert!(
            team(&h.engine.read_projection(h.root).await.unwrap())
                .roster
                .contains_key(&handle)
        );
        assert!(reports(&h, child).await.is_empty());
    }
    h.shutdown().await;
}

/// The lead's `wait` returns when its target reports during the call, with
/// the report; a second `wait` on the same target returns at once with it as
/// already finished; an unknown target is refused.
/// (`wait_returns_on_member_report_any_mode_and_budget_kill`,
/// `wait_tracks_woken_after_report_and_already_finished_targets`,
/// `wait_distinguishes_stalled_user_stopped_nothing_to_wait_for_and_unknown_target`.)
#[tokio::test]
async fn wait_returns_the_report_then_already_finished_and_refuses_unknown_targets() {
    let mut h = Harness::new().await;
    let gate = Arc::new(Gate::default());
    let (_child, handle) = h
        .spawn(vec![Round::text("WAITED REPORT").gated(gate.clone())])
        .await;
    gate.arrived().await;
    let waiting = h
        .start_tool("wait", json!({"targets": [handle], "timeout_secs": 10}))
        .await;
    gate.release();
    waiting.await.unwrap().unwrap();
    let finished = last_tool(&h, "wait").await;
    let finished: Value = output(&finished).clone();
    assert_eq!(finished["metadata"]["woke_by"], "members", "{finished}");
    assert!(finished.to_string().contains("WAITED REPORT"), "{finished}");

    let again = h
        .tool("wait", json!({"targets": [handle], "timeout_secs": 10}))
        .await;
    let again = output(&again);
    assert_eq!(
        again["metadata"]["woke_by"], "nothing_to_wait_for",
        "{again}"
    );
    assert!(
        again["metadata"]["already_finished"]
            .to_string()
            .contains(&handle),
        "{again}"
    );

    let unknown = h
        .tool(
            "wait",
            json!({"targets": ["main/nobody"], "timeout_secs": 0}),
        )
        .await;
    h.shutdown().await;
    assert!(
        matches!(unknown, ToolPartState::Error { .. }),
        "{unknown:?}"
    );
}

/// A member whose turn ends without a result stalls the lead's `wait`.
/// (`wait_distinguishes_stalled_user_stopped_nothing_to_wait_for_and_unknown_target`, stalled part.)
#[tokio::test]
async fn wait_reports_a_member_that_stopped_without_a_result_as_stalled() {
    let mut h = Harness::new().await;
    let gate = Arc::new(Gate::default());
    let (_child, handle) = h.spawn(vec![Round::text("").gated(gate.clone())]).await;
    gate.arrived().await;
    let waiting = h
        .start_tool("wait", json!({"targets": [handle], "timeout_secs": 10}))
        .await;
    gate.release();
    waiting.await.unwrap().unwrap();
    let stalled = last_tool(&h, "wait").await;
    h.shutdown().await;
    assert_eq!(
        output(&stalled)["metadata"]["woke_by"],
        "stalled",
        "{stalled:?}"
    );
}

async fn last_tool(h: &Harness, name: &str) -> ToolPartState {
    h.engine
        .read_projection(h.root)
        .await
        .unwrap()
        .session
        .messages
        .iter()
        .rev()
        .flat_map(|m| m.parts.iter().rev())
        .find_map(|part| match part {
            PartProjection::Tool {
                name: tool, state, ..
            } if tool.as_str() == name => Some(state.clone()),
            _ => None,
        })
        .unwrap()
}
