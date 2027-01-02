//! Exercise both decisions through admission, the real driver, tool dispatch and replay.
#![allow(clippy::unwrap_used)]
use super::*;
use crate::engine::{BARE_AGENT_ID, EventBus, RuntimeRegistry};
use crate::permission::{PermissionPlane, PermissionPolicy};
use crate::provider::ProviderRouter;
use crate::provider_test_support::{FakeProvider, FakeStep as S};
use crate::tool::host_runtime::{
    HookPoint, HostError, NativeHeadlessRunInput, NativeHook, NativeTurnStopInput,
};
use crate::tool::{ToolRegistry, deadline};
use TurnDecision::*;
use futures::future::BoxFuture;
use hya_domain::domain::Event;
use hya_engine::modules::{
    ContinuationPolicy, EndBudget, ModuleBinding, ModuleError, RoundDecision, RoundEndInput,
    TurnEndInput,
};
use hya_store::store::SessionStore;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[derive(Clone, Copy)]
enum Choose {
    Continue,
    FinishRun,
    Invalid,
    Fail,
    Late,
    Block,
}

#[derive(Debug, PartialEq)]
enum Call {
    Round(EndSignal, u32),
    Turn(TurnDecision, EndSignal, u32, u32),
    End(&'static str),
    Stop(&'static str),
}

struct Policy {
    grant: ModuleBinding,
    choose: Choose,
    calls: Arc<Mutex<Vec<Call>>>,
    entered: Notify,
    release: Notify,
}
impl ContinuationPolicy for Policy {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.grant)
    }
    fn after_round<'a>(
        &'a self,
        input: &'a RoundEndInput<'_>,
    ) -> BoxFuture<'a, Result<RoundDecision, ModuleError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Round(input.context.signal, input.requests_used));
            Ok(if input.requests_used == 0 {
                RoundDecision::RequestCompletion
            } else {
                RoundDecision::Finish
            })
        })
    }

    fn after_turn<'a>(
        &'a self,
        input: &'a TurnEndInput<'_>,
    ) -> BoxFuture<'a, Result<TurnDecision, ModuleError>> {
        Box::pin(async move {
            let c = &input.context;
            assert_eq!(
                (c.provider, c.model, c.agent, c.depth),
                ("fake", "fake", BARE_AGENT_ID, 0)
            );
            assert!(c.answer_tail.is_none());
            assert_eq!(input.allowed.len(), 2);
            assert_eq!(input.allowed[1], Finish);
            let eligible = input.allowed[0];
            match eligible {
                Remind => assert!(
                    input.hook_work || input.missing_deliverables || c.signal != EndSignal::None
                ),
                WaitForJobs => assert!(input.running_finite_jobs && c.budget != EndBudget::Final),
                CheckCompletion => assert!(
                    input.known_tool_requested
                        && !input.hook_work
                        && !input.missing_deliverables
                        && c.signal == EndSignal::None
                ),
                Finish => unreachable!(),
            }
            self.calls.lock().unwrap().push(Call::Turn(
                eligible,
                c.signal,
                input.reminders_sent,
                input.ignored,
            ));
            self.entered.notify_one();
            match self.choose {
                Choose::Continue => Ok(eligible),
                Choose::FinishRun => Ok(Finish),
                Choose::Fail => Err(ModuleError::ExecutionFailed),
                Choose::Invalid => Ok(WaitForJobs),
                Choose::Late => {
                    let clock = deadline::current().unwrap();
                    clock.advance_clock(clock.remaining().saturating_sub(2 * clock.final_window()));
                    Ok(eligible)
                }
                Choose::Block => {
                    self.release.notified().await;
                    Ok(Finish)
                }
            }
        })
    }
}

struct Hook {
    name: &'static str,
    calls: Arc<Mutex<Vec<Call>>>,
}
impl NativeHook for Hook {
    fn id(&self) -> &str {
        self.name
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::HeadlessRun, HookPoint::TurnStop]
    }
    fn headless_run<'a>(
        &'a self,
        i: NativeHeadlessRunInput,
    ) -> BoxFuture<'a, Result<Option<String>, HostError>> {
        Box::pin(async move {
            assert!(matches!(i.phase, HeadlessRunPhase::TurnEnded { .. }));
            self.calls.lock().unwrap().push(Call::End(self.name));
            match self.name {
                "bad" => Err(HostError::Internal("hook error".into())),
                "observer" => Ok(None),
                _ => Ok(Some(format!("private work from {}", self.name))),
            }
        })
    }
    fn turn_stop<'a>(&'a self, _: NativeTurnStopInput) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(Call::Stop(self.name));
            if self.name == "bad" {
                return Err(HostError::Internal("stop error".into()));
            }
            Ok(self.name == "first")
        })
    }
}

struct Run {
    dir: tempfile::TempDir,
    engine: SessionEngine,
    session: SessionId,
    agent: AgentSpec,
    provider: Arc<FakeProvider>,
    policy: Arc<Policy>,
}
impl Run {
    async fn new(
        steps: Vec<Vec<S>>,
        choose: Choose,
        hooks: &[&'static str],
    ) -> anyhow::Result<Self> {
        let provider = Arc::new(FakeProvider::scripted_turns(steps));
        let policy = Arc::new(Policy {
            grant: ModuleBinding {
                provider: "test/decision".into(),
                timeout: Duration::from_secs(10),
                max_output_bytes: 1024,
                fallback: true,
                revoked: CancellationToken::new(),
            },
            choose,
            calls: Arc::default(),
            entered: Notify::new(),
            release: Notify::new(),
        });
        let mut engine = SessionEngine::new(
            SessionStore::connect_memory().await?,
            Arc::new(ProviderRouter::new().with(provider.clone())),
            Arc::new(RuntimeRegistry::new(
                ToolRegistry::default(),
                crate::app::builtin_agent_catalog()?,
            )),
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        )
        .with_continuation_policy(policy.clone());
        for name in hooks {
            engine = engine.with_hooks(Arc::new(Hook {
                name,
                calls: policy.calls.clone(),
            }));
        }
        let dir = tempfile::tempdir()?;
        let agent = crate::fixtures::agent(BARE_AGENT_ID, "fake", dir.path().into());
        let session = engine
            .create(crate::fixtures::project(
                None,
                BARE_AGENT_ID,
                "fake",
                dir.path().to_string_lossy(),
            ))
            .await?;
        Ok(Self {
            dir,
            engine,
            session,
            agent,
            provider,
            policy,
        })
    }
    async fn run(&self, text: &str) -> anyhow::Result<FinishReason> {
        run_headless_lead(
            &self.engine,
            self.session,
            &self.agent,
            CancellationToken::new(),
            LeadPrompt {
                text: text.into(),
                command: None,
            },
        )
        .await
    }
    fn calls(&self) -> Vec<Call> {
        std::mem::take(&mut *self.policy.calls.lock().unwrap())
    }
    async fn systems(&self) -> anyhow::Result<Vec<String>> {
        let proj = self.engine.read_projection_shared(self.session).await?;
        Ok(proj
            .session
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .flat_map(|m| m.parts.iter())
            .filter_map(|p| match p {
                PartProjection::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect())
    }
}
fn tool() -> Vec<S> {
    S::tool_round("todo", serde_json::json!({"ops":[]}))
}
fn answer() -> Vec<S> {
    S::text_round("The work is complete.")
}
fn announce() -> Vec<S> {
    S::text_round("Now let me check the tests.")
}

use Call::*;
use EndSignal::{AnnouncesNextStep, NoToolRan};
#[tokio::test]
async fn only_the_last_round_reaches_the_headless_choice() -> anyhow::Result<()> {
    for repeated in [true, false] {
        let f = Run::new(
            vec![
                tool(),
                announce(),
                if repeated { announce() } else { answer() },
                answer(),
            ],
            Choose::Continue,
            &["observer"],
        )
        .await?;
        assert_eq!(f.run("work").await?, FinishReason::Stop);
        let mut calls = vec![Round(AnnouncesNextStep, 0)];
        if repeated {
            calls.extend([
                Round(AnnouncesNextStep, 1),
                End("observer"),
                Turn(Remind, AnnouncesNextStep, 0, 0),
            ]);
        }
        calls.push(End("observer"));
        assert_eq!(f.calls(), calls);
        assert_eq!(f.provider.requests().len(), 3 + usize::from(repeated));
        assert_eq!(
            f.systems()
                .await?
                .iter()
                .filter(|m| m.contains("HEADLESS RUN"))
                .count(),
            usize::from(repeated)
        );
        assert_eq!(
            f.engine
                .replay(f.session)
                .await?
                .iter()
                .filter(|e| matches!(e.event, Event::ToolCallRequested { .. }))
                .count(),
            1
        );
        assert!(f.calls().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn ordered_work_collection_and_held_work_are_independent() -> anyhow::Result<()> {
    let f = Run::new(
        vec![answer(); 3],
        Choose::Continue,
        &["first", "bad", "last"],
    )
    .await?;
    assert_eq!(f.run("work").await?, FinishReason::Stop);
    let mut calls = Vec::new();
    for i in 0..3 {
        calls.extend([End("first"), End("bad"), End("last")]);
        if i != 2 {
            calls.push(Turn(
                Remind,
                if i == 0 { NoToolRan } else { EndSignal::None },
                i,
                i,
            ));
        }
    }
    assert_eq!(f.calls(), calls);
    let work = f.systems().await?;
    let reminders: Vec<_> = work.iter().filter(|m| m.contains("private work")).collect();
    assert_eq!(reminders.len(), 2);
    for m in reminders {
        assert!(
            m.find("from first").unwrap() < m.find("from last").unwrap()
                && !m.contains("hook error")
        );
    }
    assert!(!f.engine.turn_active(f.session));
    assert!(f.engine.stop_user_turn(f.session).await);
    assert_eq!(f.calls(), [Stop("first"), Stop("bad"), Stop("last")]);
    Ok(())
}

#[tokio::test]
async fn a_bad_or_cancelled_decision_never_reopens_a_finished_turn() -> anyhow::Result<()> {
    for choice in [Choose::Invalid, Choose::Block, Choose::Fail] {
        let f = Run::new(vec![answer(), answer()], choice, &["observer"]).await?;
        let result = if matches!(choice, Choose::Block) {
            let (out, ()) = tokio::join!(f.run("work"), async {
                f.policy.entered.notified().await;
                assert!(!f.engine.turn_active(f.session));
                assert!(f.engine.stop_user_turn(f.session).await);
            });
            out
        } else {
            f.run("work").await
        };
        let mut calls = vec![End("observer"), Turn(Remind, NoToolRan, 0, 0)];
        match choice {
            Choose::Invalid => {
                assert!(format!("{:#}", result.unwrap_err()).contains("invalid module decision"))
            }
            Choose::Block => {
                assert_eq!(result?, FinishReason::Stop);
                calls.push(Stop("observer"));
            }
            _ => {
                assert_eq!(result?, FinishReason::Stop);
                calls.push(End("observer"));
            }
        }
        let count = 1 + usize::from(matches!(choice, Choose::Fail));
        let log = f.engine.replay(f.session).await?;
        assert_eq!(
            log.iter()
                .filter(|r| matches!(&r.event,Event::Extension{kind,..} if kind=="module_fallback"))
                .count(),
            count - 1
        );
        assert_eq!(
            log.iter()
                .filter(|r| matches!(
                    &r.event,
                    Event::MessageFinished {
                        role: Role::Assistant,
                        ..
                    }
                ))
                .count(),
            count
        );
        assert_eq!(f.provider.requests().len(), count);
        assert_eq!(f.calls(), calls);
    }
    Ok(())
}

#[tokio::test]
async fn completion_check_requires_time_and_known_tool_and_runs_once() -> anyhow::Result<()> {
    for choice in [Choose::Continue, Choose::Late, Choose::FinishRun] {
        let _budget = deadline::install_scoped(Duration::from_secs(1000));
        let f = Run::new(
            vec![tool(), answer(), answer(), tool(), answer()],
            choice,
            &[],
        )
        .await?;
        assert_eq!(f.run("test").await?, FinishReason::Stop);
        assert_eq!(f.calls(), [Turn(CheckCompletion, EndSignal::None, 0, 0)]);
        let continued = matches!(choice, Choose::Continue);
        if continued {
            assert_eq!(f.run("next").await?, FinishReason::Stop);
            assert!(f.calls().is_empty());
        }
        assert_eq!(f.provider.requests().len(), if continued { 5 } else { 2 });
        assert_eq!(
            f.systems()
                .await?
                .iter()
                .filter(|s| crate::core_kernel::kernel::is_completion_check(s))
                .count(),
            usize::from(continued)
        );
    }
    Ok(())
}

use crate::tool::jobs::JobEnd;
use hya_domain::domain::JobEndReason;

impl Run {
    async fn job(&self, service: bool) -> tokio::sync::oneshot::Sender<JobEnd> {
        start_job(
            self.engine.job_hub(),
            self.session,
            self.dir.path(),
            service,
        )
        .await
        .1
    }
    async fn complete(&self, finish: tokio::sync::oneshot::Sender<JobEnd>) {
        let hub = self.engine.job_hub();
        finish
            .send(JobEnd::simple(Some(0), JobEndReason::Exited))
            .unwrap();
        hub.changed(Duration::from_secs(1)).await;
        assert_eq!(hub.running(self.session), 0);
    }
}

#[tokio::test]
async fn a_ready_job_bypasses_the_wait_choice_even_when_a_reminder_had_priority()
-> anyhow::Result<()> {
    let f = Run::new(vec![answer(); 3], Choose::Continue, &["observer"]).await?;
    f.complete(f.job(false).await).await;
    assert_eq!(f.run("test").await?, FinishReason::Stop);
    assert_eq!(
        f.calls(),
        [
            End("observer"),
            Turn(Remind, NoToolRan, 0, 0),
            End("observer"),
            End("observer")
        ]
    );
    let prompts = f.systems().await?;
    assert_eq!(
        prompts
            .iter()
            .filter(|s| s.contains("[BACKGROUND JOB"))
            .count(),
        1
    );
    assert!(!f.engine.job_hub().has_pending(f.session));
    Ok(())
}

#[tokio::test]
async fn a_job_completing_during_finish_or_wait_is_delivered_once() -> anyhow::Result<()> {
    for choice in [Choose::Continue, Choose::Block] {
        let f = Run::new(vec![tool(), answer(), answer()], choice, &["observer"]).await?;
        let finish = f.job(false).await;
        let (out, ()) = tokio::join!(biased;
            f.run("test"),
            async {
                f.policy.entered.notified().await;
                assert!(!f.engine.turn_active(f.session));
                f.complete(finish).await;
                if matches!(choice,Choose::Block) {
                    assert!(f.engine.job_hub().has_pending(f.session));
                    f.policy.release.notify_one();
                }
            }
        );
        assert_eq!(out?, FinishReason::Stop);
        assert_eq!(
            f.calls(),
            [
                End("observer"),
                Turn(WaitForJobs, EndSignal::None, 0, 0),
                End("observer")
            ]
        );
        assert_eq!(
            f.systems()
                .await?
                .iter()
                .filter(|s| s.contains("[BACKGROUND JOB"))
                .count(),
            1
        );
        assert!(!f.engine.job_hub().has_pending(f.session));
        assert_eq!(f.provider.requests().len(), 3);
    }
    Ok(())
}

#[tokio::test]
async fn stopping_or_revoking_while_waiting_cannot_wake_a_new_turn() -> anyhow::Result<()> {
    for revoke in [false, true] {
        let f = Run::new(vec![tool(), answer()], Choose::Continue, &["observer"]).await?;
        let finish = f.job(false).await;
        let (out, ()) = tokio::join!(biased;
            f.run("test"),
            async {
                f.policy.entered.notified().await;
                if revoke {
                    f.policy.grant.revoked.cancel();
                } else {
                    assert!(f.engine.stop_user_turn(f.session).await);
                }
            }
        );
        let mut calls = vec![End("observer"), Turn(WaitForJobs, EndSignal::None, 0, 0)];
        if revoke {
            assert!(format!("{:#}", out.unwrap_err()).contains("revoked"));
        } else {
            assert_eq!(out?, FinishReason::Stop);
            calls.push(Stop("observer"));
        }
        assert_eq!(f.calls(), calls);
        assert_eq!(f.provider.requests().len(), 2);
        f.complete(finish).await;
        assert!(f.engine.job_hub().has_pending(f.session));
        assert!(!f.engine.turn_active(f.session));
    }
    Ok(())
}

#[tokio::test]
async fn only_finite_jobs_are_a_choice_and_finish_leaves_them_alone() -> anyhow::Result<()> {
    for service in [true, false] {
        let f = Run::new(vec![tool(), answer()], Choose::FinishRun, &["observer"]).await?;
        let finish = f.job(service).await;
        assert_eq!(f.run("test").await?, FinishReason::Stop);
        let mut calls = vec![End("observer")];
        if !service {
            calls.push(Turn(WaitForJobs, EndSignal::None, 0, 0));
        }
        assert_eq!(f.calls(), calls);
        assert_eq!(f.engine.job_hub().running(f.session), 1);
        assert_eq!(f.provider.requests().len(), 2);
        f.complete(finish).await;
    }
    Ok(())
}

#[tokio::test]
async fn an_early_finish_reports_leftovers_only_on_stderr() -> anyhow::Result<()> {
    const CHILD: &str = "HYA_TEST_HEADLESS_STDERR";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .env(CHILD, "1")
            .args([
                "--nocapture",
                "an_early_finish_reports_leftovers_only_on_stderr",
            ])
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        let stdout = String::from_utf8(output.stdout)?;
        assert!(output.status.success(), "{stderr}\n{stdout}");
        for reason in [
            "a bundle reported unfinished work",
            "requested deliverables are missing",
            "finite jobs were still running",
            "the last step may be incomplete",
        ] {
            assert_eq!(stderr.matches(reason).count(), 1, "{stderr}");
            assert!(!stdout.contains(reason));
        }
        for private in ["private work", "secret-path", "The work is complete."] {
            assert!(!stderr.contains(private), "{stderr}");
        }
        return Ok(());
    }
    let _budget = deadline::install_scoped(Duration::from_secs(1000));
    let f = Run::new(vec![answer()], Choose::FinishRun, &["first"]).await?;
    let finish = f.job(false).await;
    let prompt = format!("Save {}", f.dir.path().join("secret-path").display());
    assert_eq!(f.run(&prompt).await?, FinishReason::Stop);
    assert_eq!(f.calls(), [End("first"), Turn(Remind, NoToolRan, 0, 0)]);
    assert!(
        f.systems()
            .await?
            .iter()
            .all(|s| !s.contains("private work") && !s.contains("policy ended"))
    );
    f.complete(finish).await;
    Ok(())
}

#[tokio::test]
async fn notice_caps_apply_even_if_the_policy_always_reminds() -> anyhow::Result<()> {
    let steps = (0..13).flat_map(|_| [tool(), answer()]).collect();
    let f = Run::new(steps, Choose::Continue, &["first"]).await?;
    assert_eq!(f.run("work").await?, FinishReason::Stop);
    let reminders: Vec<_> = f
        .calls()
        .into_iter()
        .filter(|c| matches!(c, Turn(..)))
        .collect();
    assert_eq!(
        reminders,
        (0..12)
            .map(|i| Turn(Remind, EndSignal::None, i, 0))
            .collect::<Vec<_>>()
    );
    assert_eq!(f.provider.requests().len(), 26);

    let _budget =
        deadline::install_scoped_with_elapsed(Duration::from_secs(1000), Duration::from_secs(900));
    let f = Run::new(vec![answer(); 2], Choose::Continue, &["first"]).await?;
    assert_eq!(f.run("work").await?, FinishReason::Stop);
    assert_eq!(
        f.calls(),
        [End("first"), Turn(Remind, NoToolRan, 0, 0), End("first")]
    );
    Ok(())
}

#[tokio::test]
async fn over_interrupts_a_pending_policy_without_a_second_turn() -> anyhow::Result<()> {
    let f = Run::new(vec![answer()], Choose::Block, &["observer"]).await?;
    let _budget =
        deadline::install_scoped_with_elapsed(Duration::from_secs(1000), Duration::from_secs(945));
    let (out, ()) = tokio::join!(biased;
        f.run("test"),
        async {
            f.policy.entered.notified().await;
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(6)).await;
        }
    );
    assert_eq!(out?, FinishReason::Stop);
    assert_eq!(f.calls(), [End("observer"), Turn(Remind, NoToolRan, 0, 0)]);
    assert_eq!(f.provider.requests().len(), 1);
    Ok(())
}
