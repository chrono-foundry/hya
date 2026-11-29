//! Supervisor behaviour the deleted core tests pinned (CHR-43 gaps), on the
//! in-memory host.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use hya_proto::{
    ActorClaim, ActorEpoch, AgentName, FinishCause, FinishReason, ModelRef, OwnerRunId, SessionId,
};
use hya_runtime_abi::{NativeHook as _, NativeSessionLifecycleInput};

use crate::governor::SubagentLimits;
use crate::hooks::MultiAgentHooks;
use crate::model::{Fact, RosterStatus, TeamState};
use crate::supervisor::{MemberSpec, Supervisor};
use crate::testkit::{FakeHost, Script};

async fn started(host: &Arc<FakeHost>) -> Arc<Supervisor> {
    let supervisor = Supervisor::new();
    supervisor
        .start(
            Arc::clone(host) as Arc<dyn hya_runtime_abi::HostRuntime>,
            SubagentLimits::default(),
            crate::DEFAULT_HANDOFF_MAX_TOKENS,
        )
        .await
        .unwrap();
    supervisor
}

fn spec(directive: &str) -> MemberSpec {
    MemberSpec {
        agent: AgentName::new("hya-task"),
        model: ModelRef::new("fake/model"),
        directive: directive.to_owned(),
        deliver: true,
        subagent_type: "hya-task".to_owned(),
        description: "look".to_owned(),
        tool_call: None,
        guidance: None,
        route: None,
        system: None,
    }
}

fn team(host: &FakeHost, root: SessionId) -> TeamState {
    TeamState::of(&host.fold(root)).unwrap()
}

/// Recovering a member a second time (another crash before its episode
/// ran) writes nothing: the first recovery closed its interrupted work, so
/// the second only takes the claim over.
/// (`queued_resident_resumes_running_aborts_and_repeat_recovery_is_idempotent`.)
#[tokio::test]
async fn repeating_recovery_takes_the_claim_over_and_writes_nothing() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let first = started(&host).await;
    let member = first
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    let spawned = host.claim_of(member.session).unwrap();
    std::mem::forget(first);
    host.restart();

    let second = started(&host).await;
    let recovered_root = host.fold(root);
    let recovered_member = host.fold(member.session);
    let entry = &team(&host, root).roster[&member.handle];
    assert_eq!(entry.status, RosterStatus::Failed);
    assert!(entry.resident_work.is_none());
    assert_eq!(
        recovered_member.session.messages.last().unwrap().finish,
        Some(FinishReason::Cancelled)
    );
    let recovered = host.claim_of(member.session).unwrap();
    assert_eq!(recovered.epoch, spawned.epoch + 1);
    // Another crash before `runtime.restored` started the episode.
    std::mem::forget(second);
    host.restart();

    let third = started(&host).await;
    assert_eq!(
        host.claim_of(member.session).unwrap().epoch,
        recovered.epoch + 1,
        "the second recovery takes the claim over again"
    );
    assert_eq!(host.fold(root), recovered_root);
    assert_eq!(host.fold(member.session), recovered_member);
    let failures = hya_runtime_abi::HostSessionStore::read_events(host.as_ref(), root, None, None)
        .await
        .unwrap()
        .iter()
        .filter(|envelope| {
            matches!(
                Fact::from_event(&envelope.event),
                Some((_, Fact::AgentActivityChanged(change)))
                    if change.status == RosterStatus::Failed
            )
        })
        .count();
    assert_eq!(failures, 1, "one recovery failure status");
    MultiAgentHooks::new(Arc::clone(&third))
        .runtime_restored()
        .await
        .unwrap();
    assert_eq!(third.episode_count(), 1);
    third.stop(FinishCause::Shutdown).await;
}

/// Handle reservations end with the admission: a committed spawn and a
/// spawn whose registration write is refused both leave none behind.
/// (`member_name_reservations_release_on_commit_cancel_and_store_failure`;
/// the cancelled reservation is `tests::handle_namer_mints_unique_leaves_and_releases_reservations`.)
#[tokio::test]
async fn handle_reservations_release_on_commit_and_on_a_refused_registration() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    assert_eq!(supervisor.namer.reserved_count(root), 0);
    assert!(team(&host, root).roster.contains_key(&member.handle));

    // A caller whose claim the store no longer holds: the fenced
    // registration write is refused after the names were reserved.
    let stale = ActorClaim {
        actor_id: root,
        epoch: ActorEpoch::INITIAL,
        owner_run_id: OwnerRunId::new(),
    };
    let before = team(&host, root);
    let refused = supervisor
        .spawn_members(root, Some(stale), vec![spec("refused")])
        .await
        .unwrap_err();
    assert!(
        matches!(refused, hya_runtime_abi::HostError::StaleClaim(_)),
        "{refused}"
    );
    assert_eq!(supervisor.namer.reserved_count(root), 0);
    assert_eq!(team(&host, root).roster, before.roster);
    host.script(
        member.session,
        Script {
            text: "partial".into(),
            finish: FinishReason::Length,
        },
    );
    supervisor.stop(FinishCause::Shutdown).await;
}

/// A recorded stall is forgotten when its caller session ends or the
/// member's episode ends; a stall of a superseded claim is not recorded.
/// (`wait_stalls_forget_ended_episodes_deleted_callers_and_reject_late_or_revived`.)
#[tokio::test]
async fn wait_stalls_forget_ended_callers_and_episodes_and_refuse_a_stale_claim() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let caller = host.root("build");
    let supervisor = started(&host).await;
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    host.script(
        member.session,
        Script {
            text: "partial".into(),
            finish: FinishReason::Length,
        },
    );
    host.until("the member idles", || {
        team(&host, root)
            .roster
            .get(&member.handle)
            .is_some_and(|entry| entry.status == RosterStatus::Idle)
    })
    .await;
    let claim = supervisor.member_claim(member.session).unwrap();

    supervisor.record_wait_stall(caller, claim, None);
    supervisor.record_wait_stall(root, claim, None);
    hooks
        .session_end(NativeSessionLifecycleInput { session: caller })
        .await
        .unwrap();
    assert!(!supervisor.wait_stall_reported(caller, claim, None));
    assert!(supervisor.wait_stall_reported(root, claim, None));

    supervisor
        .archive_member(root, &member.handle, "")
        .await
        .unwrap();
    assert!(!supervisor.wait_stall_reported(root, claim, None));
    supervisor.record_wait_stall(root, claim, None);
    assert!(
        !supervisor.wait_stall_reported(root, claim, None),
        "an ended episode's stall is not recorded"
    );

    let (live, sent) = supervisor
        .revive(root, &member.handle, None, None)
        .await
        .unwrap();
    assert!(live && sent.is_none());
    let revived = supervisor.member_claim(member.session).unwrap();
    assert_ne!(revived, claim);
    supervisor.record_wait_stall(root, claim, None);
    assert!(!supervisor.wait_stall_reported(root, claim, None));
    assert!(!supervisor.wait_stall_reported(root, revived, None));
    supervisor.stop(FinishCause::Shutdown).await;
}

/// A restore turn the host admits on the lead before `runtime.restored`
/// creates its team is still watched: its end owes the lead a turn, as the
/// end of a restore turn admitted after the team formed does.
/// (`resident_lifecycle::restore_prompt_precedes_queued_recovered_main_work`
/// lost its wake when the admission came first.)
#[tokio::test]
async fn a_restore_turn_admitted_before_its_team_formed_wakes_the_lead_when_it_ends() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let first = started(&host).await;
    let member = first
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    // A length-cut answer delivers nothing: the member stays live and idle.
    host.script(
        member.session,
        Script {
            text: "still working".into(),
            finish: FinishReason::Length,
        },
    );
    host.until("the member is idle", || {
        team(&host, root)
            .roster
            .get(&member.handle)
            .is_some_and(|entry| entry.status == RosterStatus::Idle)
    })
    .await;
    std::mem::forget(first);
    host.restart();

    let second = started(&host).await;
    let before = host.turns.lock().unwrap().len();
    host.running.lock().unwrap().insert(root);
    second.on_turn_admitted(root, None);
    MultiAgentHooks::new(Arc::clone(&second))
        .runtime_restored()
        .await
        .unwrap();
    host.running.lock().unwrap().remove(&root);
    host.until("the lead's turn after the restore turn", || {
        host.turns.lock().unwrap()[before..]
            .iter()
            .any(|turn| turn.session == root)
    })
    .await;
    second.stop(FinishCause::Shutdown).await;
}
