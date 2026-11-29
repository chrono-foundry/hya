//! Channel behaviour the deleted core tests pinned, through real member
//! turns: the published policy snapshot, a narrow bundle agent's mail and
//! report, a superseded reader's cursor write, and mail after a budget kill.
//!
//! Moved from `crates/hya-engine/tests/it/{report_and_wait,subagent_lifecycle}.rs`,
//! `crates/hya-engine/src/engine/mailbox/tests/view.rs` and
//! `crates/hya-engine/src/engine/session_hooks_registration_tests.rs`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::sync::Arc;

use hya_agent_channels::AgentChannelsService;
use hya_multi_agent::model::{ArchiveReason, MailFact};
use hya_proto::{ActorClaim, ActorEpoch, FinishReason, PartProjection, SessionId, ToolPartState};
use hya_provider_test_support::FakeStep;
use serde_json::{Value, json};

use crate::support::lifecycle::{Gate, Harness, Round, isolated_config_in, output};
use crate::support::{delivered, send, team};

fn policy(h: &Harness, session: SessionId) -> Value {
    h.built
        .host_runtime()
        .bundle_storage()
        .get_transient_state("hya/agent-channels", session, "channel_policy")
        .unwrap()
        .expect("published channel policy")
}

/// Wait until `session` answered `text`.
async fn answered(h: &Harness, session: SessionId, text: &str) {
    h.until(session, |p| {
        p.session
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|part| matches!(part, PartProjection::Text { text: t, .. } if t == text))
    })
    .await;
}

fn package(id: &str, manifest: &str, assets: &[(&str, &str)]) -> hya_bundle::PreparedCatalog {
    let mut files = vec![hya_bundle::SourceFile::new("bundle.yaml", manifest)];
    files.extend(
        assets
            .iter()
            .map(|(path, content)| hya_bundle::SourceFile::new(*path, *content)),
    );
    hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(id, files)).unwrap()
}

/// The policy snapshot published when a member's turn is admitted holds
/// until its next admission: a catalog published meanwhile changes nothing,
/// and the next turn takes the new catalog's policy.
/// (`channel_policy_captured_snapshot_stays_pinned_across_catalog_refresh`.)
#[tokio::test]
async fn a_members_channel_policy_holds_until_its_next_turn_is_admitted() {
    let mut h = Harness::new().await;
    let (child, handle) = h.spawn(vec![Round::unfinished("first turn")]).await;
    h.idle(child, &handle).await;
    let admitted = policy(&h, child);
    assert_ne!(admitted["dm_child"].as_u64().unwrap() & 0b1_1111, 0);

    h.publish_packages(&[package(
        "restriction",
        "schema_version: 2\nkind: Bundle\nidentity: { id: acme/restrict, version: 1.0.0, publisher: acme }\nagents: [{id: reviewer, role: subagent}]\nassets: [{ id: dm, path: channels/dm.yaml }]\n",
        &[(
            "channels/dm.yaml",
            "id: dm\nkind: parent_dm\nparticipants: [{kind: role, role: child}]\ncapabilities: []\nscope: vertical\nretention: team_session\n",
        )],
    )]);
    let pinned = policy(&h, child);

    let next = h.provider.script(vec![Round::unfinished("second turn")]);
    h.mail(&handle, next).await.unwrap();
    answered(&h, child, "second turn").await;
    let refreshed = policy(&h, child);
    h.shutdown().await;
    assert_eq!(pinned, admitted);
    assert_eq!(refreshed["dm_child"], 0, "{refreshed}");
}

fn report_call(result: &str) -> Round {
    let mut round = Round::text("");
    round.steps = vec![
        FakeStep::ToolCall {
            name: "report".into(),
            input: json!({"result": result}),
        },
        FakeStep::Finish(FinishReason::ToolCalls),
    ];
    round
}

/// A bundle agent whose view allows only `grep` and `glob` still gets the
/// coordination tools: its report with unread mail is refused with the way
/// to read it, it reads its DM with the mail-only `read`, and its report
/// reaches the lead. (`narrow_bundle_member_gets_coordination_tools_reads_dm_and_reports`.)
#[tokio::test]
async fn a_narrow_bundle_member_reads_its_dm_and_reports() {
    let mut h = Harness::with_bundles(&["hya/coding-extras"]).await;
    h.publish_packages(&[package(
        "coordination",
        "schema_version: 2\nkind: Bundle\nidentity: { id: acme/coordination, version: 1.0.0, publisher: acme }\nagents:\n  - id: scout\n    role: subagent\n    resource_view: { allow: [harness:tool/grep, harness:tool/glob] }\n",
        &[],
    )]);
    let gate = Arc::new(Gate::default());
    let (child, handle) = h
        .spawn_agent(
            "scout",
            vec![
                report_call("early findings").gated(gate.clone()),
                Round::tool("read", json!({"path": "channel://main?last=5"})),
                report_call("SCOUT_FINAL_REPORT"),
            ],
        )
        .await;
    gate.arrived().await;
    h.mail(&handle, "status check: where is the marker?".into())
        .await
        .unwrap();
    gate.release();
    h.archived(&handle).await;

    let root = team(&h.engine.read_projection(h.root).await.unwrap());
    let root_log = h.engine.replay(h.root).await.unwrap();
    let member = h.engine.read_projection(child).await.unwrap();
    let requests: Vec<_> = h
        .provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.session == child && !r.completion.tools.is_empty())
        .map(|r| r.completion.clone())
        .collect();
    h.shutdown().await;

    assert_eq!(root.archived[&handle].reason, ArchiveReason::Reported);
    let dm = root.dm_between("main", &handle).unwrap();
    let results: Vec<(&str, &ToolPartState)> = member
        .session
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter_map(|part| match part {
            PartProjection::Tool { name, state, .. } => Some((name.as_str(), state)),
            _ => None,
        })
        .collect();
    let ToolPartState::Error { message, .. } = results[0].1 else {
        panic!("the first report must be refused: {results:?}");
    };
    assert!(
        message.contains("unread mail")
            && message.contains(&format!("#{dm}"))
            && message.contains(&format!("read channel://{dm}")),
        "{message}"
    );
    assert_eq!(results[1].0, "read");
    assert!(
        output(results[1].1)
            .to_string()
            .contains("status check: where is the marker?"),
        "{results:?}"
    );
    assert!(
        delivered(&root_log, "main")
            .iter()
            .any(|mail| mail.body.contains("SCOUT_FINAL_REPORT")),
        "{root:?}"
    );
    let tools: BTreeSet<String> = requests[0]
        .tools
        .iter()
        .map(|schema| schema.name.as_str().to_owned())
        .collect();
    for present in [
        "grep",
        "glob",
        "report",
        "wait",
        "send",
        "list_channel",
        "read",
    ] {
        assert!(
            tools.contains(present),
            "scout lacks `{present}`: {tools:?}"
        );
    }
    for absent in ["task", "archive", "bash"] {
        assert!(!tools.contains(absent), "scout has `{absent}`: {tools:?}");
    }
}

fn consumed(events: &[hya_proto::Envelope], handle: &str) -> usize {
    events
        .iter()
        .filter(|e| {
            matches!(MailFact::from_event(&e.event), Some((_, MailFact::Consumed { handle: h, .. })) if h == handle)
        })
        .count()
}

/// A channel read under a member's superseded claim cannot advance its
/// inbox cursor; under the current claim it does.
/// (`superseded_channel_reader_cannot_advance_the_inbox_cursor`.)
#[tokio::test]
async fn a_superseded_reader_cannot_advance_the_inbox_cursor() {
    let mut h = Harness::new().await;
    let (child, handle) = h.spawn(vec![Round::unfinished("first episode")]).await;
    h.idle(child, &handle).await;
    let superseded = h.claim_epoch(child).await;
    output(&h.tool("archive", json!({"target": handle})).await);
    h.archived(&handle).await;
    // Hold the revived member inside its turn: at rest, its episode
    // acknowledges its inbox and would race the reads below.
    let gate = Arc::new(Gate::default());
    let next = h.provider.script(vec![
        Round::unfinished("second episode").gated(gate.clone()),
    ]);
    h.mail(&handle, next).await.unwrap();
    gate.arrived().await;
    let current = h.claim_epoch(child).await;
    // The member's own post leaves its inbox past its cursor.
    send(&h.engine, child, "^", "status up").await.unwrap();

    let host = h.built.host_runtime();
    let owner = host.session_store().runtime_owner_id().unwrap();
    let claim = |epoch: i64| ActorClaim {
        actor_id: child,
        epoch: ActorEpoch::from_storage(u64::try_from(epoch).unwrap()),
        owner_run_id: owner,
    };
    let dm = team(&h.engine.read_projection(h.root).await.unwrap())
        .dm_between("main", &handle)
        .unwrap()
        .to_owned();
    let before = consumed(&h.engine.replay(h.root).await.unwrap(), &handle);
    let stale = AgentChannelsService::read_channel_history(
        host.as_ref(),
        Some(claim(superseded)),
        child,
        &dm,
        Some(10),
    )
    .await;
    let after_stale = consumed(&h.engine.replay(h.root).await.unwrap(), &handle);
    let fresh = AgentChannelsService::read_channel_history(
        host.as_ref(),
        Some(claim(current)),
        child,
        &dm,
        Some(10),
    )
    .await;
    let after_fresh = consumed(&h.engine.replay(h.root).await.unwrap(), &handle);
    gate.release();
    answered(&h, child, "second episode").await;
    h.shutdown().await;
    assert!(current > superseded, "{current} > {superseded}");
    assert!(stale.is_err(), "{stale:?}");
    assert_eq!(after_stale, before);
    assert!(fresh.is_ok(), "{fresh:?}");
    assert_eq!(after_fresh, before + 1);
}

/// Mail to a member the message budget archived revives it into a new team
/// whose mail flows again: the member's mail wakes the lead.
/// (`mail_to_killed_team_waits_for_cleanup_and_restores_main`.)
#[tokio::test]
async fn mail_after_a_budget_kill_revives_the_member_and_reaches_the_lead() {
    let test = "mail_after_a_budget_kill_revives_the_member_and_reaches_the_lead";
    if isolated_config_in(
        "channel_gaps",
        test,
        &[("HYA_SUBAGENT_MESSAGE_BUDGET", "3")],
    ) {
        return;
    }
    let mut h = Harness::new().await;
    let (child, handle) = h.spawn(vec![Round::unfinished("idle")]).await;
    h.idle(child, &handle).await;
    // The directive and three sends make four mails against a budget of
    // three: the last send kills the team. A send after the kill would revive
    // the member into a new team charged for it and its reply, which the
    // fresh task and `wake main` then push over budget.
    for i in 0..3 {
        let _ = send(&h.engine, h.root, &handle, &format!("budget {i}")).await;
    }
    h.archived(&handle).await;

    let fresh = h.provider.script(vec![
        Round::tool("send", json!({"body": "wake main"})),
        Round::unfinished("fresh task done"),
    ]);
    h.mail(&handle, format!("fresh task {fresh}"))
        .await
        .expect("mail to the killed member");
    h.until(h.root, |p| {
        p.session.messages.iter().any(|m| {
            m.role == hya_proto::Role::User
                && m.parts.iter().any(
                    |part| matches!(part, PartProjection::Text { text, .. } if text.contains("wake main")),
                )
        })
    })
    .await;
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    h.shutdown().await;
    assert!(state.roster.contains_key(&handle), "{state:?}");
}

/// Tightening channel report policy on turn 1 blocks BOTH explicit `report`
/// tool calls AND automatic final-answer reporting (no stale pre-admission
/// policy allowed).
#[tokio::test]
async fn post_turn_tightened_policy_blocks_both_explicit_report_and_automatic_final_answer() {
    let mut h = Harness::new().await;
    // Publish a policy restriction BEFORE turn 1 starts so turn 1's TurnAdmit
    // publishes `dm_child: 0` (report denied) even though no policy existed
    // before admission!
    h.publish_packages(&[package(
        "deny-report",
        "schema_version: 2\nkind: Bundle\nidentity: { id: acme/deny-report, version: 1.0.0, publisher: acme }\nagents: [{id: reviewer, role: subagent}]\nassets: [{ id: dm, path: channels/dm.yaml }]\n",
        &[(
            "channels/dm.yaml",
            "id: dm\nkind: parent_dm\nparticipants: [{kind: role, role: child}]\ncapabilities: []\nscope: vertical\nretention: team_session\n",
        )],
    )]);

    // 1. Automatic final answer (`FinishReason::Stop`) must NOT report or archive.
    let (child_auto, handle_auto) = h
        .spawn(vec![Round::text("AUTOMATIC_ANSWER_MUST_NOT_REPORT")])
        .await;
    answered(&h, child_auto, "AUTOMATIC_ANSWER_MUST_NOT_REPORT").await;
    h.idle(child_auto, &handle_auto).await;
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    assert!(
        state.roster.contains_key(&handle_auto) && !state.archived.contains_key(&handle_auto),
        "tightened policy on turn 1 must prevent automatic final-answer reporting: {state:?}"
    );

    // 2. Explicit `report` tool call on turn 1 must also be denied and leave member live.
    let (child_explicit, handle_explicit) = h
        .spawn(vec![
            report_call("EXPLICIT_REPORT_MUST_FAIL"),
            Round::text("AFTER_DENIED_REPORT"),
        ])
        .await;
    answered(&h, child_explicit, "AFTER_DENIED_REPORT").await;
    h.idle(child_explicit, &handle_explicit).await;
    let child_proj = h.engine.read_projection(child_explicit).await.unwrap();
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    h.shutdown().await;
    assert!(
        state.roster.contains_key(&handle_explicit)
            && !state.archived.contains_key(&handle_explicit),
        "tightened policy on turn 1 must prevent explicit report: {state:?}"
    );
    assert!(
        child_proj
            .session
            .messages
            .iter()
            .any(|m| m.parts.iter().any(|p| matches!(
                p,
                PartProjection::Tool {
                    name,
                    state: ToolPartState::Error { message, .. },
                    ..
                } if name.as_str() == "report" && message.contains("denies report")
            ))),
        "expected denied report tool call: {:?}",
        child_proj.session.messages
    );
}

/// When `hya/agent-channels` is disabled, `hya/multi-agent` writes ZERO events
/// under the `"hya/agent-channels"` namespace across spawn, report, and lead wake.
#[tokio::test]
async fn disabling_agent_channels_writes_zero_agent_channels_namespace_events() {
    let mut h = Harness::without_channels().await;
    let (child, handle) = h.spawn(vec![Round::text("DONE_WITHOUT_CHANNELS")]).await;
    h.archived(&handle).await;
    h.until(h.root, |p| {
        p.session.messages.iter().any(|m| {
            m.role == hya_proto::Role::User
                && m.parts.iter().any(|part| {
                    matches!(
                        part,
                        PartProjection::Text { text, .. } if text.contains("DONE_WITHOUT_CHANNELS")
                    )
                })
        })
    })
    .await;
    let root_events = h.engine.replay(h.root).await.unwrap();
    let child_events = h.engine.replay(child).await.unwrap();
    h.shutdown().await;
    for (label, events) in [("root", root_events), ("child", child_events)] {
        assert!(
            !events.iter().any(|e| matches!(
                &e.event,
                hya_proto::Event::Extension { bundle, .. } if bundle == "hya/agent-channels"
            )),
            "found forbidden hya/agent-channels event on {label} with channels disabled: {events:?}"
        );
    }
}
