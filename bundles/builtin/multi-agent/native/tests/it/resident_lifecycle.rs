//! Resident composition, sidecar lifecycle, crash recovery, and capacity
//! invariants of `hya/multi-agent` in the real app composition.
//!
//! Moved from `crates/hya-app/tests/it/resident_lifecycle.rs`. Sidecar loss
//! is driven by killing the real activation process (`SidecarControl`). Not
//! ported, because each needs the loss placed at an exact point inside the
//! host that a process kill cannot reach: the late loss while the sidecar is
//! being stopped and the forced-end diagnostic of a failing stop (part 2 of
//! `sidecar_death_after_user_cancel_keeps_episode_held_and_forced_end_keeps_diagnostic`),
//! `completed_turn_loss_preserves_done_report_and_live_episode` (loss between
//! the final round and the post-turn health check; earlier is the running
//! case, later the idle case below), `root_teardown_during_loss_sidecar_stop_wins_without_report_mail`
//! (teardown while a lost sidecar's stop is held open), and
//! `sidecar_default_health_and_cached_loss_replacement` (the default health
//! probe and a cached handle's loss token). Part 1 of the user-cancel case is
//! `contract::user_stop_holds_the_member_and_publishes_it_as_user_stopped`.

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
    h.shutdown().await;
    assert_eq!(
        team(&root).archived[&handle].reason,
        ArchiveReason::Reported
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
    let package = hya_bundle::prepare_package(hya_bundle::BundleSource::new(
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
        .with_auto_title(false)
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
    let state = hya_server::AppState::new(h.engine.clone(), Arc::new(h.agent.clone()))
        .with_auto_title(false);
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
    let mut h = Harness::new().await;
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
