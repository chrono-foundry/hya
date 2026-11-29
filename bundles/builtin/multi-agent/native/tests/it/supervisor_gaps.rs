//! Supervisor behaviour the deleted core tests pinned and no bundle test
//! covered after CHR-43, in the real app composition. Each test names the
//! deleted test it replaces.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use hya_multi_agent::model::{Fact, MemberRunStatus, ReportOutcome, SubagentReported};
use hya_proto::{FinishCause, FinishReason, PartProjection, Role, SessionId, ToolPartState};
use hya_provider::{ProviderCatalogSnapshot, ProviderRouter};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::support::lifecycle::{
    BOUND, Gate, Harness, Round, ScriptedProvider, isolated_config_in, output, request_for,
};
use crate::support::{active_members, facts, members, send, team};

/// `session`'s model requests that carry tools (turn rounds, not handoffs).
fn rounds(provider: &ScriptedProvider, session: SessionId) -> usize {
    provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.session == session && !request.completion.tools.is_empty())
        .count()
}

/// Handoff calls: the model requests without tools.
fn handoffs(provider: &ScriptedProvider) -> usize {
    provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.completion.tools.is_empty())
        .count()
}

/// Every `name` tool part of `session`, in order.
async fn tool_parts(h: &Harness, session: SessionId, name: &str) -> Vec<ToolPartState> {
    h.engine
        .read_projection(session)
        .await
        .unwrap()
        .session
        .messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .filter_map(|part| match part {
            PartProjection::Tool {
                name: tool, state, ..
            } if tool.as_str() == name => Some(state.clone()),
            _ => None,
        })
        .collect()
}

/// Start the lead's turn on `rounds` without waiting for it.
async fn lead_turn(
    h: &Harness,
    rounds: Vec<Round>,
) -> tokio::task::JoinHandle<Result<FinishReason, hya_engine::CoreError>> {
    let marker = h.provider.script(rounds);
    h.engine.admit_user_prompt(h.root, marker).await.unwrap();
    let (engine, agent, root) = (h.engine.clone(), h.agent.clone(), h.root);
    tokio::spawn(async move {
        engine
            .run_turn(root, &agent, CancellationToken::new())
            .await
    })
}

fn user_text_has(projection: &hya_proto::Projection, needle: &str) -> bool {
    projection.session.messages.iter().any(|m| {
        m.role == Role::User
            && m.parts.iter().any(
                |part| matches!(part, PartProjection::Text { text, .. } if text.contains(needle)),
            )
    })
}

/// Wait for the synthesis turn the spawn owes the lead to end.
async fn synthesized(h: &Harness) {
    h.until(h.root, |p| {
        user_text_has(p, "TEAM QUIESCED")
            && p.session
                .messages
                .last()
                .is_some_and(|m| m.role == Role::Assistant && m.finish.is_some())
    })
    .await;
}

/// A shutdown whose archive write is refused leaves the member exactly as it
/// was: live on the roster, unarchived, its row and claim kept for the next
/// start, and no handoff. The archive is one batch, so nothing of it lands.
/// (`resident_member_row_lifecycle_cancel_failed_turn_and_failed_shutdown_rollback`, part 3.)
#[tokio::test]
async fn a_refused_shutdown_archive_leaves_the_member_live() {
    let mut h = Harness::new().await;
    let (child, handle) = h
        .spawn(vec![Round::unfinished("idle before shutdown")])
        .await;
    h.idle(child, &handle).await;
    let rows = members(&h.engine.read_projection(h.root).await.unwrap());
    h.trigger("agent_archived").await;
    h.shutdown().await;

    let root = h.engine.read_projection(h.root).await.unwrap();
    let state = team(&root);
    assert!(state.roster.contains_key(&handle), "{state:?}");
    assert!(!state.archived.contains_key(&handle), "{state:?}");
    assert_eq!(members(&root), rows);
    assert!(active_members(h.engine.store()).await.contains(&child));
    let member = h.engine.read_projection(child).await.unwrap();
    assert!(
        team(&member).handoff.is_none(),
        "{:?}",
        team(&member).handoff
    );
}

/// The lead cannot revive a grandchild through `send`: the mail is refused
/// before any write, and the grandchild stays archived with its log as it was.
/// (`revive_rejects_non_parent_and_claim_conflict_leaves_child_unchanged`, part 1.)
#[tokio::test]
async fn a_send_from_a_non_parent_is_refused_without_reviving_or_writing() {
    // `hya-scout` reads with `hya/coding-extras` tools.
    let mut h = Harness::with_bundles(&["hya/coding-extras"]).await;
    let grandchild = h.provider.script(vec![Round::text("grandchild report")]);
    let (lead, lead_h) = h
        .spawn(vec![
            Round::tool(
                "task",
                json!({"description": "nested", "prompt": grandchild, "subagent_type": "hya-scout", "model": "fake"}),
            ),
            Round::unfinished("lead idle"),
        ])
        .await;
    let prefix = format!("{lead_h}/");
    h.until(h.root, |p| {
        team(p).archived.keys().any(|key| key.starts_with(&prefix))
    })
    .await;
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    let (worker_h, worker) = state
        .archived
        .iter()
        .find(|(key, _)| key.starts_with(&prefix))
        .map(|(key, entry)| (key.clone(), entry.session))
        .unwrap();
    h.idle(lead, &lead_h).await;
    let before = h.engine.replay(worker).await.unwrap();

    let refused = send(&h.engine, h.root, &worker_h, "SKIP_LEVEL_REVIVAL")
        .await
        .expect_err("the lead is not the grandchild's parent");

    let root_events = h.engine.replay(h.root).await.unwrap();
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    let after = h.engine.replay(worker).await.unwrap();
    h.shutdown().await;
    assert!(!refused.is_empty());
    assert!(state.archived.contains_key(&worker_h), "{state:?}");
    assert!(!state.roster.contains_key(&worker_h), "{state:?}");
    assert_eq!(after, before, "the refused revival wrote to the grandchild");
    assert!(
        !facts(&root_events)
            .iter()
            .any(|fact| matches!(fact, Fact::AgentRestarted(restart) if restart.child == worker))
    );
    assert!(!root_events.iter().any(|e| {
        serde_json::to_string(&e.event)
            .unwrap()
            .contains("SKIP_LEVEL_REVIVAL")
    }));
}

/// A zero-timeout `wait` returns the mail already in the lead's inbox, with
/// the members still working; a second one finds the mail taken and times
/// out empty. (`wait_mail_wake_channels_off_harness_mail_and_snapshot_timeout_zero`, part 1.)
#[tokio::test]
async fn a_zero_timeout_wait_returns_the_current_mail_snapshot() {
    let mut h = Harness::new().await;
    let member_gate = Arc::new(Gate::default());
    let (child, handle) = h
        .spawn(vec![
            Round::unfinished("working").gated(member_gate.clone()),
        ])
        .await;
    member_gate.arrived().await;
    let lead_gate = Arc::new(Gate::default());
    let lead = lead_turn(
        &h,
        vec![
            Round::tool("wait", json!({"timeout_secs": 0})).gated(lead_gate.clone()),
            Round::tool("wait", json!({"timeout_secs": 0})),
            Round::text("lead done"),
        ],
    )
    .await;
    lead_gate.arrived().await;
    send(&h.engine, child, "^parent", "SNAPSHOT_MAIL")
        .await
        .unwrap();
    lead_gate.release();
    lead.await.unwrap().unwrap();
    let waits = tool_parts(&h, h.root, "wait").await;
    member_gate.release();
    h.shutdown().await;

    assert_eq!(waits.len(), 2, "{waits:?}");
    let snapshot = output(&waits[0]);
    assert_eq!(snapshot["metadata"]["woke_by"], "mail", "{snapshot}");
    assert_eq!(
        snapshot["metadata"]["running"][0]["handle"],
        Value::String(handle)
    );
    assert!(
        snapshot["output"]
            .as_str()
            .unwrap()
            .contains("SNAPSHOT_MAIL"),
        "{snapshot}"
    );
    let empty = output(&waits[1]);
    assert_eq!(empty["metadata"]["woke_by"], "timeout", "{empty}");
    assert!(empty["metadata"].get("mail").is_none(), "{empty}");
}

/// A member whose turn fails ends its episode with a failed report to its
/// parent: archived, its row failed, and the parent's `wait` reports the
/// failure. (`resident_nested_spawn_completes_and_run_residents_rejects_failed_child`,
/// part 2, and `resident_member_row_lifecycle_cancel_failed_turn_and_failed_shutdown_rollback`, part 2.)
#[tokio::test]
async fn a_failed_member_turn_reports_failure_to_its_parent() {
    let mut h = Harness::new().await;
    let (child, handle) = h.spawn(vec![Round::fail("member provider down")]).await;
    h.archived(&handle).await;
    let waited = h
        .tool("wait", json!({"targets": [handle], "timeout_secs": 0}))
        .await;
    let root = h.engine.read_projection(h.root).await.unwrap();
    let events = h.engine.replay(h.root).await.unwrap();
    h.shutdown().await;

    let reports: Vec<SubagentReported> = facts(&events)
        .into_iter()
        .filter_map(|fact| match fact {
            Fact::SubagentReported(report) if report.child == child => Some(report),
            _ => None,
        })
        .collect();
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].outcome, ReportOutcome::Failed);
    assert!(
        reports[0].report.contains("member provider down"),
        "{}",
        reports[0].report
    );
    let row = members(&root)
        .into_iter()
        .find(|row| row.child == Some(child))
        .unwrap();
    assert_eq!(row.status, MemberRunStatus::Failed);
    let waited = output(&waited);
    assert_eq!(
        waited["metadata"]["already_finished"][0]["outcome"], "failed",
        "{waited}"
    );
}

/// A member's report that arrives while the lead's turn runs, and that the
/// turn does not read, owes the lead a wake: its next turn starts on the
/// report once the running one ends.
/// (`resident_wakes_for_one_turn_quiescence_synthesizes_and_report_notice_owes_wake`, part 3.)
#[tokio::test]
async fn a_report_during_the_leads_turn_wakes_the_lead_after_it() {
    let mut h = Harness::new().await;
    let member_gate = Arc::new(Gate::default());
    let (_child, handle) = h
        .spawn(vec![
            Round::text("WORKER_FAILED_NO_RESULT").gated(member_gate.clone()),
        ])
        .await;
    member_gate.arrived().await;
    let lead_gate = Arc::new(Gate::default());
    let lead = lead_turn(&h, vec![Round::text("lead busy").gated(lead_gate.clone())]).await;
    lead_gate.arrived().await;
    member_gate.release();
    h.archived(&handle).await;
    let mut requests = h.provider.requests.subscribe();
    lead_gate.release();
    lead.await.unwrap().unwrap();
    let woke = request_for(&mut requests, h.root).await;
    h.shutdown().await;
    let encoded = serde_json::to_string(&woke.messages.last().unwrap()).unwrap();
    assert!(
        encoded.contains("WORKER_FAILED_NO_RESULT"),
        "the lead's next turn is not on the report: {encoded}"
    );
}

/// The restart stop cancels a member's running tool with its turn: the tool
/// part ends unfinished, the member's turn closes with the shutdown cause,
/// and only the lead owes a restore (members recover through the supervisor).
/// (`stop_cancels_root_child_tools_and_shell_skipping_after_hooks`, part 1.)
#[tokio::test]
async fn the_restart_stop_cancels_a_members_running_tool() {
    let mut h = Harness::new().await;
    let (child, _handle) = h
        .spawn(vec![Round::tool(
            "bash",
            json!({"command": "sleep 30", "timeout": 60}),
        )])
        .await;
    h.until(child, |p| {
        p.session.messages.iter().flat_map(|m| &m.parts).any(|part| {
            matches!(part, PartProjection::Tool { name, state: ToolPartState::Running { .. }, .. } if name.as_str() == "bash")
        })
    })
    .await;
    let lead_gate = Arc::new(Gate::default());
    let lead = lead_turn(
        &h,
        vec![Round::text("lead").stream_gated(lead_gate.clone())],
    )
    .await;
    lead_gate.arrived().await;

    let report = h
        .engine
        .drain_turns(FinishCause::Shutdown, Duration::from_secs(5))
        .await;
    assert_eq!(lead.await.unwrap().unwrap(), FinishReason::Cancelled);
    let pending = h.engine.store().list_pending_resumes().await.unwrap();
    let member = h.engine.read_projection(child).await.unwrap();
    h.shutdown().await;

    let mut cancelled = report.cancelled.clone();
    cancelled.sort();
    let mut expected = vec![h.root, child];
    expected.sort();
    assert_eq!(cancelled, expected);
    assert!(report.stragglers.is_empty());
    let bash = member
        .session
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .find_map(|part| match part {
            PartProjection::Tool { name, state, .. } if name.as_str() == "bash" => {
                Some(state.clone())
            }
            _ => None,
        })
        .unwrap();
    assert!(
        matches!(bash, ToolPartState::Error { .. }),
        "the member's tool is not cancelled: {bash:?}"
    );
    let last = member
        .session
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .unwrap();
    assert_eq!(
        (last.finish, last.cause),
        (Some(FinishReason::Cancelled), Some(FinishCause::Shutdown))
    );
    assert_eq!(
        pending.iter().map(|row| row.session).collect::<Vec<_>>(),
        vec![h.root]
    );
}

/// Mail `body` from `child` to its parent and wait for the supervisor to
/// count it in the lead's published mail mark: a read taken before that
/// cannot acknowledge it.
async fn mail_counted(h: &Harness, child: SessionId, body: &str) {
    let mark = || {
        h.built
            .host_runtime()
            .bundle_storage()
            .get_transient_state("hya/multi-agent", h.root, "mail_mark")
            .unwrap()
            .and_then(|mark| mark.as_u64())
    };
    let before = mark();
    send(&h.engine, child, "^parent", body).await.unwrap();
    tokio::time::timeout(BOUND, async {
        while mark() <= before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the supervisor never counted the mail");
}

/// Mail the lead read in its turn (through `wait` or a channel read) owes no
/// synthesis once the team rests; mail that arrived after the read does.
/// (`consumed_results_suppress_redundant_synthesis_while_unseen_mail_wakes`.)
#[tokio::test]
async fn mail_the_lead_read_in_turn_owes_no_synthesis_while_later_mail_does() {
    for case in ["wait", "channel", "late"] {
        let mut h = Harness::new().await;
        let (child, handle) = h.spawn(vec![Round::unfinished("scout idle")]).await;
        h.idle(child, &handle).await;
        synthesized(&h).await;
        let dm = team(&h.engine.read_projection(h.root).await.unwrap())
            .dm_between("main", &handle)
            .unwrap()
            .to_owned();
        let read = match case {
            "channel" => Round::tool("read", json!({"path": format!("channel://{dm}")})),
            _ => Round::tool("wait", json!({"timeout_secs": 0})),
        };
        let gates = [Arc::new(Gate::default()), Arc::new(Gate::default())];
        let lead = lead_turn(
            &h,
            vec![
                read.gated(gates[0].clone()),
                Round::text("lead read it").gated(gates[1].clone()),
            ],
        )
        .await;
        gates[0].arrived().await;
        mail_counted(&h, child, "FINDINGS_READY").await;
        gates[0].release();
        gates[1].arrived().await;
        if case == "late" {
            mail_counted(&h, child, "LATE_FINDINGS").await;
        }
        let before = rounds(&h.provider, h.root);
        let mut requests = h.provider.requests.subscribe();
        gates[1].release();
        lead.await.unwrap().unwrap();
        let next = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                let request = requests.recv().await.unwrap();
                if request.session == h.root && !request.completion.tools.is_empty() {
                    return request.completion;
                }
            }
        })
        .await;
        let after = rounds(&h.provider, h.root);
        h.shutdown().await;
        if case == "late" {
            let next = next.expect("the late mail did not wake the lead");
            let encoded = serde_json::to_string(&next.messages).unwrap();
            assert!(encoded.contains("LATE_FINDINGS"), "{case}: {encoded}");
        } else {
            assert!(
                next.is_err(),
                "{case}: the read mail woke the lead again: {:?}",
                next.map(|next| serde_json::to_string(
                    &next.messages[next.messages.len().saturating_sub(3)..]
                )
                .unwrap())
            );
            assert_eq!(after, before, "{case}");
        }
    }
}

/// After the message budget kills a team, `wait` on the killed member reports
/// the kill, and a new spawn on the same root starts a fresh team that runs.
/// (`wait_after_revived_kill_and_spawn_after_empty_team_kill_reset_state`.)
#[tokio::test]
async fn a_killed_team_reports_the_kill_and_a_new_spawn_starts_fresh() {
    let test = "a_killed_team_reports_the_kill_and_a_new_spawn_starts_fresh";
    if isolated_config_in(
        "supervisor_gaps",
        test,
        &[("HYA_SUBAGENT_MESSAGE_BUDGET", "3")],
    ) {
        return;
    }
    let mut h = Harness::new().await;
    let (a, a_h) = h.spawn(vec![Round::unfinished("a idle")]).await;
    h.idle(a, &a_h).await;
    for i in 0..4 {
        let (from, to) = if i % 2 == 0 {
            (h.root, a_h.as_str())
        } else {
            (a, "main")
        };
        let _ = send(&h.engine, from, to, &format!("ping {i}")).await;
    }
    h.archived(&a_h).await;
    let waited = h
        .tool("wait", json!({"targets": [a_h], "timeout_secs": 0}))
        .await;
    let waited = output(&waited).clone();

    let (b, b_h) = h.spawn(vec![Round::unfinished("B_AFTER_KILL")]).await;
    h.idle(b, &b_h).await;
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    h.shutdown().await;
    let finished = &waited["metadata"]["already_finished"][0];
    assert_eq!(finished["outcome"], "failed", "{waited}");
    assert!(
        waited["output"]
            .as_str()
            .unwrap()
            .contains("per-team message budget exceeded"),
        "{waited}"
    );
    assert_eq!(state.roster[&b_h].session, b);
    assert!(state.archived.contains_key(&a_h));
}

/// The handoff's model call goes through the provider published last, not
/// the one the member's turn streamed from.
/// (`handoff_uses_provider_published_after_the_first_handoff`.)
#[tokio::test]
async fn the_handoff_model_call_uses_the_last_published_provider() {
    let mut h = Harness::new().await;
    let (_a, a_h) = h.spawn(vec![Round::text("A_REPORT")]).await;
    h.archived(&a_h).await;
    let original = handoffs(&h.provider);
    assert_eq!(original, 1);
    let gate = Arc::new(Gate::default());
    let (b, b_h) = h
        .spawn(vec![Round::text("B_REPORT").gated(gate.clone())])
        .await;
    gate.arrived().await;

    let replacement = Arc::new(ScriptedProvider::default());
    h.engine.publish_provider_catalog(
        Arc::new(ProviderRouter::new().with(replacement.clone())),
        Arc::new(ProviderCatalogSnapshot::build(Vec::new(), Vec::new(), None)),
    );
    gate.release();
    h.archived(&b_h).await;
    let state = team(&h.engine.read_projection(b).await.unwrap());
    let after = handoffs(&h.provider);
    h.shutdown().await;
    assert_eq!(handoffs(&replacement), 1);
    assert_eq!(
        after, original,
        "the first provider wrote the second handoff"
    );
    assert!(state.handoff.is_some());
}

/// A member's turns run in the session's recorded working directory, not
/// the host's default agent's.
/// (`recovered_resident_resolution_and_workdir_invariants`, workdir part; a
/// recovered member's turn takes the same host path.)
#[tokio::test]
async fn member_turns_run_in_the_recorded_session_workdir() {
    let mut h = Harness::new().await;
    let workdir = std::env::temp_dir().join(format!("hya-gap-workdir-{}", SessionId::new()));
    std::fs::create_dir(&workdir).unwrap();
    h.root = h
        .engine
        .create(hya_engine::CreateSession {
            parent: None,
            agent: h.agent.name.clone(),
            model: h.agent.model.clone(),
            workdir: workdir.to_string_lossy().into_owned(),
            project: None,
            kind: hya_proto::SessionKind::Project,
        })
        .await
        .unwrap();
    let (child, handle) = h.spawn(vec![Round::unfinished("member idle")]).await;
    h.idle(child, &handle).await;
    let system = h
        .provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .find(|request| request.session == child)
        .unwrap()
        .completion
        .system
        .clone()
        .unwrap_or_default();
    h.shutdown().await;
    std::fs::remove_dir_all(&workdir).unwrap();
    assert!(
        system.contains(&format!("<cwd>\n{}\n</cwd>", workdir.display())),
        "{system}"
    );
    assert!(
        !system.contains(&format!("<cwd>\n{}\n</cwd>", h.dir.display())),
        "{system}"
    );
}

/// A lead wake that reaches the host after the restart stop began never
/// streams: its admitted wake prompt is answered as cancelled by the
/// shutdown, which owes the root a restore.
/// (`root_mail_and_synthesis_wakes_stopped_during_binding_own_prompt`, mail case.)
#[tokio::test]
async fn a_lead_wake_refused_by_the_restart_stop_is_answered_and_owes_a_restore() {
    let mut h = Harness::new().await;
    let (child, handle) = h.spawn(vec![Round::unfinished("member idle")]).await;
    h.idle(child, &handle).await;
    synthesized(&h).await;
    let report = h
        .engine
        .drain_turns(FinishCause::Shutdown, Duration::from_secs(5))
        .await;
    assert!(report.stragglers.is_empty());
    let streamed = rounds(&h.provider, h.root);
    send(&h.engine, child, "main", "WAKE_DURING_STOP")
        .await
        .unwrap();
    h.until(h.root, |p| {
        user_text_has(p, "WAKE_DURING_STOP")
            && p.session.messages.last().is_some_and(|m| {
                m.role == Role::Assistant
                    && m.finish == Some(FinishReason::Cancelled)
                    && m.cause == Some(FinishCause::Shutdown)
            })
    })
    .await;
    let pending = h.engine.store().list_pending_resumes().await.unwrap();
    let after = rounds(&h.provider, h.root);
    h.shutdown().await;
    assert_eq!(
        pending.iter().map(|row| row.session).collect::<Vec<_>>(),
        vec![h.root]
    );
    assert_eq!(after, streamed, "the refused wake streamed");
}
