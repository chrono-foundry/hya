//! Spawn admission through the `task` tool: validation and capacity refusals
//! leave no member behind, inline overlays run without touching the catalog,
//! and a batch registers resident members that run concurrently.
//!
//! Moved from `crates/hya-app/tests/it/spawn_admission.rs`, where the cases
//! drove the core spawn queue directly; here the lead's model calls `task`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::sync::Arc;

use hya_multi_agent::model::{MailFact, SubagentMode};
use hya_proto::{Envelope, SessionId, ToolPartState};
use serde_json::json;
use sqlx::Connection as _;

use crate::support::lifecycle::{Gate, Harness, Round, output, request_for};
use crate::support::{self, active_members, facts, members, team};

const QUICK_AGENTS: &[(&str, &str, &[&str])] =
    &[("quick", "subagent", &["plan"]), ("plan", "subagent", &[])];

/// Team facts (both bundles) a spawn writes on a replayed log. The lead's
/// turn around the `task` call writes its own activity, heartbeat and mail
/// cursor; those are not spawn side effects.
fn team_facts(events: &[Envelope]) -> usize {
    facts(events)
        .iter()
        .filter(|fact| !matches!(fact.kind(), "agent_activity_changed" | "agent_heartbeat"))
        .count()
        + events
            .iter()
            .filter(|e| {
                MailFact::from_event(&e.event)
                    .is_some_and(|(_, fact)| !matches!(fact, MailFact::Consumed { .. }))
            })
            .count()
}

async fn sessions(h: &Harness) -> BTreeSet<SessionId> {
    h.engine
        .store()
        .list_sessions()
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.session)
        .collect()
}

fn member_requests(h: &Harness) -> usize {
    h.provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.session != h.root)
        .count()
}

/// The structured error type and the message of a refused spawn (not the
/// call's input, which repeats the requested names).
fn refusal(state: &ToolPartState) -> (&str, &str) {
    match state {
        ToolPartState::Error {
            message,
            value: Some(value),
            ..
        } => (value["error"]["type"].as_str().unwrap(), message),
        _ => panic!("expected a refused spawn: {state:?}"),
    }
}

#[tokio::test]
async fn inline_validation_overlay_execution_and_base_roster_spawn() {
    // 1. Unknown target and unsupported inline description fail pre-admission with zero side effects.
    let mut h = Harness::new().await;
    h.publish_agents(QUICK_AGENTS);
    let sessions_before = sessions(&h).await;

    let unknown = h
        .tool(
            "task",
            json!({
                "description": "unknown",
                "prompt": "run",
                "subagent_type": "missing-agent",
                "model": "fake",
                "inline_agent": {"name": "inline-name", "prompt": "P"}
            }),
        )
        .await;
    let (kind, message) = refusal(&unknown);
    assert_eq!(kind, "unknown_agent_id", "{unknown:?}");
    assert!(message.contains("`missing-agent`"), "{unknown:?}");

    let bad_inline = json!({
        "description": "bad",
        "prompt": "no",
        "subagent_type": "quick",
        "model": "fake",
        "inline_agent": {"name": "inline-with-description", "prompt": "P", "description": "unsupported"}
    });
    for input in [
        bad_inline.clone(),
        json!({"tasks": [
            {"description": "ok", "prompt": "no", "subagent_type": "quick", "model": "fake"},
            bad_inline,
        ]}),
    ] {
        let refused = h.tool("task", input).await;
        let (kind, message) = refusal(&refused);
        assert_eq!(kind, "unsupported_inline_agent_field", "{refused:?}");
        assert!(message.contains("`description`"), "{refused:?}");
    }
    assert_eq!(sessions(&h).await, sessions_before);
    assert_eq!(team_facts(&h.engine.replay(h.root).await.unwrap()), 0);
    assert!(active_members(h.engine.store()).await.is_empty());
    assert_eq!(member_requests(&h), 0);

    // 2. Authorized inline overlay runs without mutating catalog and retains its base `can_spawn` roster.
    let plan = h.provider.script(vec![Round::unfinished("plan idle")]);
    let quick = h.provider.script(vec![
        Round::tool(
            "task",
            json!({"description": "nested plan", "prompt": plan, "subagent_type": "plan", "model": "fake"}),
        ),
        Round::unfinished("quick idle"),
    ]);
    let spawned = h
        .tool(
            "task",
            json!({
                "description": "inline quick",
                "prompt": quick,
                "subagent_type": "quick",
                "model": "fake",
                "inline_agent": {"name": "inline-quick", "prompt": "INLINE QUICK"}
            }),
        )
        .await;
    output(&spawned);
    h.until(h.root, |p| {
        team(p)
            .roster
            .values()
            .any(|entry| entry.agent_type.as_str() == "plan")
    })
    .await;

    let binding = h.engine.bind_runtime(&h.dir).unwrap();
    assert!(binding.resolve_agent("inline-quick").is_none());
    assert_eq!(
        binding.resolve_agent("quick").unwrap().prompt,
        Some("quick prompt")
    );
    let mut spawned_agents = Vec::new();
    for session in sessions(&h).await {
        spawned_agents.push(
            h.engine
                .read_projection(session)
                .await
                .unwrap()
                .session
                .agent,
        );
    }
    h.shutdown().await;
    assert!(
        spawned_agents
            .iter()
            .flatten()
            .any(|a| a.as_str() == "plan"),
        "{spawned_agents:?}"
    );
}

/// Budget overload rejects cleanly before child/event/team creation.
#[tokio::test]
async fn admission_overload_leaves_zero_side_effects() {
    let test = "admission_overload_leaves_zero_side_effects";
    if support::lifecycle::isolated_config_in(
        "spawn_admission",
        test,
        &[("HYA_SUBAGENT_BUDGET", "0")],
    ) {
        return;
    }
    let mut h = Harness::new().await;
    h.publish_agents(QUICK_AGENTS);
    let sessions_before = sessions(&h).await;
    let overloaded = h
        .tool(
            "task",
            json!({"description": "over", "prompt": "no", "subagent_type": "quick", "model": "fake"}),
        )
        .await;
    let listed = sessions(&h).await;
    let events = h.engine.replay(h.root).await.unwrap();
    h.shutdown().await;
    assert_eq!(refusal(&overloaded).0, "overloaded", "{overloaded:?}");
    assert_eq!(listed, sessions_before);
    assert_eq!(listed.len(), 1);
    assert_eq!(team_facts(&events), 0);
}

/// Root registration failure aborts without child or actor-claim side effects.
#[tokio::test]
async fn root_registration_failure_leaves_zero_side_effects() {
    let mut h = Harness::new().await;
    h.publish_agents(QUICK_AGENTS);
    let mut db =
        sqlx::SqliteConnection::connect(&format!("sqlite://{}", h.dir.join("events.db").display()))
            .await
            .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_root_reg BEFORE INSERT ON event_log
         WHEN json_extract(NEW.payload, '$.kind') = 'agent_registered'
           AND json_extract(NEW.payload, '$.payload.handle') = 'main'
           AND json_extract(NEW.payload, '$.payload.agent_session') = json_extract(NEW.payload, '$.session')
         BEGIN SELECT RAISE(ABORT, 'root reg failure'); END;",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let failed = h
        .tool(
            "task",
            json!({"description": "fail root", "prompt": "no", "subagent_type": "quick", "model": "fake"}),
        )
        .await;
    let listed = sessions(&h).await;
    let active = active_members(h.engine.store()).await;
    h.shutdown().await;
    // An internal failure, not a validation or capacity refusal.
    assert_eq!(refusal(&failed).0, "unknown", "{failed:?}");
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(active.is_empty(), "{active:?}");
}

#[tokio::test]
async fn member_row_concurrent_batch_registers_residents_that_run_together() {
    // 1. Concurrent batch children enter provider concurrently, carry call_id/description, and register as residents.
    let mut h = Harness::new().await;
    h.publish_agents(QUICK_AGENTS);
    let gates = [Arc::new(Gate::default()), Arc::new(Gate::default())];
    let directives: Vec<String> = gates
        .iter()
        .map(|gate| {
            h.provider.script(vec![
                Round::unfinished("batch member idle").gated(gate.clone()),
            ])
        })
        .collect();
    let spawned = h
        .start_tool(
            "task",
            json!({"tasks": [
                {"description": "survey repo", "prompt": directives[0], "subagent_type": "quick", "model": "fake"},
                {"description": "check tests", "prompt": directives[1], "subagent_type": "quick", "model": "fake"},
            ]}),
        )
        .await;
    // Both members reach the provider before either is released.
    for gate in &gates {
        gate.arrived().await;
    }
    for gate in &gates {
        gate.release();
    }
    spawned.await.unwrap().unwrap();

    let projection = h.engine.read_projection(h.root).await.unwrap();
    let call = projection
        .session
        .messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .find_map(|part| match part {
            hya_proto::PartProjection::Tool { name, call, .. } if name.as_str() == "task" => {
                Some(*call)
            }
            _ => None,
        })
        .unwrap();
    let rows = members(&projection);
    assert_eq!(rows.len(), 2);
    let survey = rows
        .iter()
        .find(|row| row.description == "survey repo")
        .unwrap();
    assert_eq!(survey.tool_call, Some(call));
    assert!(rows.iter().any(|row| row.description == "check tests"));
    let roster = team(&projection).roster;
    for row in &rows {
        let entry = roster
            .values()
            .find(|entry| Some(entry.session) == row.child)
            .unwrap();
        assert_eq!(entry.mode, SubagentMode::Resident);
        h.idle(entry.session, &entry.handle).await;
    }
    h.shutdown().await;
}

/// A mail failure in mid-batch rolls back every member and the lazy main
/// registration: the batch's facts land together or not at all.
#[tokio::test]
async fn mid_batch_mail_failure_rolls_back_every_member_and_the_main_registration() {
    let mut h = Harness::new().await;
    h.publish_agents(QUICK_AGENTS);
    let mut db =
        sqlx::SqliteConnection::connect(&format!("sqlite://{}", h.dir.join("events.db").display()))
            .await
            .unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_second BEFORE INSERT ON event_log
         WHEN json_extract(NEW.payload, '$.kind') = 'mail_sent'
           AND json_extract(NEW.payload, '$.payload.body') = 'reject second'
         BEGIN SELECT RAISE(ABORT, 'second failed'); END;",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let failed = h
        .tool(
            "task",
            json!({"tasks": [
                {"description": "first", "prompt": "first", "subagent_type": "quick", "model": "fake"},
                {"description": "reject second", "prompt": "reject second", "subagent_type": "quick", "model": "fake"},
            ]}),
        )
        .await;
    let events = h.engine.replay(h.root).await.unwrap();
    let listed = sessions(&h).await;
    let active = active_members(h.engine.store()).await;
    h.shutdown().await;
    assert_eq!(refusal(&failed).0, "unknown", "{failed:?}");
    assert_eq!(team_facts(&events), 0);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(active.is_empty(), "{active:?}");
    assert_eq!(member_requests(&h), 0);
}

/// `hya-scout` and `hya-reviewer` deny `apply_patch`, which only
/// `hya/coding-extras` registers. Without that bundle the deny has nothing to
/// remove: both agents spawn, and their views still lack every tool they deny.
#[tokio::test]
async fn read_only_agents_spawn_when_a_denied_tool_is_not_composed() {
    let h = Harness::new().await;
    for agent in ["hya-scout", "hya-reviewer"] {
        let mut rx = h.provider.requests.subscribe();
        let (child, _) = h.spawn_agent(agent, vec![Round::unfinished("idle")]).await;
        let request = request_for(&mut rx, child).await;
        let tools: BTreeSet<&str> = request.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(tools.contains("read"), "{agent}: {tools:?}");
        for denied in ["write", "edit", "apply_patch"] {
            assert!(!tools.contains(denied), "{agent} sees {denied}: {tools:?}");
        }
    }
}

/// Gap 11 (row 164, `queued_spawn_uses_parent_turn_binding_after_catalog_publication`):
/// When a newer catalog is published while a parent turn is already in flight
/// (before its `task` call runs), the spawned child resolves under the parent
/// turn's pinned catalog binding rather than silently switching to the newer
/// catalog's prompt/definition.
#[tokio::test]
async fn pending_spawn_uses_parent_turn_binding_after_catalog_publication() {
    let mut h = Harness::new().await;
    let make_pkg = |prompt: &str| {
        hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
            "hya/multi-agent-tests-quick",
            vec![
                hya_bundle::SourceFile::new("prompts/quick.md", prompt.as_bytes().to_vec()),
                hya_bundle::SourceFile::new(
                    "bundle.yaml",
                    b"kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/multi-agent-tests-quick\n  version: 0.0.0\n  publisher: hya-tests\nagents:\n  - id: quick\n    role: subagent\n    prompt: prompts/quick.md\n"
                        .to_vec(),
                ),
            ],
        ))
        .unwrap()
    };
    h.publish_packages(&[make_pkg("OLD_CATALOG_CHILD_PROMPT")]);

    let gate = Arc::new(Gate::default());
    let hold_lead = Arc::new(Gate::default());
    let child_marker = h.provider.script(vec![Round::unfinished("child idle")]);
    let lead = h
        .lead_turn(vec![
            Round::tool(
                "task",
                json!({
                    "description": "pinned binding check",
                    "prompt": child_marker,
                    "subagent_type": "quick",
                    "model": "fake",
                }),
            )
            .gated(gate.clone()),
            Round::text("lead done").gated(hold_lead.clone()),
        ])
        .await;
    gate.arrived().await;
    // Publish a new catalog while the parent turn is in flight (bound to v1).
    h.publish_packages(&[make_pkg("NEW_CATALOG_CHILD_PROMPT")]);
    let mut rx = h.provider.requests.subscribe();
    gate.release();
    hold_lead.arrived().await;

    let child = members(&h.engine.read_projection(h.root).await.unwrap())
        .pop()
        .unwrap()
        .child
        .unwrap();
    let req = request_for(&mut rx, child).await;
    hold_lead.release();
    assert_eq!(lead.await.unwrap().unwrap(), hya_proto::FinishReason::Stop);
    h.shutdown().await;
    let system = req.system.as_deref().unwrap_or("");
    assert!(
        system.contains("OLD_CATALOG_CHILD_PROMPT"),
        "child spawned during parent turn must use parent's pinned catalog binding, got: {system}"
    );
    assert!(
        !system.contains("NEW_CATALOG_CHILD_PROMPT"),
        "child must NOT switch to catalog published mid-parent-turn: {system}"
    );
}
