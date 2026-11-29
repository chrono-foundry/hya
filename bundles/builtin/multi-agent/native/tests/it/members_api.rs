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
