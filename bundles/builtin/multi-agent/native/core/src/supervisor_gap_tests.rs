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

/// Per-root sharded supervisor write locks allow independent roots to acquire
/// their write locks concurrently without blocking each other, while serializing
/// writes for the same root.
#[tokio::test]
async fn per_root_write_locks_do_not_block_independent_roots() {
    let host = FakeHost::new();
    let root_a = host.root("build");
    let root_b = host.root("build");
    let supervisor = started(&host).await;

    let guard_a = supervisor.lock_root_write(root_a).await;
    // Different root acquires immediately while `root_a` is held.
    let guard_b = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        supervisor.lock_root_write(root_b),
    )
    .await
    .expect("independent root must not be blocked by another root's write lock");
    drop(guard_b);

    // Same root waits until `guard_a` is released.
    let mut second_a = Box::pin(supervisor.lock_root_write(root_a));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), &mut second_a)
            .await
            .is_err(),
        "same root must serialize"
    );
    drop(guard_a);
    let _acquired = tokio::time::timeout(std::time::Duration::from_millis(200), second_a)
        .await
        .expect("same root acquires once first guard drops");

    supervisor.stop(FinishCause::Shutdown).await;
}

/// Corrupt or unreadable channel policy fails closed (`report_allowed == false`,
/// optional wake denied), while deliberately absent policy (channels disabled)
/// still allows reporting.
#[test]
fn corrupt_or_unreadable_policy_fails_closed_while_absent_allows_report() {
    use crate::contract::CHANNEL_POLICY_KEY;
    use crate::model::CHANNELS_BUNDLE_ID;
    use crate::supervisor::PolicyState;
    use hya_runtime_abi::HostRuntime as _;

    let host = FakeHost::new();
    let session = host.root("build");

    // Absent (e.g. `agent-channels` disabled) -> Absent -> allowed.
    assert_eq!(
        crate::supervisor::inbox::policy(host.as_ref(), session),
        PolicyState::Absent
    );
    assert!(crate::supervisor::inbox::report_allowed(
        PolicyState::Absent
    ));

    // Corrupt JSON stored under CHANNEL_POLICY_KEY -> Corrupt -> fails closed.
    host.bundle_storage()
        .set_transient_state(
            CHANNELS_BUNDLE_ID,
            session,
            CHANNEL_POLICY_KEY,
            Some(serde_json::json!({"dm_child": "not-a-byte", "unexpected": 1})),
        )
        .unwrap();
    assert_eq!(
        crate::supervisor::inbox::policy(host.as_ref(), session),
        PolicyState::Corrupt
    );
    assert!(!crate::supervisor::inbox::report_allowed(
        PolicyState::Corrupt
    ));

    // Valid snapshot with report bit cleared -> Snapshot -> denied.
    host.bundle_storage()
        .set_transient_state(
            CHANNELS_BUNDLE_ID,
            session,
            CHANNEL_POLICY_KEY,
            Some(serde_json::json!({
                "unit_leader": 0,
                "unit_member": 0,
                "dm_parent": 0,
                "dm_child": 0,
            })),
        )
        .unwrap();
    let state = crate::supervisor::inbox::policy(host.as_ref(), session);
    assert!(matches!(state, PolicyState::Snapshot(_)));
    assert!(!crate::supervisor::inbox::report_allowed(state));
}

/// Per-member recovery isolation: when one recovered member fails to install
/// during `start_recovered()`, remaining healthy recovered members STILL install
/// AND the failed entry stays preserved in `recovered` for a later retry.
#[tokio::test]
async fn start_recovered_isolates_per_member_errors_and_preserves_pending_entries() {
    use hya_runtime_abi::{HostError, HostSessionStore};

    struct FailOneRoot {
        inner: Arc<FakeHost>,
        fail_root: SessionId,
        armed: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl HostSessionStore for FailOneRoot {
        async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
            self.inner.session_exists(session).await
        }
        async fn read_events(
            &self,
            session: SessionId,
            after_seq: Option<hya_proto::EventSeq>,
            limit: Option<usize>,
        ) -> Result<Vec<hya_proto::Envelope>, HostError> {
            self.inner.read_events(session, after_seq, limit).await
        }
        async fn append_events(
            &self,
            session: SessionId,
            claim: Option<hya_proto::ActorClaim>,
            events: Vec<hya_proto::Event>,
        ) -> Result<Vec<hya_proto::Envelope>, HostError> {
            self.inner.append_events(session, claim, events).await
        }
        async fn append_extension_event(
            &self,
            session: SessionId,
            bundle: &str,
            kind: &str,
            payload: serde_json::Value,
            claim: Option<hya_proto::ActorClaim>,
        ) -> Result<hya_proto::Envelope, HostError> {
            self.inner
                .append_extension_event(session, bundle, kind, payload, claim)
                .await
        }
        async fn read_projection(
            &self,
            session: SessionId,
        ) -> Result<Arc<hya_proto::Projection>, HostError> {
            if session == self.fail_root && self.armed.load(Ordering::SeqCst) {
                return Err(HostError::Storage(
                    "injected read failure for root_a".into(),
                ));
            }
            self.inner.read_projection(session).await
        }
        async fn read_extension_state(
            &self,
            session: SessionId,
            bundle: &str,
        ) -> Result<Option<serde_json::Value>, HostError> {
            Ok(self
                .read_projection(session)
                .await?
                .extensions
                .get(bundle)
                .cloned())
        }
        async fn session_metadata(
            &self,
            session: SessionId,
        ) -> Result<Option<hya_runtime_abi::SessionSummaryMeta>, HostError> {
            self.inner.session_metadata(session).await
        }
        async fn list_sessions(
            &self,
            filter: hya_runtime_abi::SessionListFilter,
        ) -> Result<Vec<hya_runtime_abi::SessionSummaryMeta>, HostError> {
            self.inner.list_sessions(filter).await
        }
        async fn append_batch(
            &self,
            batch: hya_runtime_abi::AppendBatch,
        ) -> Result<hya_runtime_abi::AppendedBatch, HostError> {
            self.inner.append_batch(batch).await
        }
        fn runtime_owner_id(&self) -> Option<hya_proto::OwnerRunId> {
            self.inner.runtime_owner_id()
        }
    }

    impl hya_runtime_abi::HostRuntime for FailOneRoot {
        fn session_store(&self) -> &dyn HostSessionStore {
            self
        }
        fn bundle_storage(&self) -> &dyn hya_runtime_abi::HostBundleStorage {
            self.inner.bundle_storage()
        }
        fn turn_runner(&self) -> &dyn hya_runtime_abi::HostTurnRunner {
            self.inner.turn_runner()
        }
        fn model_caller(&self) -> &dyn hya_runtime_abi::HostModelCaller {
            self.inner.model_caller()
        }
        fn event_bus(&self) -> &dyn hya_runtime_abi::HostEventBus {
            self.inner.event_bus()
        }
        fn catalog_reader(&self) -> &dyn hya_runtime_abi::HostCatalogReader {
            self.inner.catalog_reader()
        }
        fn extension_registry(&self) -> &dyn hya_runtime_abi::HostExtensionRegistry {
            self.inner.extension_registry()
        }
    }

    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root_a = host.root("build");
    let root_b = host.root("build");
    let first = started(&host).await;
    let member_a = first
        .spawn_members(root_a, None, vec![spec("work a")])
        .await
        .unwrap()[0]
        .clone();
    let member_b = first
        .spawn_members(root_b, None, vec![spec("work b")])
        .await
        .unwrap()[0]
        .clone();
    for m in [&member_a, &member_b] {
        host.script(
            m.session,
            Script {
                text: "idle".into(),
                finish: FinishReason::Length,
            },
        );
    }
    host.until("both members idle", || {
        team(&host, root_a)
            .roster
            .get(&member_a.handle)
            .is_some_and(|e| e.status == RosterStatus::Idle)
            && team(&host, root_b)
                .roster
                .get(&member_b.handle)
                .is_some_and(|e| e.status == RosterStatus::Idle)
    })
    .await;
    std::mem::forget(first);
    host.restart();

    let flaky = Arc::new(FailOneRoot {
        inner: Arc::clone(&host),
        fail_root: root_a,
        armed: std::sync::atomic::AtomicBool::new(false),
    });
    let second = crate::supervisor::Supervisor::new();
    second
        .start(
            Arc::clone(&flaky) as Arc<dyn hya_runtime_abi::HostRuntime>,
            crate::governor::SubagentLimits::default(),
            1024,
        )
        .await
        .unwrap();

    // Inject transient failure on root_a during start_recovered().
    flaky.armed.store(true, Ordering::SeqCst);
    let first_try = second.runtime_restored().await;
    assert!(first_try.is_err(), "root_a failure should be reported");
    // Healthy member_b MUST already be installed despite root_a's failure!
    assert!(
        second.member_claim(member_b.session).is_some(),
        "healthy member_b must still be installed when member_a fails"
    );
    assert!(
        second.member_claim(member_a.session).is_none(),
        "failed member_a is not installed yet"
    );

    // Clear fault and retry runtime_restored(): preserved member_a MUST install cleanly!
    flaky.armed.store(false, Ordering::SeqCst);
    let retry_count = second.runtime_restored().await.unwrap();
    assert_eq!(retry_count, 1);
    assert!(
        second.member_claim(member_a.session).is_some(),
        "preserved member_a must install on retry"
    );

    second.stop(FinishCause::Shutdown).await;
}
