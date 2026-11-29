//! Resident composition, sidecar lifecycle, crash recovery, and capacity
//! invariants of `hya/multi-agent` in the real app composition.
//!
//! Moved from `crates/hya-app/tests/it/resident_lifecycle.rs`. Sidecar loss
//! is driven by killing the real activation process (`SidecarControl`). A
//! loss placed at a point inside the host that a process kill cannot reach is
//! tested on the in-memory host (`hya-multi-agent-core` `sidecar_tests`); the
//! header of `main.rs` maps every moved test.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use hya_multi_agent::model::{
    AgentRegistered, ArchiveReason, Fact, MemberRunStatus, ReportOutcome, SubagentReported,
};
use hya_proto::{Event, FinishReason, Role, ToolPartState};
use serde_json::json;

use crate::support::lifecycle::{BOUND, Gate, Harness, Round, output, request_for};
use crate::support::{self, active_members, facts, members, team};

#[tokio::test]
async fn sidecar_loss_flushes_stream_and_reports_failure_to_parent() {
    let test = "sidecar_loss_flushes_stream_and_reports_failure_to_parent";
    if support::lifecycle::isolated_sidecar_config(test) {
        return;
    }
    support::lifecycle::install_sidecar_bundle().await;
    let mut control = support::lifecycle::SidecarControl::new().await;
    let mut h = Harness::new().await;
    let gate = Arc::new(Gate::default());
    let mut live = h.engine.bus().subscribe();
    let (child, handle) = h
        .spawn_agent(
            "m4-sidecar-worker",
            vec![Round::text("SIDECAR_LOSS_TEXT").stream_gated(gate.clone())],
        )
        .await;
    control.started().await;
    gate.arrived().await;
    control.die().await;
    h.until(child, |p| {
        p.session.messages.iter().any(|m| {
            m.finish == Some(FinishReason::Cancelled)
                && m.parts.iter().any(|part| {
                    matches!(part, hya_proto::PartProjection::Text { text, .. } if text == "SIDECAR_LOSS_TEXT")
                })
        })
    })
    .await;
    let waited = h
        .tool("wait", json!({"targets": [handle], "timeout_secs": 1}))
        .await;
    let root = h.engine.read_projection(h.root).await.unwrap();
    let replay = h.engine.replay(child).await.unwrap();
    let mut streamed = String::new();
    while let Ok(event) = live.try_recv() {
        if let Event::TextDelta { session, delta, .. } = event.event
            && session == child
            && delta == "SIDECAR_LOSS_TEXT"
        {
            streamed.push_str(&delta);
        }
    }
    control.shutdown().await;
    drop(control);
    h.shutdown().await;

    assert_eq!(streamed, "SIDECAR_LOSS_TEXT");
    assert_eq!(
        replay
            .iter()
            .filter_map(|e| match &e.event {
                Event::TextReplace { text, .. } if text == "SIDECAR_LOSS_TEXT" =>
                    Some(text.as_str()),
                _ => None,
            })
            .collect::<String>(),
        streamed
    );
    let root_team = team(&root);
    let root_members = members(&root);
    assert_eq!(root_team.archived.len(), 1, "{root_members:?}");
    assert!(
        root_members
            .iter()
            .any(|m| m.status == MemberRunStatus::Failed)
    );
    assert!(output(&waited).to_string().contains("sidecar"));
}

#[tokio::test]
async fn sidecar_start_failure_reports_failure_to_parent() {
    let test = "sidecar_start_failure_reports_failure_to_parent";
    if support::lifecycle::isolated_sidecar_config(test) {
        return;
    }
    support::lifecycle::install_sidecar_bundle().await;
    let path = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap())
        .join("m4-sidecar-control.json");
    std::fs::write(path, json!({"refuse_start": true}).to_string()).unwrap();
    let mut h = Harness::new().await;
    let (child, handle) = h
        .spawn_agent("m4-sidecar-worker", vec![Round::text("must not execute")])
        .await;
    h.archived(&handle).await;
    let root = h.engine.read_projection(h.root).await.unwrap();
    let events = h.engine.replay(h.root).await.unwrap();
    let child_proj = h.engine.read_projection(child).await.unwrap();
    h.shutdown().await;
    assert_eq!(
        team(&root).archived[&handle].reason,
        ArchiveReason::Reported
    );
    assert!(
        child_proj.session.messages.is_empty(),
        "failing sidecar start must leave child history empty: {:?}",
        child_proj.session.messages
    );
    assert!(
        !facts(&events).iter().any(|fact| matches!(
            fact,
            Fact::MemberStatusChanged(changed) if changed.status == MemberRunStatus::Running
        )),
        "failing sidecar start must never commit Running status"
    );
    assert!(
        facts(&events).iter().any(|fact| matches!(
            fact,
            Fact::SubagentReported(SubagentReported {
                child: reported,
                outcome: ReportOutcome::Failed,
                ..
            }) if *reported == child
        )),
        "sidecar startup failed without a parent report"
    );
}

fn reported(events: &[hya_proto::Envelope], child: hya_proto::SessionId) -> Vec<SubagentReported> {
    facts(events)
        .into_iter()
        .filter_map(|fact| match fact {
            Fact::SubagentReported(report) if report.child == child => Some(report),
            _ => None,
        })
        .collect()
}

/// An idle member whose sidecar dies keeps its claim and reports nothing; the
/// next wake starts a fresh sidecar under the same claim epoch.
#[tokio::test]
async fn idle_sidecar_loss_drops_handle_and_next_wake_starts_fresh() {
    let test = "idle_sidecar_loss_drops_handle_and_next_wake_starts_fresh";
    if support::lifecycle::isolated_sidecar_config(test) {
        return;
    }
    support::lifecycle::install_sidecar_bundle().await;
    let mut control = support::lifecycle::SidecarControl::new().await;
    let mut h = Harness::new().await;
    let (child, handle) = h
        .spawn_agent(
            "m4-sidecar-worker",
            vec![Round::unfinished("first activation")],
        )
        .await;
    control.started().await;
    h.idle(child, &handle).await;
    let epoch = h.claim_epoch(child).await;
    control.die().await;

    let marker = h
        .provider
        .script(vec![Round::unfinished("fresh sidecar activation")]);
    h.mail(&handle, marker).await.unwrap();
    control.started().await;
    h.until(child, |p| {
        p.session.messages.iter().any(|m| {
            m.parts.iter().any(|part| {
                matches!(part, hya_proto::PartProjection::Text { text, .. } if text == "fresh sidecar activation")
            })
        })
    })
    .await;
    h.idle(child, &handle).await;
    let events = h.engine.replay(h.root).await.unwrap();
    let active = active_members(h.engine.store()).await;
    let after = h.claim_epoch(child).await;
    h.shutdown().await;
    control.stopped().await;

    assert!(reported(&events, child).is_empty());
    assert!(active.contains(&child), "{active:?}");
    assert_eq!(after, epoch);
}

/// A running member whose sidecar dies flushes its streamed text, is archived
/// with its claim released (epoch unchanged), and reports one failure.
#[tokio::test]
async fn running_sidecar_loss_removes_episode_before_archive_publication() {
    let test = "running_sidecar_loss_removes_episode_before_archive_publication";
    if support::lifecycle::isolated_sidecar_config(test) {
        return;
    }
    support::lifecycle::install_sidecar_bundle().await;
    let mut control = support::lifecycle::SidecarControl::new().await;
    let mut h = Harness::new().await;
    let gate = Arc::new(Gate::default());
    let (child, handle) = h
        .spawn_agent(
            "m4-sidecar-worker",
            vec![Round::text("flush before failure").stream_gated(gate.clone())],
        )
        .await;
    control.started().await;
    gate.arrived().await;
    let epoch = h.claim_epoch(child).await;
    control.die().await;
    h.archived(&handle).await;
    // The claim is released right after the archive commits (the store has
    // no archive-and-release write), before the episode ends.
    let active = tokio::time::timeout(BOUND, async {
        loop {
            let active = active_members(h.engine.store()).await;
            if !active.contains(&child) {
                break active;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the archived member's claim was never released");
    let after = h.claim_epoch(child).await;
    let root = h.engine.replay(h.root).await.unwrap();
    let events = h.engine.replay(child).await.unwrap();
    h.shutdown().await;

    assert!(!active.contains(&child), "{active:?}");
    assert_eq!(after, epoch);
    let reports = reported(&root, child);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].outcome, ReportOutcome::Failed);
    assert_eq!(reports[0].report, "activation sidecar lost");
    assert!(events.iter().any(|e| matches!(
        &e.event,
        Event::TextReplace { text, .. } if text == "flush before failure"
    )));
}

#[tokio::test]
async fn sidecar_failed_episode_revives_with_new_mail_and_preserved_tools() {
    let test = "sidecar_failed_episode_revives_with_new_mail_and_preserved_tools";
    if support::lifecycle::isolated_sidecar_config(test) {
        return;
    }
    support::lifecycle::install_sidecar_bundle().await;
    let mut control = support::lifecycle::SidecarControl::new().await;
    let mut h = Harness::new().await;
    let (child, handle) = h
        .spawn_agent("m4-sidecar-worker", vec![Round::unfinished("initial")])
        .await;
    control.started().await;
    h.idle(child, &handle).await;
    let first_tools = h
        .provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.session == child)
        .map(|r| r.completion.tools.clone())
        .expect("sidecar spawn never reached the provider");
    assert!(
        first_tools.iter().any(|tool| tool.name.as_str() == "echo"),
        "spawn did not expose its sidecar tool: {first_tools:?}"
    );

    let completed = h
        .provider
        .script(vec![Round::unfinished("completed mail work")]);
    h.mail(&handle, format!("COMPLETED_BEFORE_LOSS {completed}"))
        .await
        .unwrap();
    h.until(child, |p| {
        p.session.messages.iter().any(|m| {
            m.parts.iter().any(|part| {
                matches!(part, hya_proto::PartProjection::Text { text, .. } if text == "completed mail work")
            })
        })
    })
    .await;
    h.idle(child, &handle).await;
    assert_eq!(
        team(&h.engine.read_projection(h.root).await.unwrap()).cursor(&handle),
        2
    );

    let gate = Arc::new(Gate::default());
    let handled = h.provider.script(vec![
        Round::text("interrupted state").stream_gated(gate.clone()),
    ]);
    h.mail(&handle, format!("INTERRUPTED_BEFORE_LOSS {handled}"))
        .await
        .unwrap();
    gate.arrived().await;
    h.mail(&handle, "UNREAD_BEFORE_LOSS".into()).await.unwrap();
    control.die().await;
    h.archived(&handle).await;

    let doc = team(&h.engine.read_projection(child).await.unwrap())
        .handoff
        .unwrap()
        .doc;
    assert!(doc.contains("UNREAD_BEFORE_LOSS"));
    assert!(doc.contains("INTERRUPTED_BEFORE_LOSS"));
    assert!(!doc.contains("COMPLETED_BEFORE_LOSS"));

    let next = h.provider.script(vec![
        Round::tool("echo", json!({})),
        Round::unfinished("new episode finished"),
    ]);
    let mut requests = h.provider.requests.subscribe();
    h.mail(&handle, next.clone()).await.unwrap();
    control.started().await;
    let request = request_for(&mut requests, child).await;
    h.idle(child, &handle).await;

    assert_eq!(
        request.tools, first_tools,
        "revive lost executable bundle sidecar capabilities"
    );
    let users = request
        .messages
        .iter()
        .filter(|m| matches!(m, hya_proto::Message::User { .. }))
        .map(|m| serde_json::to_string(m).unwrap())
        .collect::<String>();
    let systems = request
        .messages
        .iter()
        .filter(|m| matches!(m, hya_proto::Message::System { .. }))
        .map(|m| serde_json::to_string(m).unwrap())
        .collect::<String>();
    assert!(
        !users.contains("COMPLETED_BEFORE_LOSS")
            && !users.contains("INTERRUPTED_BEFORE_LOSS")
            && !users.contains("UNREAD_BEFORE_LOSS"),
        "{users}"
    );
    assert_eq!(users.matches(&next).count(), 1);
    assert_eq!(systems.matches("UNREAD_BEFORE_LOSS").count(), 1);
    let events = h.engine.replay(child).await.unwrap();
    assert!(
        events.iter().any(|e| matches!(
            &e.event,
            Event::ToolResult { output, .. } if output.to_string().contains("sidecar echo")
        )),
        "revived sidecar did not execute its tool"
    );
    h.shutdown().await;
    control.shutdown().await;
}

#[tokio::test]
async fn promptless_catalog_agent_keeps_host_base_after_revive() {
    const BASE: &str = "HOST_BASE_PROMPT_MUST_SURVIVE_REVIVE";
    let mut h = Harness::with_base_prompt(BASE).await;
    let package = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
        "review-promptless",
        vec![hya_bundle::SourceFile::new(
            "bundle.yaml",
            "kind: Bundle\nschema_version: 2\nidentity: { id: test/review-promptless, version: 1.0.0, publisher: test }\nagents:\n  - id: review-worker\n    role: subagent\n",
        )],
    ))
    .unwrap();
    // Mail to the member goes through `hya/agent-channels`, so the first-party
    // bundles stay in the catalog next to the promptless agent.
    h.publish_packages(&[package]);
    assert!(
        h.engine
            .bind_runtime(&h.dir)
            .unwrap()
            .resolve_agent("review-worker")
            .unwrap()
            .prompt
            .is_none()
    );
    let (child, handle) = h
        .spawn_agent("review-worker", vec![Round::unfinished("first episode")])
        .await;
    h.idle(child, &handle).await;
    let first = h
        .provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.session == child)
        .unwrap()
        .completion
        .system
        .clone()
        .unwrap_or_default();
    output(&h.tool("archive", json!({"target": handle})).await);
    let second = h
        .provider
        .script(vec![Round::unfinished("revived episode")]);
    h.mail(&handle, second).await.unwrap();
    h.idle(child, &handle).await;
    let revived = h
        .provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|r| r.session == child)
        .unwrap()
        .completion
        .system
        .clone()
        .unwrap_or_default();
    h.shutdown().await;
    assert!(first.contains(BASE), "spawn lost host base: {first}");
    assert!(revived.contains(BASE), "revive lost host base: {revived}");
}

#[tokio::test]
async fn shutdown_reconciles_orphan_and_drop_releases_engine_ownership() {
    let mut h = Harness::new().await;
    let weak = Arc::downgrade(&h.engine);
    let (child, handle) = h
        .spawn(vec![Round::unfinished("orphan before shutdown")])
        .await;
    h.idle(child, &handle).await;
    let epoch = h.claim_epoch(child).await;
    h.trigger("agent_archived").await;
    assert!(matches!(
        h.tool("archive", json!({"target": handle})).await,
        ToolPartState::Error { .. }
    ));
    h.heal().await;
    h.shutdown().await;
    let root = h.engine.read_projection(h.root).await.unwrap();
    assert_eq!(
        team(&root).archived[&handle].reason,
        ArchiveReason::Shutdown
    );
    assert!(!active_members(h.engine.store()).await.contains(&child));
    assert_eq!(h.claim_epoch(child).await, epoch + 1);
    drop(h);
    assert!(
        weak.upgrade().is_none(),
        "runtime shutdown left a strong engine owner"
    );
}

#[tokio::test]
async fn live_capacity_survives_process_crash_and_enforces_revive() {
    let test = "live_capacity_survives_process_crash_and_enforces_revive";
    support::lifecycle::crash_seed_if_requested(test, false).await;
    if support::lifecycle::isolated_config(test, &[("HYA_SUBAGENT_BUDGET", "2")]) {
        return;
    }
    let mut h = support::lifecycle::crashed_team(test).await;
    assert_eq!(active_members(h.engine.store()).await.len(), 2);

    // Budget (2) is full after crash recovery -> spawning a third member overloads.
    let overloaded = h
        .tool(
            "task",
            json!({"description": "C", "prompt": "C", "subagent_type": "hya-task", "model": "fake"}),
        )
        .await;
    assert!(
        serde_json::to_string(&overloaded)
            .unwrap()
            .to_lowercase()
            .contains("overload"),
        "restart lost live leases: {overloaded:?}"
    );

    // Archive one member, take its slot with a fresh spawn, then verify reviving it overloads.
    let first = team(&h.engine.read_projection(h.root).await.unwrap())
        .roster
        .keys()
        .find(|k| k.as_str() != "main")
        .unwrap()
        .clone();
    output(&h.tool("archive", json!({"target": first})).await);
    let (c, third) = h.spawn(vec![Round::unfinished("C")]).await;
    h.idle(c, &third).await;
    let refused = h
        .mail(&first, "must consume capacity".into())
        .await
        .expect_err("reviving past the budget must be refused");
    assert!(refused.contains("capacity exceeded"), "{refused}");
    let rejected_send = h
        .tool(
            "send",
            json!({"channel": first, "body": "must consume capacity"}),
        )
        .await;
    assert!(
        matches!(&rejected_send, ToolPartState::Error { value: Some(value), .. } if value["error"]["type"] == "overloaded"),
        "{rejected_send:?}"
    );
    h.shutdown().await;
}

#[tokio::test]
async fn restore_prompt_precedes_queued_recovered_main_work() {
    let test = "restore_prompt_precedes_queued_recovered_main_work";
    support::lifecycle::crash_seed_if_requested(test, true).await;
    let mut h = support::lifecycle::crashed_team(test).await;
    let state = hya_server::AppState::new(h.engine.clone(), Arc::new(h.agent.clone()))
        .with_pure_guidance(true);
    let mut observed = h.provider.requests.subscribe();
    let restore_gate = Arc::new(Gate::default());
    h.provider
        .unscripted
        .lock()
        .unwrap()
        .push_back(Round::text("RESTORE_ANSWER").gated(restore_gate.clone()));

    h.built.resume_interrupted(&state).await.unwrap();
    restore_gate.arrived().await;
    assert!(h.engine.turn_active(h.root));
    assert_eq!(
        h.provider
            .captured
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.session == h.root && !r.completion.tools.is_empty())
            .count(),
        1
    );
    restore_gate.release();

    let mail_request = tokio::time::timeout(support::lifecycle::BOUND, async {
        loop {
            let request = request_for(&mut observed, h.root).await;
            let latest = request
                .messages
                .iter()
                .rev()
                .find(|m| matches!(m, hya_proto::Message::User { .. }));
            if latest.is_some_and(|m| {
                serde_json::to_string(m)
                    .unwrap()
                    .contains("QUEUED_BEFORE_RESTORE")
            }) {
                break request;
            }
        }
    })
    .await
    .expect("persisted root mail was never driven after restore");
    assert!(
        !serde_json::to_string(
            mail_request
                .messages
                .iter()
                .rev()
                .find(|m| matches!(m, hya_proto::Message::User { .. }))
                .unwrap()
        )
        .unwrap()
        .contains("Your previous turn was interrupted by a restart.")
    );
    h.until(h.root, |p| {
        p.session
            .messages
            .last()
            .is_some_and(|m| m.role == Role::Assistant && m.finish.is_some())
    })
    .await;
    state
        .stop_for_restart(Duration::from_secs(5))
        .await
        .unwrap();
    let requests = h
        .provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.session == h.root && !r.completion.tools.is_empty())
        .cloned()
        .collect::<Vec<_>>();
    h.shutdown().await;
    assert!(!requests.is_empty());
    assert!(
        serde_json::to_string(&requests[0].completion.messages)
            .unwrap()
            .contains("Your previous turn was interrupted by a restart.")
    );
    let projection = h.engine.read_projection(h.root).await.unwrap();
    let restores: Vec<_> = projection
        .session
        .messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.role == Role::User
                && m.parts.iter().any(|part| {
                    matches!(
                        part,
                        hya_proto::PartProjection::Text { text, .. }
                            if text.contains("Your previous turn was interrupted by a restart.")
                    )
                })
        })
        .collect();
    assert_eq!(restores.len(), 1);
    let (index, restore) = restores[0];
    let answers: Vec<_> = projection.session.messages[index + 1..]
        .iter()
        .take_while(|m| m.role != Role::User)
        .filter(|m| m.role == Role::Assistant)
        .collect();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].finish, Some(FinishReason::Stop));
    assert_eq!(
        requests
            .iter()
            .filter(|r| r
                .completion
                .messages
                .iter()
                .rev()
                .find(|m| matches!(m, hya_proto::Message::User { .. }))
                .is_some_and(|m| m.id() == restore.id))
            .count(),
        1
    );
}

/// A member ended before `runtime.restored` stays ended; the other recovered
/// member's episode starts and answers its mail.
#[tokio::test]
async fn start_recovered_preserves_actor_ended_during_restore() {
    let test = "start_recovered_preserves_actor_ended_during_restore";
    support::lifecycle::crash_seed_if_requested(test, false).await;
    let mut h = support::lifecycle::crashed_team(test).await;
    let root = h.engine.read_projection(h.root).await.unwrap();
    let mut live = team(&root)
        .roster
        .into_iter()
        .filter(|(handle, _)| handle.as_str() != "main")
        .map(|(handle, entry)| (handle, entry.session));
    let (handle, ended) = live.next().unwrap();
    let (kept_handle, kept) = live.next().unwrap();
    let (status, body) = support::api(
        &h.engine,
        "hya/multi-agent",
        hya_engine::ApiMethod::Delete,
        h.root,
        &format!("/members/{ended}"),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let state = hya_server::AppState::new(h.engine.clone(), Arc::new(h.agent.clone()));
    h.built.resume_interrupted(&state).await.unwrap();
    let marker = h
        .provider
        .script(vec![Round::unfinished("KEPT_MEMBER_RECOVERED")]);
    h.mail(&kept_handle, marker).await.unwrap();
    h.until(kept, |p| {
        p.session.messages.iter().any(|m| {
            m.parts.iter().any(|part| {
                matches!(part, hya_proto::PartProjection::Text { text, .. } if text == "KEPT_MEMBER_RECOVERED")
            })
        })
    })
    .await;
    let projection = h.engine.read_projection(h.root).await.unwrap();
    let active = active_members(h.engine.store()).await;
    h.shutdown().await;
    assert!(team(&projection).archived.contains_key(&handle));
    assert!(!active.contains(&ended));
    assert!(active.contains(&kept));
}

#[tokio::test]
async fn workflow_stage_loop_worker_and_verifier_are_residents() {
    let mut h = Harness::with_bundles(&["hya/workflow"]).await;
    let stage = h
        .provider
        .script(vec![Round::text("stage settled without report")]);
    let worker = h
        .provider
        .script(vec![Round::text("loop worker completed")]);
    let result = h
        .workflow(
            &format!(
                "  stage:\n    agent: hya-task\n    model: {{ id: fake }}\n    directive: {stage}\n  loop:\n    agent: hya-task\n    model: {{ id: fake }}\n    directive: {worker}\n    mode: loop\n    verify:\n      agent: hya-reviewer\n      model: {{ id: fake }}\n      until: Work is complete.\n      max_iterations: 1\n"
            ),
            "  stage --> loop",
        )
        .await;
    let events = h.engine.replay(h.root).await.unwrap();
    let registrations: Vec<_> = facts(&events)
        .into_iter()
        .filter_map(|fact| match fact {
            Fact::AgentRegistered(AgentRegistered {
                agent_session,
                mode,
                ..
            }) if agent_session != h.root => Some((agent_session, mode)),
            _ => None,
        })
        .collect();
    h.shutdown().await;
    assert!(
        registrations.len() >= 3,
        "stage, worker, verifier must execute: {result:?}; {registrations:?}"
    );
    assert!(
        registrations.iter().all(|(_, mode)| mode.is_resident()),
        "Workflow still uses transient execution: {registrations:?}"
    );
}

/// Gap 3 (row 154, `completed_turn_loss_preserves_done_report_and_live_episode`):
/// Sidecar loss *after* a member's turn completed cleanly preserves
/// `MemberRunStatus::Done` when the member reported, and preserves the live
/// roster row when the member finished without reporting.
#[tokio::test]
async fn completed_turn_loss_preserves_done_report_and_live_episode() {
    let test = "completed_turn_loss_preserves_done_report_and_live_episode";
    if support::lifecycle::isolated_sidecar_config(test) {
        return;
    }
    support::lifecycle::install_sidecar_bundle().await;
    for report in [true, false] {
        let mut control = support::lifecycle::SidecarControl::new().await;
        let mut h = Harness::new().await;
        let round = if report {
            Round::tool("report", json!({"result": "F1_ACCEPTED_DONE"}))
        } else {
            Round::text("")
        };
        let (child, handle) = h.spawn_agent("m4-sidecar-worker", vec![round]).await;
        control.started().await;
        if report {
            h.archived(&handle).await;
            control.stopped().await;
        } else {
            h.until(child, |p| {
                p.session
                    .messages
                    .iter()
                    .any(|m| m.role == Role::Assistant && m.finish == Some(FinishReason::Stop))
            })
            .await;
            h.idle(child, &handle).await;
            // Sidecar dies *after* the completed turn went idle: member stays live!
            control.die().await;
        }
        let projection = h.engine.read_projection(h.root).await.unwrap();
        let replay = h.engine.replay(child).await.unwrap();
        h.shutdown().await;
        assert!(
            replay.iter().any(|e| matches!(
                e.event,
                Event::MessageFinished {
                    role: Role::Assistant,
                    finish: FinishReason::Stop,
                    ..
                }
            )),
            "report={report}: child must have completed with Stop"
        );
        if report {
            assert!(
                members(&projection)
                    .iter()
                    .any(|m| m.child == Some(child) && m.status == MemberRunStatus::Done),
                "completed report must keep Done status: {:?}",
                members(&projection)
            );
        } else {
            assert!(
                team(&projection).roster.contains_key(&handle)
                    && !team(&projection).archived.contains_key(&handle),
                "post-completion sidecar loss must preserve live roster row: {:?}",
                team(&projection)
            );
        }
    }
}

/// Gap 5 (row 44, `actor_stream_deltas_execute_no_sql`):
/// Streaming 96 individual text deltas inside a real resident member turn
/// executes ZERO SQL statements per delta and finishes with `FinishReason::Stop`.
#[tokio::test]
async fn actor_stream_deltas_execute_no_sql() {
    let test = "actor_stream_deltas_execute_no_sql";
    if support::lifecycle::isolated_config_in("resident_lifecycle", test, &[]) {
        return;
    }
    use hya_app::{InvocationPolicy, build_session_engine_pure};
    use hya_engine::{AgentSpec, CreateSession};
    use hya_proto::{AgentName, MessageId, ModelRef, SessionId, SessionKind};
    use hya_provider::{
        Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
    };
    use hya_provider_test_support::{FakeProvider, FakeStep};
    use hya_store::{SessionStore, bench};
    use hya_tool::PermissionModel;
    use std::collections::BTreeMap;
    use tokio::sync::mpsc;

    struct DeltaSqlProvider {
        root: std::sync::OnceLock<SessionId>,
        counts: mpsc::UnboundedSender<u64>,
        lead_release: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl Provider for DeltaSqlProvider {
        fn id(&self) -> &str {
            "fake"
        }
        fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
            (model.as_str() == "fake").then_some(Capabilities {
                streaming_tool_calls: true,
                max_context: 200_000,
                ..Capabilities::default()
            })
        }
        async fn stream(
            &self,
            request: CompletionRequest,
            session: SessionId,
            message: MessageId,
        ) -> Result<EventStream, ProviderError> {
            if request.tools.is_empty() {
                return Ok(Box::pin(futures::stream::iter(
                    FakeProvider::materialize(
                        &[
                            FakeStep::Text(support::lifecycle::HANDOFF.into()),
                            FakeStep::Finish(FinishReason::Stop),
                        ],
                        session,
                        message,
                    )
                    .into_iter()
                    .map(Ok),
                )));
            }
            if self.root.get() == Some(&session) {
                let first = !request.messages.iter().any(|m| {
                    matches!(
                        m,
                        hya_proto::Message::Assistant { parts, .. }
                            if parts.iter().any(|p| matches!(p, hya_proto::Part::Tool { .. }))
                    )
                });
                let steps = if first {
                    vec![
                        FakeStep::ToolCall {
                            name: "task".into(),
                            input: json!({
                                "description": "delta-sql-worker",
                                "prompt": "stream 96 deltas",
                                "subagent_type": "hya-task",
                                "model": "fake",
                            }),
                        },
                        FakeStep::Finish(FinishReason::ToolCalls),
                    ]
                } else {
                    // Hold the lead's post-spawn round until the child finishes
                    // streaming all 96 deltas so no lead TurnEnded SQL can race
                    // against the global SQL statement counter.
                    self.lead_release.notified().await;
                    vec![
                        FakeStep::Text("lead done".into()),
                        FakeStep::Finish(FinishReason::Stop),
                    ]
                };
                return Ok(Box::pin(futures::stream::iter(
                    FakeProvider::materialize(&steps, session, message)
                        .into_iter()
                        .map(Ok),
                )));
            }
            // Member turn: emit 96 text deltas and measure SQL delta on every single chunk.
            let counts = self.counts.clone();
            let part = hya_proto::PartId::new();
            let stream = futures::stream::unfold(
                (0_u32, Option::<u64>::None, 0_u8),
                move |(i, prev, stage)| {
                    let counts = counts.clone();
                    async move {
                        match stage {
                            0 => Some((
                                Ok(Event::TextStart {
                                    session,
                                    message,
                                    part,
                                }),
                                (0, None, 1),
                            )),
                            1 => {
                                if i > 0 {
                                    tokio::task::yield_now().await;
                                }
                                let now = bench::snapshot().statements;
                                if let Some(before) = prev {
                                    let _ = counts.send(now.saturating_sub(before));
                                }
                                if i < 96 {
                                    let event = Ok(Event::TextDelta {
                                        session,
                                        message,
                                        part,
                                        delta: format!("c{i} "),
                                    });
                                    Some((event, (i + 1, Some(now), 1)))
                                } else {
                                    let event = Ok(Event::TextEnd {
                                        session,
                                        message,
                                        part,
                                    });
                                    Some((event, (i, Some(now), 2)))
                                }
                            }
                            2 => Some((
                                Ok(Event::MessageFinished {
                                    session,
                                    message,
                                    role: Role::Assistant,
                                    finish: FinishReason::Stop,
                                    tokens: None,
                                    cause: None,
                                }),
                                (i, prev, 3),
                            )),
                            _ => None,
                        }
                    }
                },
            );
            Ok(Box::pin(stream))
        }
    }

    let _bench = bench::enable();
    let dir = std::env::temp_dir().join(format!("hya-m4-sql-{}", SessionId::new()));
    std::fs::create_dir(&dir).unwrap();
    let store = SessionStore::connect(dir.join("events.db").to_str().unwrap())
        .await
        .unwrap();
    bench::warm(&store).await.unwrap();
    let (tx, mut measured) = mpsc::unbounded_channel();
    let lead_release = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(DeltaSqlProvider {
        root: std::sync::OnceLock::new(),
        counts: tx,
        lead_release: lead_release.clone(),
    });
    let agent = AgentSpec {
        name: AgentName::new("hya-main"),
        model: ModelRef::new("fake"),
        system_prompt: "sql delta test".into(),
        workdir: dir.clone(),
        reasoning: None,
    };
    let mut built = build_session_engine_pure(
        store,
        ProviderRouter::new().with(provider.clone()),
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (
            InvocationPolicy::default().with_model(PermissionModel::Danger),
            support::settings(&[]),
        ),
    )
    .await
    .unwrap();
    let engine = built.engine();
    let root = engine
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: dir.to_string_lossy().into_owned(),
            project: None,
            kind: SessionKind::Project,
        })
        .await
        .unwrap();
    provider.root.set(root).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let lead_prompt = engine
        .admit_turn(root, hya_runtime_abi::TurnStart::Always, &cancel, async {
            engine
                .admit_user_prompt(root, "spawn worker".into())
                .await
                .map(Some)
        })
        .await
        .unwrap()
        .unwrap();
    let lead_engine = engine.clone();
    let lead_agent = agent.clone();
    let lead_task = tokio::spawn(async move {
        lead_engine
            .run_admitted_turn(lead_prompt, &lead_agent, cancel, &[], None, None)
            .await
    });
    let mut sql = Vec::with_capacity(96);
    tokio::time::timeout(BOUND, async {
        for _ in 0..96 {
            sql.push(measured.recv().await.unwrap());
        }
    })
    .await
    .unwrap();
    lead_release.notify_one();
    lead_task.await.unwrap().unwrap();
    let child = members(&engine.read_projection(root).await.unwrap())[0]
        .child
        .unwrap();
    tokio::time::timeout(BOUND, async {
        while !engine
            .read_projection(child)
            .await
            .unwrap()
            .session
            .messages
            .iter()
            .any(|m| m.role == Role::Assistant && m.finish == Some(FinishReason::Stop))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let child_proj = engine.read_projection(child).await.unwrap();
    built.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(sql, vec![0; 96], "stream deltas must execute zero SQL");
    assert!(
        child_proj
            .session
            .messages
            .iter()
            .any(|m| m.role == Role::Assistant && m.finish == Some(FinishReason::Stop)),
        "member turn must finish with Stop"
    );
}

/// Gap 6 (row 63, `sidecar_ack_precedes_running_state_for_initial_and_mailbox_wakes`):
/// While a fenced sidecar is still awaiting readiness ACK, the member stays
/// `Spawning` (initial wake) or `Idle` (mailbox wake) with empty child message
/// history and zero provider calls; only AFTER readiness ACK do `Running`,
/// user prompt admission, and model execution occur.
#[tokio::test]
async fn sidecar_ack_precedes_running_state_for_initial_and_mailbox_wakes() {
    let test = "sidecar_ack_precedes_running_state_for_initial_and_mailbox_wakes";
    if support::lifecycle::isolated_sidecar_config(test) {
        return;
    }
    support::lifecycle::install_sidecar_bundle().await;
    let mut control = support::lifecycle::SidecarControl::new_holding_ready().await;
    let mut h = Harness::new().await;

    // 1. Initial wake: sidecar blocks in `ready()` before ACK.
    let (child, handle) = h
        .spawn_agent("m4-sidecar-worker", vec![Round::text("ACKTEXT")])
        .await;
    control.started().await;
    let root_before = h.engine.read_projection(h.root).await.unwrap();
    let row = members(&root_before)
        .into_iter()
        .find(|row| row.child == Some(child))
        .expect("spawned member row");
    assert_eq!(
        row.status,
        MemberRunStatus::Spawning,
        "member must stay Spawning before sidecar ready ACK"
    );
    assert!(
        h.engine
            .read_projection(child)
            .await
            .unwrap()
            .session
            .messages
            .is_empty(),
        "child history must stay empty before sidecar ready ACK"
    );
    assert_eq!(
        h.provider
            .captured
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.session == child)
            .count(),
        0,
        "provider must not be called before sidecar ready ACK"
    );

    control.release_ready().await;
    h.archived(&handle).await;
    control.stopped().await;
    let child_after = h.engine.read_projection(child).await.unwrap();
    assert!(
        child_after.session.messages.iter().any(|m| {
            m.role == Role::Assistant
                && m.parts.iter().any(|p| {
                    matches!(
                        p,
                        hya_proto::PartProjection::Text { text, .. } if text == "ACKTEXT"
                    )
                })
        }),
        "child must complete with ACKTEXT after sidecar ready ACK"
    );

    // 2. Parked resident mailbox wake: sidecar starts on mail and blocks in `ready()`.
    let parked_reply = h
        .engine
        .invoke_bundle_api(hya_engine::BundleApiCall {
            bundle: "hya/multi-agent".into(),
            method: hya_engine::ApiMethod::Post,
            session: Some(h.root),
            path: "/members/spawn".into(),
            query: std::collections::BTreeMap::new(),
            body: json!({"caller": "hya-main", "agent": "m4-sidecar-worker", "label": "parked-ack"}),
        })
        .await
        .unwrap();
    assert_eq!(parked_reply.status, 200, "{}", parked_reply.body);
    let parked: hya_proto::SessionId =
        serde_json::from_value(parked_reply.body["session"].clone()).unwrap();
    let parked_handle = parked_reply.body["handle"].as_str().unwrap().to_owned();
    assert!(
        h.engine
            .read_projection(parked)
            .await
            .unwrap()
            .session
            .messages
            .is_empty()
    );

    let marker = h.provider.script(vec![Round::unfinished("MAILBOX_ACK")]);
    h.mail(&parked_handle, format!("resident task {marker}"))
        .await
        .unwrap();
    control.started().await;

    assert!(
        h.engine
            .read_projection(parked)
            .await
            .unwrap()
            .session
            .messages
            .is_empty(),
        "parked child history must stay empty before sidecar ready ACK"
    );
    assert_eq!(
        team(&h.engine.read_projection(h.root).await.unwrap()).roster[&parked_handle].status,
        hya_multi_agent::model::RosterStatus::Idle,
        "parked member roster status must stay Idle before sidecar ready ACK"
    );
    assert_eq!(
        h.provider
            .captured
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.session == parked)
            .count(),
        0,
        "provider must not be called for parked mailbox wake before sidecar ready ACK"
    );

    control.release_ready().await;
    h.until(parked, |p| {
        p.session.messages.iter().any(|m| {
            m.role == Role::Assistant
                && m.parts.iter().any(|part| {
                    matches!(
                        part,
                        hya_proto::PartProjection::Text { text, .. } if text == "MAILBOX_ACK"
                    )
                })
        })
    })
    .await;
    let parked_after = h.engine.read_projection(parked).await.unwrap();
    control.shutdown().await;
    h.shutdown().await;
    assert!(
        parked_after.session.messages.iter().any(|m| {
            m.role == Role::User && m.parts.iter().any(|p| {
                matches!(
                    p,
                    hya_proto::PartProjection::Text { text, .. } if text.contains("resident task")
                )
            })
        }),
        "mailbox wake prompt must be admitted after sidecar ready ACK"
    );
}

/// Gap 7 (row 72, `resident_recovery_rolls_back_actor_and_root_failure_atomically`):
/// Injecting a SQLite failure on the root `agent_activity_changed` event of
/// `hya_multi_agent::store::recover_member` rolls back BOTH the actor's
/// `MessageFinished` AND all root recovery events atomically while preserving
/// the recovered claim.
#[tokio::test]
async fn resident_recovery_rolls_back_actor_and_root_failure_atomically() {
    use hya_multi_agent::claims::{acquire_actor_claim, read_actor_claim, take_over_actor_claim};
    use hya_multi_agent::model::{
        AgentActivityChanged, ResidentWorkStarted, RosterStatus, SubagentMode,
    };
    use hya_proto::{AgentName, MessageId, OwnerRunId};
    use sqlx::{Connection as _, SqliteConnection};

    let mut h = Harness::new().await;
    let host = h.built.host_runtime();
    let root = h.root;
    let actor = h
        .engine
        .create(hya_engine::CreateSession {
            parent: Some(root),
            agent: AgentName::new("hya-task"),
            model: h.agent.model.clone(),
            workdir: h.dir.to_string_lossy().into_owned(),
            project: None,
            kind: hya_proto::SessionKind::Project,
        })
        .await
        .unwrap();
    let handle = "main/recovery-atomic-1";
    let old_owner = OwnerRunId::new();
    let old_lease = acquire_actor_claim(host.as_ref(), root, actor, old_owner, 0)
        .await
        .unwrap();
    for event in [
        Fact::AgentRegistered(AgentRegistered {
            agent_session: actor,
            handle: "recovery-atomic-1".into(),
            parent: Some("main".into()),
            agent_type: AgentName::new("hya-task"),
            mode: SubagentMode::Resident,
        })
        .into_event(root),
        Event::Extension {
            session: root,
            bundle: "hya/agent-channels".into(),
            kind: "channel_created".into(),
            payload: json!({
                "channel": "DM-1",
                "kind": "dm",
                "unit": null,
                "members": ["main", handle],
            }),
        },
        Event::Extension {
            session: root,
            bundle: "hya/agent-channels".into(),
            kind: "mail_sent".into(),
            payload: json!({
                "from": "main",
                "to": {"kind": "channel", "id": "DM-1"},
                "kind": "message",
                "body": "recovery",
            }),
        },
        Fact::ResidentWorkStarted(ResidentWorkStarted {
            actor_session: actor,
            handle: handle.into(),
            epoch: old_lease.claim.epoch,
            inbox_through: 1,
        })
        .into_event(root),
        Fact::AgentActivityChanged(AgentActivityChanged {
            handle: handle.into(),
            status: RosterStatus::Busy,
            current_task: Some("mail".into()),
        })
        .into_event(root),
    ] {
        h.engine.store().append_event(root, &event).await.unwrap();
    }
    h.engine
        .store()
        .append_event(
            actor,
            &Event::MessageStarted {
                session: actor,
                message: MessageId::new(),
                role: Role::Assistant,
                agent: None,
                model: None,
            },
        )
        .await
        .unwrap();

    let new_owner = OwnerRunId::new();
    let recovered = take_over_actor_claim(host.as_ref(), &old_lease, root, new_owner)
        .await
        .unwrap();
    let root_before = h.engine.replay(root).await.unwrap();
    let actor_before = h.engine.replay(actor).await.unwrap();

    let db = h.dir.join("events.db");
    let mut conn = SqliteConnection::connect(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER test_recovery_fail BEFORE INSERT ON event_log \
         WHEN instr(NEW.payload, '\"kind\":\"agent_activity_changed\"') > 0 \
         AND instr(NEW.payload, '\"session\":\"{root}\"') > 0 \
         AND instr(NEW.payload, '\"current_task\":\"aborted by resident recovery\"') > 0 \
         BEGIN SELECT RAISE(ABORT, 'test recovery root failure'); END;"
    ))
    .execute(&mut conn)
    .await
    .unwrap();

    let result = hya_multi_agent::store::recover_member(
        host.as_ref(),
        recovered.claim,
        old_lease.claim.epoch,
        root,
        handle,
    )
    .await;
    assert!(
        result.is_err(),
        "trigger must fail recover_member: {result:?}"
    );
    assert_eq!(
        h.engine.replay(root).await.unwrap(),
        root_before,
        "root log must roll back completely on recovery failure"
    );
    assert_eq!(
        h.engine.replay(actor).await.unwrap(),
        actor_before,
        "actor log must roll back completely on recovery failure"
    );
    let current = read_actor_claim(host.as_ref(), actor)
        .await
        .unwrap()
        .expect("recovered claim must remain active");
    assert_eq!(current.claim, recovered.claim);
    h.shutdown().await;
}
