//! How the end of a lead's or member's turn reaches the team: a user stop
//! holds members without telling them the lead failed, a lead failure tells
//! them to wrap up, and archiving a busy member cancels its turn.
//!
//! Moved from `crates/hya-engine/tests/it/turn_end_and_recovery.rs`, where the
//! members were registered on the core supervisor and the lead's turns ran on
//! a script keyed by session; here members come from `task` and stops go
//! through `SessionEngine::stop_user_turn` (the `turn.stop` point).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use hya_engine::ApiMethod;
use hya_multi_agent::model::ArchiveReason;
use hya_proto::{Event, FinishCause, FinishReason, Role, SessionId};
use hya_runtime_abi::TurnStart;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::support::lifecycle::{BOUND, Gate, Harness, Round, output};
use crate::support::{active_members, api, delivered, team};

fn requests(h: &Harness, session: SessionId) -> usize {
    h.provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.session == session && !request.completion.tools.is_empty())
        .count()
}

/// Wait for `session`'s `n`th model request, then for it to rest: a stopped
/// member already rests on its cancelled message before it wakes.
async fn rests_after(h: &Harness, session: SessionId, handle: &str, n: usize) {
    tokio::time::timeout(crate::support::lifecycle::BOUND, async {
        while requests(h, session) < n {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the member never woke");
    h.idle(session, handle).await;
}

async fn finishes(h: &Harness, session: SessionId) -> Vec<(FinishReason, Option<FinishCause>)> {
    h.engine
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.event {
            Event::MessageFinished {
                role: Role::Assistant,
                finish,
                cause,
                ..
            } => Some((finish, cause)),
            _ => None,
        })
        .collect()
}

async fn leader_failed_mail(h: &Harness, handle: &str) -> Vec<String> {
    delivered(&h.engine.replay(h.root).await.unwrap(), handle)
        .into_iter()
        .filter(|mail| mail.body.contains("LEADER FAILED"))
        .map(|mail| mail.body)
        .collect()
}

/// A member whose turn streams until it is cancelled.
async fn hanging(h: &Harness, after: Vec<Round>) -> (SessionId, String) {
    let gate = Arc::new(Gate::default());
    let mut rounds = vec![Round::text("hang").stream_gated(gate.clone())];
    rounds.extend(after);
    let member = h.spawn(rounds).await;
    gate.arrived().await;
    member
}

/// A user stop of the lead's turn records `user_cancel` and mails no
/// leader-failed notice; a provider failure of the lead's turn mails one to
/// every live member, keeps the lead on its roster, and the lead resumes on
/// the next prompt. (`user_cancel_does_not_broadcast_while_lead_failure_broadcasts_wrap_up`,
/// parts 1 and 2.)
#[tokio::test]
async fn user_stop_sends_no_leader_failed_mail_while_a_lead_failure_does() {
    let mut h = Harness::new().await;
    let (scout, scout_h) = h.spawn(vec![Round::unfinished("scout idle")]).await;
    h.idle(scout, &scout_h).await;
    let gate = Arc::new(Gate::default());
    let lead = h
        .provider
        .script(vec![Round::text("lead").stream_gated(gate.clone())]);
    h.engine.admit_user_prompt(h.root, lead).await.unwrap();
    let running = {
        let (engine, agent, root) = (h.engine.clone(), h.agent.clone(), h.root);
        tokio::spawn(async move {
            engine
                .run_turn(root, &agent, CancellationToken::new())
                .await
        })
    };
    gate.arrived().await;
    assert!(h.engine.stop_user_turn(h.root).await);
    assert_eq!(running.await.unwrap().unwrap(), FinishReason::Cancelled);
    assert_eq!(
        finishes(&h, h.root).await.last().copied(),
        Some((FinishReason::Cancelled, Some(FinishCause::UserCancel)))
    );
    assert!(leader_failed_mail(&h, &scout_h).await.is_empty());
    assert!(!h.engine.cancel_turn(h.root, FinishCause::UserCancel));

    let failing = h.provider.script(vec![Round::fail("lead provider down")]);
    h.engine.admit_user_prompt(h.root, failing).await.unwrap();
    assert!(
        h.engine
            .run_turn(h.root, &h.agent, CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(
        finishes(&h, h.root).await.last().copied(),
        Some((FinishReason::Error, Some(FinishCause::ProviderError)))
    );
    let mut events = h.engine.bus().subscribe();
    tokio::time::timeout(BOUND, async {
        while leader_failed_mail(&h, &scout_h).await.is_empty() {
            events.recv().await.unwrap();
        }
    })
    .await
    .expect("the lead failure was never mailed to its member");
    assert!(
        team(&h.engine.read_projection(h.root).await.unwrap())
            .roster
            .contains_key("main")
    );
    let resume = h.provider.script(vec![Round::text("resumed")]);
    h.engine.admit_user_prompt(h.root, resume).await.unwrap();
    let resumed = h
        .engine
        .run_turn(h.root, &h.agent, CancellationToken::new())
        .await
        .unwrap();
    h.shutdown().await;
    assert_eq!(resumed, FinishReason::Stop);
}

/// Archiving a busy member, by the lead's `archive` or the user's
/// `/archive` on the member, cancels its turn with cause `archived`, closes
/// it, archives it as archived by the parent and releases its claim; the
/// user's `/archive` on the lead is refused.
/// (`archive_member_and_user_archive_cancel_busy_turn_with_cause_archived`.)
#[tokio::test]
async fn archiving_a_busy_member_cancels_its_turn_with_cause_archived() {
    for via_user_api in [false, true] {
        let mut h = Harness::new().await;
        let (worker, handle) = hanging(&h, Vec::new()).await;
        if via_user_api {
            let (status, refused) = api(
                &h.engine,
                "hya/multi-agent",
                ApiMethod::Post,
                h.root,
                "/archive",
                json!({}),
            )
            .await;
            assert_ne!(status, 200, "{refused}");
            assert!(refused.to_string().contains("not a subagent"), "{refused}");
            let (status, receipt) = api(
                &h.engine,
                "hya/multi-agent",
                ApiMethod::Post,
                worker,
                "/archive",
                json!({}),
            )
            .await;
            assert_eq!(status, 200, "{receipt}");
            assert_eq!(
                (
                    receipt["handle"].as_str(),
                    receipt["cancelledTurn"].as_bool()
                ),
                (Some(handle.as_str()), Some(true))
            );
        } else {
            output(
                &h.tool(
                    "archive",
                    json!({"target": handle, "reason": "no longer needed"}),
                )
                .await,
            );
        }
        h.archived(&handle).await;
        h.until(worker, |p| {
            p.session.messages.iter().all(|m| m.finish.is_some())
        })
        .await;
        let state = team(&h.engine.read_projection(h.root).await.unwrap());
        let closed = finishes(&h, worker).await;
        let active = active_members(h.engine.store()).await;
        h.shutdown().await;
        assert_eq!(
            closed,
            [(FinishReason::Cancelled, Some(FinishCause::Archived))]
        );
        assert!(!state.roster.contains_key(&handle));
        assert_eq!(
            state.archived[&handle].reason,
            ArchiveReason::ArchivedByParent
        );
        assert!(!active.contains(&worker), "{active:?}");
    }
}

/// A user stop of the lead cancels every member's turn with `user_cancel`
/// and holds them: the lead's mail to them is refused and nothing restarts
/// them until the user prompts the lead again. A user stop of one member
/// leaves its sibling running, and the user's `/steer` resumes it.
/// (`interrupting_lead_or_subagent_stops_until_user_acts_and_idle_stops_nothing`.)
#[tokio::test]
async fn user_stop_holds_members_until_the_user_acts() {
    let mut h = Harness::new().await;
    let (first, first_h) = hanging(&h, vec![Round::unfinished("first resumed")]).await;
    let (second, second_h) = hanging(&h, vec![Round::unfinished("second resumed")]).await;
    assert!(h.engine.stop_user_turn(h.root).await);
    for member in [first, second] {
        h.until(member, |p| {
            p.session.messages.iter().all(|m| m.finish.is_some())
        })
        .await;
        assert_eq!(
            finishes(&h, member).await,
            [(FinishReason::Cancelled, Some(FinishCause::UserCancel))]
        );
    }
    assert_eq!((requests(&h, first), requests(&h, second)), (1, 1));
    let refused = h
        .mail(&first_h, "resume".into())
        .await
        .expect_err("mail to a user-stopped member must be refused");
    assert!(refused.contains("the user stopped"), "{refused}");

    let prompt = h.provider.script(vec![Round::text("lead back")]);
    h.engine.admit_user_prompt(h.root, prompt).await.unwrap();
    h.engine
        .run_turn(h.root, &h.agent, CancellationToken::new())
        .await
        .unwrap();
    rests_after(&h, first, &first_h, 2).await;
    rests_after(&h, second, &second_h, 2).await;
    assert_eq!((requests(&h, first), requests(&h, second)), (2, 2));
    h.shutdown().await;

    // One member stopped: its sibling keeps running; `/steer` resumes it.
    let mut h = Harness::new().await;
    let (first, first_h) = hanging(&h, vec![Round::unfinished("first steered")]).await;
    let (second, _) = hanging(&h, Vec::new()).await;
    assert!(h.engine.stop_user_turn(first).await);
    h.until(first, |p| {
        p.session.messages.iter().all(|m| m.finish.is_some())
    })
    .await;
    assert!(h.engine.turn_active(second));
    assert!(h.mail(&first_h, "go".into()).await.is_err());
    let (status, body) = api(
        &h.engine,
        "hya/multi-agent",
        ApiMethod::Post,
        first,
        "/steer",
        json!({"text": "carry on"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    rests_after(&h, first, &first_h, 2).await;
    assert_eq!(requests(&h, first), 2);
    assert!(h.engine.cancel_turn(second, FinishCause::UserCancel));
    h.shutdown().await;
}

/// Shutdown closes the lead's turn (blocked in `wait`) and every member's
/// streaming turn with cause `shutdown`, leaves no tool part open, archives
/// the members with reason `shutdown` and keeps the lead on its roster.
/// (`drain_closes_every_session_turn_with_cause_and_archives_members`.)
#[tokio::test]
async fn shutdown_closes_every_turn_with_cause_shutdown_and_archives_members() {
    let mut h = Harness::new().await;
    let gates = [Arc::new(Gate::default()), Arc::new(Gate::default())];
    let a = h
        .provider
        .script(vec![Round::text("a").stream_gated(gates[0].clone())]);
    let b = h
        .provider
        .script(vec![Round::text("b").stream_gated(gates[1].clone())]);
    let lead = h.provider.script(vec![
        Round::tool(
            "task",
            json!({"tasks": [
                {"description": "a", "prompt": a, "model": "fake"},
                {"description": "b", "prompt": b, "model": "fake"},
            ]}),
        ),
        Round::tool("wait", json!({"timeout_secs": 600})),
    ]);
    h.engine.admit_user_prompt(h.root, lead).await.unwrap();
    let running = {
        let (engine, agent, root) = (h.engine.clone(), h.agent.clone(), h.root);
        tokio::spawn(async move {
            engine
                .run_turn(root, &agent, CancellationToken::new())
                .await
        })
    };
    for gate in &gates {
        gate.arrived().await;
    }
    h.until(h.root, |p| {
        p.session.messages.iter().flat_map(|m| &m.parts).any(|part| {
            matches!(part, hya_proto::PartProjection::Tool { name, state: hya_proto::ToolPartState::Running { .. }, .. } if name.as_str() == "wait")
        })
    })
    .await;
    let workers: Vec<SessionId> =
        crate::support::members(&h.engine.read_projection(h.root).await.unwrap())
            .into_iter()
            .map(|row| row.child.unwrap())
            .collect();
    h.shutdown().await;
    assert_eq!(running.await.unwrap().unwrap(), FinishReason::Cancelled);
    for session in std::iter::once(h.root).chain(workers.iter().copied()) {
        assert_eq!(
            finishes(&h, session).await.last().copied(),
            Some((FinishReason::Cancelled, Some(FinishCause::Shutdown))),
            "{session}"
        );
        assert!(!h.engine.turn_active(session));
        let projection = h.engine.read_projection(session).await.unwrap();
        assert!(
            projection
                .session
                .messages
                .iter()
                .flat_map(|m| &m.parts)
                .all(|part| {
                    !matches!(
                        part,
                        hya_proto::PartProjection::Tool {
                            state: hya_proto::ToolPartState::Running { .. }
                                | hya_proto::ToolPartState::Pending { .. },
                            ..
                        }
                    )
                })
        );
    }
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    assert!(state.roster.contains_key("main"));
    for worker in &workers {
        let (_, archived) = state
            .archived
            .iter()
            .find(|(_, entry)| entry.session == *worker)
            .expect("every member is archived at shutdown");
        assert_eq!(archived.reason, ArchiveReason::Shutdown);
    }
}

/// Roles of `session`'s finished messages in order, without the tool-call
/// rounds that continue an assistant turn.
async fn roles(h: &Harness, session: SessionId) -> Vec<Role> {
    h.engine
        .read_projection(session)
        .await
        .unwrap()
        .session
        .messages
        .iter()
        .filter(|m| {
            m.finish
                .is_some_and(|finish| finish != FinishReason::ToolCalls)
        })
        .map(|m| m.role)
        .collect()
}

/// A user prompt admitted while the lead's last member goes idle is answered
/// once. The member's idle quiesces the team, and the lead's synthesis wake
/// takes the lead's turn whenever it is free. The prompt is admitted under
/// its own turn's claim, so the wake waits for that turn instead of
/// answering the prompt and leaving that turn a second round on the same
/// history.
#[tokio::test]
async fn a_prompt_admitted_as_the_team_quiesces_is_answered_once() {
    let mut h = Harness::new().await;
    let gate = Arc::new(Gate::default());
    let (member, handle) = h
        .spawn(vec![Round::unfinished("member idle").gated(gate.clone())])
        .await;
    gate.arrived().await;
    let prompt = h.provider.script(vec![
        Round::text("user answer"),
        Round::text("synthesis answer"),
    ]);
    let cancel = CancellationToken::new();
    let admitted = h
        .engine
        .admit_turn(h.root, TurnStart::Always, &cancel, async {
            h.engine.admit_user_prompt(h.root, prompt).await.map(Some)
        })
        .await
        .unwrap()
        .unwrap();
    // The member goes idle inside the gap between the prompt's admission and
    // its turn, and the gap lasts until the lead's turn is taken.
    gate.release();
    h.idle(member, &handle).await;
    tokio::time::timeout(BOUND, async {
        while !h.engine.turn_active(h.root) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nothing took the lead's turn");
    let finish = h
        .engine
        .run_admitted_turn(admitted, &h.agent, cancel, &[], None, None)
        .await
        .unwrap();
    assert_eq!(finish, FinishReason::Stop);
    // A synthesis may follow the prompt's turn; its prompt still precedes
    // its answer.
    let roles = roles(&h, h.root).await;
    h.shutdown().await;
    assert!(
        roles
            .windows(2)
            .all(|pair| pair != [Role::Assistant, Role::Assistant]),
        "an assistant reply followed another on the same history: {roles:?}"
    );
}
