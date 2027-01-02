//! A continuation is a fresh model step after a completed response.
#![allow(clippy::unwrap_used)]
use super::support;
use crate::{
    fixtures::TestTurn as _,
    provider_test_support::{FakeProvider, FakeStep as S},
};
use futures::future::BoxFuture;
use hya_backend::{
    engine::{AgentSpec, SessionEngine},
    permission::PermissionPolicy,
    tool::{deadline, host_runtime::TurnStart},
};
use hya_engine::modules::{
    ContinuationPolicy, EndBudget, EndSignal as Signal, ModuleBinding, ModuleError,
    RoundDecision as Action, RoundEndInput, TurnDecision, TurnEndInput,
};
use hya_native_v3_wire::domain::{Event, FinishReason as F, Role, SessionId, TokenUsage};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
enum Mode {
    Answer,
    Late,
    Stop,
    Fail,
    Block,
}
struct Policy {
    mode: Mode,
    seen: Mutex<Vec<(Signal, u32, bool, bool)>>,
    grant: ModuleBinding,
    entered: Notify,
}
impl ContinuationPolicy for Policy {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.grant)
    }
    fn after_round<'a>(
        &'a self,
        i: &'a RoundEndInput<'_>,
    ) -> BoxFuture<'a, Result<Action, ModuleError>> {
        Box::pin(async move {
            let c = &i.context;
            assert_eq!(
                (c.provider, c.model, c.agent, c.depth),
                ("fake", "fake", "hya-main", 0)
            );
            assert!(c.answer_tail.is_none());
            assert_eq!(
                c.budget,
                if matches!(self.mode, Mode::Late) {
                    EndBudget::Normal
                } else {
                    EndBudget::Untimed
                }
            );
            assert_eq!(c.finish == F::Length, c.signal == Signal::Truncated);
            assert_eq!(i.requests_left + i.requests_used, 2);
            self.seen.lock().unwrap().push((
                c.signal,
                i.requests_used,
                i.has_visible_text,
                i.has_reasoning,
            ));
            match self.mode {
                Mode::Late => {
                    deadline::current()
                        .unwrap()
                        .advance_clock(Duration::from_secs(950));
                    Ok(Action::RequestCompletion)
                }
                Mode::Answer => Ok(Action::RequestCompletion),
                Mode::Stop => Ok(Action::Finish),
                Mode::Fail => Err(ModuleError::ExecutionFailed),
                Mode::Block => {
                    self.entered.notify_one();
                    std::future::pending().await
                }
            }
        })
    }
    fn after_turn<'a>(
        &'a self,
        _: &'a TurnEndInput<'_>,
    ) -> BoxFuture<'a, Result<TurnDecision, ModuleError>> {
        unreachable!("an interactive turn cannot start a headless turn")
    }
}
struct Fixture {
    _dir: support::TestDir,
    engine: SessionEngine,
    session: SessionId,
    agent: AgentSpec,
    provider: Arc<FakeProvider>,
    policy: Arc<Policy>,
}
async fn setup(rounds: Vec<Vec<S>>, mode: Mode) -> Fixture {
    let dir = support::TestDir::new("continuation");
    let provider = Arc::new(FakeProvider::scripted_turns(rounds));
    let policy = Arc::new(Policy {
        mode,
        seen: Mutex::default(),
        entered: Notify::new(),
        grant: ModuleBinding {
            provider: "test/continuation".into(),
            max_output_bytes: 128,
            revoked: CancellationToken::new(),
            timeout: Duration::from_secs(10),
            fallback: true,
        },
    });
    let engine = support::engine_with_provider(provider.clone(), PermissionPolicy::default())
        .await
        .with_continuation_policy(policy.clone());
    let agent = support::agent_spec("hya-main", "fake", dir.path());
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    Fixture {
        _dir: dir,
        engine,
        session,
        agent,
        provider,
        policy,
    }
}
fn cut() -> Vec<S> {
    vec![S::Text("Partial answer".into()), S::Finish(F::Length)]
}
fn empty() -> Vec<S> {
    vec![S::Reasoning("private thoughts".into()), S::Finish(F::Stop)]
}
fn announce() -> Vec<S> {
    S::text_round("Now let me check the tests.")
}
#[tokio::test]
async fn shared_quota_resets_only_on_progress_and_usage_stays_per_request() {
    let mut rounds = vec![
        cut(),
        announce(),
        S::tool_round("todo", serde_json::json!({"ops":[]})),
        empty(),
        S::text_round("<invoke name=\"write\"></invoke>"),
        cut(),
    ];
    for r in &mut rounds {
        r.insert(
            r.len() - 1,
            S::Usage(TokenUsage {
                output: 3,
                input: 12,
                ..Default::default()
            }),
        );
    }
    let f = setup(rounds, Mode::Answer).await;
    f.engine.admit_ok(f.session, "go".into()).await;
    assert_eq!(
        f.engine
            .run_turn(f.session, &f.agent, CancellationToken::new())
            .await
            .unwrap(),
        F::Length
    );
    assert_eq!(f.provider.requests().len(), 6);
    assert_eq!(
        *f.policy.seen.lock().unwrap(),
        [
            (Signal::Truncated, 0, true, false),
            (Signal::AnnouncesNextStep, 1, true, false),
            (Signal::Empty, 0, false, true),
            (Signal::MalformedToolMarkup, 1, true, false),
        ]
    );
    let log = f.engine.replay(f.session).await.unwrap();
    assert_eq!(
        log.iter()
            .filter(|e| matches!(
                e.event,
                Event::MessageFinished {
                    role: Role::Assistant,
                    ..
                }
            ))
            .count(),
        1
    );
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e.event, Event::ToolCallRequested { .. }))
            .count(),
        1
    );
    let text: Vec<_> = log
        .iter()
        .filter_map(|row| match &row.event {
            Event::TextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    for needle in [
        "Continue from where",
        "remaining work now",
        "Where your previous thinking",
        "structured tool-calling interface",
    ] {
        assert_eq!(
            text.iter().filter(|s| s.contains(needle)).count(),
            1,
            "{text:?}"
        );
    }
    let proj = f.engine.read_projection(f.session).await.unwrap();
    assert_eq!(
        proj.session
            .messages
            .iter()
            .find(|m| m.role == Role::Assistant)
            .unwrap()
            .tokens
            .unwrap()
            .output,
        18
    );
    assert_eq!(f.policy.seen.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn completed_stop_no_evidence_terminal_and_final_window_skip_policy() {
    for (r, finish) in [
        (S::text_round("Done."), F::Stop),
        (S::text_round(" "), F::Stop),
        (vec![S::Finish(F::Refusal)], F::Refusal),
        (vec![S::Finish(F::Cancelled)], F::Cancelled),
    ] {
        let f = setup(vec![r], Mode::Answer).await;
        f.engine.admit_ok(f.session, "go".into()).await;
        assert_eq!(
            f.engine
                .run_turn(f.session, &f.agent, CancellationToken::new())
                .await
                .unwrap(),
            finish
        );
        assert!(f.policy.seen.lock().unwrap().is_empty());
    }
    let f = setup(vec![empty()], Mode::Answer).await;
    let _d = deadline::install_scoped(Duration::from_secs(40));
    f.engine.admit_ok(f.session, "go".into()).await;
    f.engine.expect_stop(f.session, &f.agent).await;
    assert!(f.policy.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn malformed_spurious_and_length_share_two_prompts_without_a_tool() {
    let f = setup(
        vec![
            S::text_round("<analysis>private</analysis><summary>summary</summary>"),
            cut(),
            announce(),
        ],
        Mode::Answer,
    )
    .await;
    f.engine.admit_ok(f.session, "go".into()).await;
    f.engine.expect_stop(f.session, &f.agent).await;
    assert_eq!(
        *f.policy.seen.lock().unwrap(),
        [
            (Signal::SpuriousSummary, 0, true, false),
            (Signal::Truncated, 1, true, false)
        ]
    );
    assert_eq!(f.provider.requests().len(), 3);
}

#[tokio::test]
async fn fallback_reuses_the_builtin_predicate_while_explicit_finish_is_final() {
    for (first, mode, count) in [
        (empty(), Mode::Stop, 1),
        (empty(), Mode::Fail, 2),
        (announce(), Mode::Fail, 1),
        (
            vec![
                S::Usage(TokenUsage {
                    reasoning: 9,
                    ..Default::default()
                }),
                S::Finish(F::Stop),
            ],
            Mode::Answer,
            2,
        ),
        (vec![S::Finish(F::Length)], Mode::Fail, 2),
    ] {
        let f = setup(vec![first, S::text_round("Done.")], mode).await;
        f.engine.admit_ok(f.session, "go".into()).await;
        f.engine.expect_stop(f.session, &f.agent).await;
        assert_eq!(f.policy.seen.lock().unwrap().len(), 1);
        assert_eq!(f.provider.requests().len(), count);
        let log = f.engine.replay(f.session).await.unwrap();
        assert_eq!(log.iter().filter(|row|matches!(&row.event,Event::Extension{bundle,kind,payload,..} if bundle=="hya/engine" && kind=="module_fallback" && payload["slot"]=="continuation")).count(),usize::from(matches!(mode,Mode::Fail)));
    }
}

#[tokio::test]
async fn final_window_entered_during_selection_discards_completion() {
    let f = setup(vec![announce()], Mode::Late).await;
    let _budget = deadline::install_scoped(Duration::from_secs(1000));
    f.engine.admit_ok(f.session, "go".into()).await;
    f.engine.expect_stop(f.session, &f.agent).await;
    assert_eq!(f.policy.seen.lock().unwrap().len(), 1);
    assert_eq!(f.provider.requests().len(), 1);
    assert!(!f.engine.replay(f.session).await.unwrap().iter().any(
        |r| matches!(&r.event,Event::TextDelta{delta,..} if delta.contains("remaining work now"))
    ));
}

#[tokio::test]
async fn stop_revocation_and_steering_interrupt_a_pending_choice() {
    for what in ["steer", "cancel", "revoke"] {
        let f = setup(vec![announce(), S::text_round("Redirected.")], Mode::Block).await;
        let prompt = f.engine.admit_ok(f.session, "go".into()).await;
        let cancel = CancellationToken::new();
        let turn = f
            .engine
            .admit_prompt_turn::<hya_backend::core_kernel::CoreError>(
                f.session,
                TurnStart::IfIdle,
                &cancel,
                prompt,
                true,
                None,
                async { Ok(Some(prompt)) },
            )
            .await
            .unwrap()
            .unwrap();
        let interrupt = async {
            f.policy.entered.notified().await;
            match what {
                "steer" => {
                    f.engine
                        .steer_turn(f.session, prompt, "redirect".into(), vec![], None)
                        .await
                        .unwrap();
                }
                "revoke" => f.policy.grant.revoked.cancel(),
                _ => cancel.cancel(),
            }
        };
        let run = f
            .engine
            .run_admitted_turn(turn, &f.agent, cancel.clone(), &[], None, None);
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(run, interrupt)
        })
        .await
        .unwrap();
        match what {
            "steer" => assert_eq!(result.unwrap(), F::Stop),
            "revoke" => assert!(result.is_err()),
            _ => assert!(matches!(
                result,
                Ok(F::Cancelled) | Err(hya_backend::core_kernel::CoreError::Cancelled)
            )),
        }
        assert_eq!(
            f.provider.requests().len(),
            if what == "steer" { 2 } else { 1 }
        );
        assert_eq!(f.policy.seen.lock().unwrap().len(), 1);
        assert!(!f.engine.replay(f.session).await.unwrap().iter().any(|r|matches!(&r.event,Event::TextDelta{delta,..} if delta.contains("remaining work now"))));
    }
}
