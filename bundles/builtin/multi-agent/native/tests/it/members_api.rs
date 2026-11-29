//! Parked members driven through the members BundleApi (the path Workflow
//! stages use): activation results, refusals that leave the log untouched,
//! the ending sweep over descendants, and deduplicated mail revival.
//!
//! Moved from `crates/hya-engine/src/actor/tests.rs`, where the same cases
//! called `ResidentSupervisor::{spawn_resident_parked, activate, end_member}`
//! directly; the pause points those tests installed inside the supervisor are
//! replaced by gates in the scripted provider.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use hya_engine::{ApiMethod, SessionEngine};
use hya_multi_agent::model::{ChannelKind, Fact};
use hya_proto::SessionId;
use serde_json::{Value, json};

use crate::support::lifecycle::{Gate, Harness, Round, output};
use crate::support::{active_members, api, facts, team};

const BUNDLE: &str = "hya/multi-agent";

/// `POST /members/spawn` under `session`: a parked `hya-task` member.
async fn park(engine: &SessionEngine, session: SessionId, caller: &str) -> (SessionId, String) {
    let (status, body) = api(
        engine,
        BUNDLE,
        ApiMethod::Post,
        session,
        "/members/spawn",
        json!({"caller": caller, "agent": "hya-task", "label": "stage"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    (
        body["session"].as_str().unwrap().parse().unwrap(),
        body["handle"].as_str().unwrap().to_owned(),
    )
}

async fn activate(
    engine: Arc<SessionEngine>,
    root: SessionId,
    member: SessionId,
    directive: String,
) -> (u16, Value) {
    api(
        &engine,
        BUNDLE,
        ApiMethod::Post,
        root,
        &format!("/members/{member}/activate"),
        json!({"directive": directive}),
    )
    .await
}

async fn end(engine: &SessionEngine, session: SessionId, member: SessionId) {
    let (status, body) = api(
        engine,
        BUNDLE,
        ApiMethod::Delete,
        session,
        &format!("/members/{member}"),
        json!({}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
}

fn restarts(events: &[hya_proto::Envelope]) -> usize {
    facts(events)
        .iter()
        .filter(|fact| matches!(fact, Fact::AgentRestarted(_)))
        .count()
}

/// A parked member settles on its final answer while a concurrent activation
/// is refused; a report ends the next activation as reported and archives
/// the member; a third activation revives it once and ends as cancelled when
/// the member is ended. Every directive is recorded in the member's DM.
/// (`activation_waiter_parked_settles_reports_revives_ends_and_records_dm_history`.)
#[tokio::test]
async fn activation_settles_reports_revives_ends_and_records_dm_history() {
    let mut h = Harness::new().await;
    let (child, handle) = park(&h.engine, h.root, "hya-main").await;
    assert!(
        h.engine
            .read_projection(child)
            .await
            .unwrap()
            .session
            .messages
            .is_empty()
    );
    assert_eq!(
        team(&h.engine.read_projection(h.root).await.unwrap()).inbox_len(&handle),
        0
    );

    // 1. Settle, with a concurrent activation refused.
    let gate = Arc::new(Gate::default());
    let first = h
        .provider
        .script(vec![Round::text("ACT_0 answer").gated(gate.clone())]);
    let running = tokio::spawn(activate(
        h.engine.clone(),
        h.root,
        child,
        format!("ACT_0 {first}"),
    ));
    gate.arrived().await;
    let (refused, body) = activate(h.engine.clone(), h.root, child, "bad".into()).await;
    assert_ne!(refused, 200, "{body}");
    assert_eq!(
        team(&h.engine.read_projection(h.root).await.unwrap()).inbox_len(&handle),
        1
    );
    gate.release();
    let (status, settled) = running.await.unwrap();
    assert_eq!(status, 200, "{settled}");
    assert_eq!(settled["status"], "done");
    assert!(
        settled["output_text"]
            .as_str()
            .unwrap()
            .contains("ACT_0 answer"),
        "{settled}"
    );

    // 2. A report ends the activation as reported and releases the claim.
    let second = h.provider.script(vec![Round::tool(
        "report",
        json!({"result": "terminal evidence"}),
    )]);
    let (status, reported) =
        activate(h.engine.clone(), h.root, child, format!("ACT_1 {second}")).await;
    assert_eq!(status, 200, "{reported}");
    assert_eq!(
        (
            reported["status"].as_str(),
            reported["output_text"].as_str()
        ),
        (Some("done"), Some("terminal evidence"))
    );
    h.archived(&handle).await;
    assert!(active_members(h.engine.store()).await.is_empty());

    // 3. Activating the archived member revives it; ending it cancels the activation.
    let gate = Arc::new(Gate::default());
    let third = h
        .provider
        .script(vec![Round::text("never").stream_gated(gate.clone())]);
    let running = tokio::spawn(activate(
        h.engine.clone(),
        h.root,
        child,
        format!("ACT_2 {third}"),
    ));
    gate.arrived().await;
    end(&h.engine, h.root, child).await;
    gate.release();
    let (status, ended) = running.await.unwrap();
    assert_eq!(status, 200, "{ended}");
    assert_eq!(ended["status"], "cancelled", "{ended}");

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
    let (status, history) = api(
        &h.engine,
        "hya/agent-channels",
        ApiMethod::Get,
        h.root,
        &format!("/channels/{dm}/messages"),
        json!({}),
    )
    .await;
    assert_eq!(status, 200, "{history}");
    // The history lists the most recent message first.
    let directives: Vec<_> = history["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .filter_map(|message| message["body"].as_str())
        .filter(|body| body.starts_with("ACT_"))
        .map(|body| body.split(' ').next().unwrap().to_owned())
        .collect();
    let events = h.engine.replay(h.root).await.unwrap();
    h.shutdown().await;
    assert_eq!(directives, ["ACT_0", "ACT_1", "ACT_2"]);
    assert_eq!(restarts(&events), 1);
}

/// A blank directive is refused without a write. (`activation_rejects_blank_revives_across_lock_race_and_rejects_roster_orphan`,
/// part 1.)
#[tokio::test]
async fn blank_activation_is_refused_without_a_write() {
    let mut h = Harness::new().await;
    let (child, _) = park(&h.engine, h.root, "hya-main").await;
    let before = h.engine.replay(h.root).await.unwrap();
    let (status, body) = activate(h.engine.clone(), h.root, child, " \n\t ".into()).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(h.engine.replay(h.root).await.unwrap(), before);
    h.shutdown().await;
}

/// Ending a member ends its descendants first and leaves its sibling live.
/// (`ending_fences_parent_sweeps_descendants_racing_spawn_and_roster_orphans`, part 1.)
#[tokio::test]
async fn ending_archives_descendants_before_the_member_and_keeps_siblings() {
    let mut h = Harness::new().await;
    let (stage, stage_h) = park(&h.engine, h.root, "hya-main").await;
    let (_, desc_h) = park(&h.engine, stage, "hya-task").await;
    let (other, _) = park(&h.engine, h.root, "hya-main").await;
    end(&h.engine, h.root, stage).await;
    let active = active_members(h.engine.store()).await;
    let archived: Vec<String> = facts(&h.engine.replay(h.root).await.unwrap())
        .into_iter()
        .filter_map(|fact| match fact {
            Fact::AgentArchived(archived) => Some(archived.handle),
            _ => None,
        })
        .collect();
    h.shutdown().await;
    assert_eq!(active, [other]);
    assert_eq!(archived, [desc_h, stage_h]);
}

/// Two concurrent mails to an archived member revive it once and both land
/// in its inbox. (`concurrent_mail_revives_deduplicate_and_preserve_fast_archive`,
/// part 1; the race is no longer pinned to the registration point.)
#[tokio::test]
async fn concurrent_mail_revives_an_archived_member_once() {
    let mut h = Harness::new().await;
    let (child, handle) = h.spawn(vec![Round::unfinished("first idle")]).await;
    h.idle(child, &handle).await;
    output(&h.tool("archive", json!({"target": handle})).await);
    h.archived(&handle).await;
    let before = team(&h.engine.read_projection(h.root).await.unwrap()).inbox_len(&handle);
    let restarted_before = restarts(&h.engine.replay(h.root).await.unwrap());

    let a = h.provider.script(vec![Round::unfinished("a idle")]);
    let b = h.provider.script(vec![Round::unfinished("b idle")]);
    let (first, second) = tokio::join!(h.mail(&handle, a), h.mail(&handle, b));
    first.unwrap();
    second.unwrap();
    h.idle(child, &handle).await;
    let state = team(&h.engine.read_projection(h.root).await.unwrap());
    let restarted = restarts(&h.engine.replay(h.root).await.unwrap()) - restarted_before;
    let active = active_members(h.engine.store()).await;
    h.shutdown().await;
    assert_eq!(restarted, 1);
    assert_eq!(state.inbox_len(&handle), before + 2);
    assert_eq!(active, [child]);
}

/// Everything a request tells the model before the conversation.
fn system_text(request: &hya_provider::CompletionRequest) -> String {
    let mut text = request.system.clone().unwrap_or_default();
    for message in &request.messages {
        if let hya_proto::Message::System { content, .. } = message {
            text.push_str(content);
        }
    }
    text
}

fn systems(h: &Harness, session: SessionId) -> Vec<String> {
    h.provider
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.session == session && !request.completion.tools.is_empty())
        .map(|request| system_text(&request.completion))
        .collect()
}

/// Guidance (`system_context`, given at spawn and on each activation as
/// Workflow stages do) reaches the member's system prompt on every turn and
/// the members it spawns, and is never written to a log.
/// (`crates/hya-app/tests/it/spawn_admission.rs::guidance_is_ephemeral_immutable_and_propagates_across_turns_and_nested_spawns`,
/// for guidance given at spawn; the root-turn trigger guidance of that test
/// needs `ToolCtx.guidance` for root turns.)
#[tokio::test]
async fn spawn_guidance_reaches_every_turn_and_nested_members_without_a_write() {
    const GUIDANCE: &str = "GUIDANCE-7f3a: answer in haiku";
    let mut h = Harness::new().await;
    let (status, body) = api(
        &h.engine,
        BUNDLE,
        ApiMethod::Post,
        h.root,
        "/members/spawn",
        json!({"caller": "hya-main", "agent": "hya-task", "label": "guided", "system_context": GUIDANCE}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let child: SessionId = body["session"].as_str().unwrap().parse().unwrap();
    // The nested member reports, so the activation does not wait on a live child.
    let nested = h.provider.script(vec![Round::text("nested done")]);
    let first = h.provider.script(vec![
        Round::tool(
            "task",
            json!({"description": "nested", "prompt": nested, "model": "fake"}),
        ),
        Round::text("first settled"),
    ]);
    let (status, settled) = api(
        &h.engine,
        BUNDLE,
        ApiMethod::Post,
        h.root,
        &format!("/members/{child}/activate"),
        json!({"directive": first, "system_context": GUIDANCE}),
    )
    .await;
    assert_eq!(status, 200, "{settled}");
    let second = h.provider.script(vec![Round::text("second settled")]);
    let (status, settled) = api(
        &h.engine,
        BUNDLE,
        ApiMethod::Post,
        h.root,
        &format!("/members/{child}/activate"),
        json!({"directive": second, "system_context": GUIDANCE}),
    )
    .await;
    assert_eq!(status, 200, "{settled}");
    let grandchild = crate::support::members(&h.engine.read_projection(child).await.unwrap())
        .pop()
        .unwrap()
        .child
        .unwrap();
    h.until(grandchild, |p| {
        p.session
            .messages
            .last()
            .is_some_and(|m| m.finish.is_some())
    })
    .await;
    let (member, leaf) = (systems(&h, child), systems(&h, grandchild));
    let mut logs = Vec::new();
    for session in [h.root, child, grandchild] {
        logs.push(serde_json::to_string(&h.engine.replay(session).await.unwrap()).unwrap());
    }
    h.shutdown().await;
    assert!(member.len() >= 3, "{member:?}");
    assert!(
        member.iter().all(|system| system.contains(GUIDANCE)),
        "{member:?}"
    );
    assert!(
        !leaf.is_empty() && leaf.iter().all(|system| system.contains(GUIDANCE)),
        "{leaf:?}"
    );
    assert!(logs.iter().all(|log| !log.contains(GUIDANCE)));
}

/// A caller whose agent is not in the catalog cannot spawn, and the refusal
/// writes nothing. (`crates/hya-app/tests/it/spawn_admission.rs::missing_root_definition_fails_before_admission_for_resident_batch`.)
#[tokio::test]
async fn a_caller_without_a_catalog_definition_cannot_spawn() {
    let mut h = Harness::new().await;
    let ghost = h
        .engine
        .create(hya_engine::CreateSession {
            parent: None,
            agent: hya_proto::AgentName::new("ghost-root"),
            model: hya_proto::ModelRef::new("fake"),
            workdir: h.dir.to_string_lossy().into_owned(),
            project: None,
            kind: hya_proto::SessionKind::Project,
        })
        .await
        .unwrap();
    let before = h.engine.replay(ghost).await.unwrap();
    let sessions = h.engine.store().list_sessions().await.unwrap().len();
    let (status, body) = api(
        &h.engine,
        BUNDLE,
        ApiMethod::Post,
        ghost,
        "/members/spawn",
        json!({"caller": "ghost-root", "agent": "hya-task", "label": "res"}),
    )
    .await;
    assert_ne!(status, 200, "{body}");
    assert_eq!(h.engine.replay(ghost).await.unwrap(), before);
    assert_eq!(
        h.engine.store().list_sessions().await.unwrap().len(),
        sessions
    );
    assert!(active_members(h.engine.store()).await.is_empty());
    h.shutdown().await;
}

/// Deliverable 3: `POST /members/spawn` derives the caller principal from the
/// session's bound agent metadata and rejects spoofed `caller` strings in the
/// request body.
#[tokio::test]
async fn members_spawn_rejects_spoofed_caller_principal() {
    let mut h = Harness::new().await;
    let scout = h
        .engine
        .create(hya_engine::CreateSession {
            parent: Some(h.root),
            agent: hya_proto::AgentName::new("hya-scout"),
            model: hya_proto::ModelRef::new("fake"),
            workdir: h.dir.to_string_lossy().into_owned(),
            project: None,
            kind: hya_proto::SessionKind::Project,
        })
        .await
        .unwrap();
    let (status, body) = api(
        &h.engine,
        BUNDLE,
        ApiMethod::Post,
        scout,
        "/members/spawn",
        json!({"caller": "hya-main", "agent": "hya-task", "label": "spoofed"}),
    )
    .await;
    assert_eq!(status, 403, "spoofed caller must be denied: {body}");
    assert_eq!(body["error"]["code"], "permission_denied", "{body}");
    assert!(active_members(h.engine.store()).await.is_empty());
    h.shutdown().await;
}

/// Gap 1 (row 116, `activation_rejects_blank_revives_across_lock_race_and_rejects_roster_orphan`):
/// Archive racing activation revives cleanly and completes activation; a
/// concurrent roster orphan (external claim with no live slot) rejects
/// activation without committing extra mail.
#[tokio::test]
async fn activation_revives_across_archive_race_and_rejects_roster_orphan() {
    let mut h = Harness::new().await;
    let (child, handle) = park(&h.engine, h.root, "hya-main").await;

    // 1. Archive racing activation: end_member archives while activate revives and settles.
    let marker = h.provider.script(vec![Round::unfinished("RACE_SETTLED")]);
    let ((), activated) = tokio::join!(
        end(&h.engine, h.root, child),
        activate(h.engine.clone(), h.root, child, format!("RACE {marker}"))
    );
    // Whether activation ran before or after archive, issuing a follow-up activation
    // after archive revives cleanly and settles with no lost work.
    if activated.0 != 200 {
        let retry_marker = h.provider.script(vec![Round::unfinished("RACE_REVIVED")]);
        let (status, body) = activate(
            h.engine.clone(),
            h.root,
            child,
            format!("RACE2 {retry_marker}"),
        )
        .await;
        assert_eq!(
            status, 200,
            "activation after archive race must revive cleanly: {body}"
        );
    }
    end(&h.engine, h.root, child).await;
    // Wait for every lead quiesced synthesis turn triggered by archiving `child`
    // to finish before snapshotting `h.root` for the orphan check.
    let archived_count = facts(&h.engine.replay(h.root).await.unwrap())
        .into_iter()
        .filter(|fact| matches!(fact, Fact::AgentArchived(_)))
        .count();
    h.until(h.root, |p| {
        let messages = &p.session.messages;
        let is_quiesced = |m: &hya_proto::MessageProjection| {
            m.role == hya_proto::Role::User
                && m.parts.iter().any(|part| {
                    matches!(
                        part,
                        hya_proto::PartProjection::Text { text, .. }
                            if text.contains("TEAM QUIESCED")
                    )
                })
        };
        let quiesced_positions: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter_map(|(i, m)| is_quiesced(m).then_some(i))
            .collect();
        let Some(&last_q) = quiesced_positions.last() else {
            return false;
        };
        quiesced_positions.len() >= archived_count
            && messages[last_q + 1..]
                .iter()
                .any(|m| m.role == hya_proto::Role::Assistant && m.finish.is_some())
            && crate::support::team(p)
                .roster
                .get("main")
                .is_none_or(|entry| entry.status == hya_multi_agent::model::RosterStatus::Idle)
    })
    .await;
    tokio::time::timeout(crate::support::lifecycle::BOUND, async {
        while h.engine.turn_active(h.root) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("lead quiesced synthesis did not finish");

    // 2. External roster orphan (member back on roster with foreign claim and no live episode):
    // activation must reject without appending new mail.
    let foreign_owner = hya_proto::OwnerRunId::new();
    let meta = json!({
        "root_session_id": h.root.to_string(),
        "holder": BUNDLE,
    });
    let foreign_lease = h
        .engine
        .store()
        .acquire_bundle_claim(
            hya_proto::SESSION_FENCE_CLAIMS,
            &child.to_string(),
            &foreign_owner.as_uuid().to_string(),
            None,
            Some(&meta),
        )
        .await
        .unwrap();
    h.engine
        .store()
        .append_event(
            h.root,
            &Fact::AgentRestarted(hya_multi_agent::model::AgentRestarted {
                handle: handle.clone(),
                child,
                epoch: hya_proto::ActorEpoch::from_storage(foreign_lease.epoch),
            })
            .into_event(h.root),
        )
        .await
        .unwrap();
    let before_orphan = h.engine.replay(h.root).await.unwrap();
    let (status, body) = activate(h.engine.clone(), h.root, child, "must not commit".into()).await;
    assert_ne!(status, 200, "roster orphan must reject activation: {body}");
    assert_eq!(
        h.engine.replay(h.root).await.unwrap(),
        before_orphan,
        "rejected orphan activation must not write mail"
    );
    h.engine
        .store()
        .release_bundle_claim(&foreign_lease)
        .await
        .unwrap();
    h.shutdown().await;
}

/// Gap 4 (row 120, `ending_fences_parent_sweeps_descendants_racing_spawn_and_roster_orphans`):
/// Child creation racing parent subtree teardown either fails against the ended
/// parent or is swept and archived before teardown returns, leaving zero active
/// claims in the ended subtree.
#[tokio::test]
async fn child_spawn_racing_parent_subtree_teardown_leaves_zero_live_descendants() {
    let mut h = Harness::new().await;
    let (parent, parent_handle) = park(&h.engine, h.root, "hya-main").await;
    let (sibling, _sibling_handle) = park(&h.engine, h.root, "hya-main").await;

    // Start an activation on `parent` gated mid-turn so we can race a nested
    // child spawn against `end_member(parent)`.
    let gate = Arc::new(crate::support::lifecycle::Gate::default());
    let marker = h
        .provider
        .script(vec![Round::unfinished("parent busy").gated(gate.clone())]);
    let parent_act = tokio::spawn(activate(
        h.engine.clone(),
        h.root,
        parent,
        format!("RUN_PARENT {marker}"),
    ));
    gate.arrived().await;

    // Race `end_member(parent)` with a child spawn under `parent`.
    let spawn_race = tokio::spawn({
        let engine = h.engine.clone();
        async move {
            api(
                &engine,
                BUNDLE,
                ApiMethod::Post,
                parent,
                "/members/spawn",
                json!({"agent": "hya-task", "label": "racing-child"}),
            )
            .await
        }
    });
    let teardown = tokio::spawn({
        let engine = h.engine.clone();
        async move {
            end(&engine, h.root, parent).await;
        }
    });
    gate.release();
    teardown.await.unwrap();
    let _ = spawn_race.await.unwrap();
    let _ = parent_act.await.unwrap();

    // Teardown and spawn serialize on the per-root write lock: either the spawn
    // committed first and teardown swept it, or teardown ended the parent first
    // and the spawn was refused. Either way zero descendants may remain live.
    let final_state = crate::support::team(&h.engine.read_projection(h.root).await.unwrap());
    let active = active_members(h.engine.store()).await;
    h.shutdown().await;
    assert!(
        !final_state.roster.contains_key(&parent_handle),
        "parent must be archived: {final_state:?}"
    );
    assert!(
        !final_state
            .roster
            .keys()
            .any(|path| path.starts_with(&format!("{parent_handle}/"))),
        "no descendants of ended parent may remain live: {final_state:?}"
    );
    assert_eq!(active, [sibling], "only unrelated sibling stays active");
}

/// Gap 8 (row 132, `stage_activation_keeps_one_supervisor_subscription`):
/// Activating a parked member opens zero additional event-bus subscriptions;
/// only the supervisor's single startup subscription exists while the turn runs.
#[tokio::test]
async fn stage_activation_keeps_one_supervisor_subscription() {
    let mut h = Harness::new().await;
    let subs_before = h.engine.bus().receiver_count();
    let (child, _handle) = park(&h.engine, h.root, "hya-main").await;
    let gate = Arc::new(crate::support::lifecycle::Gate::default());
    let marker = h
        .provider
        .script(vec![Round::unfinished("hello").gated(gate.clone())]);
    let task = tokio::spawn(activate(
        h.engine.clone(),
        h.root,
        child,
        format!("Answer with hello. {marker}"),
    ));
    gate.arrived().await;
    let subs_during = h.engine.bus().receiver_count();
    gate.release();
    let (status, body) = task.await.unwrap();
    h.shutdown().await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "done", "{body}");
    assert_eq!(
        subs_during, subs_before,
        "activation must not open per-turn bus subscriptions"
    );
}
