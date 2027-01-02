//! A tool result, automatic cut and completion request all land in one turn.
//! Delay the real policy reply at the host boundary to order stop and revocation.
use super::*;
use crate::app::{LeadPrompt, run_headless_lead};
use crate::tool::host_runtime::{HeadlessRunPhase, NativeHeadlessRunInput, NativeTurnStopInput};
use FakeStep as S;
use hya_domain::domain::{
    Projection, Role, TokenUsage, UsagePurpose, context::COMPACT_CONTEXT_MARKER,
};
use hya_engine::modules::{
    ContinuationPolicy, RoundDecision, RoundEndInput, TurnDecision, TurnEndInput,
};
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct Endings {
    rounds: Mutex<Vec<RoundDecision>>,
    turns: Mutex<Vec<TurnDecision>>,
    late: bool,
    entered: Notify,
    release: Notify,
    ended: AtomicUsize,
    stops: AtomicUsize,
}

impl ContinuationPolicy for Forward {
    fn binding(&self) -> Option<&ModuleBinding> {
        self.original.continuation.as_ref()?.policy.binding()
    }

    fn after_round<'a>(
        &'a self,
        input: &'a RoundEndInput<'_>,
    ) -> BoxFuture<'a, Result<RoundDecision, ModuleError>> {
        Box::pin(async move {
            let policy = &self.original.continuation.as_ref().unwrap().policy;
            let decision = policy.after_round(input).await?;
            self.calls.end.rounds.lock().unwrap().push(decision);
            Ok(decision)
        })
    }

    fn after_turn<'a>(
        &'a self,
        input: &'a TurnEndInput<'_>,
    ) -> BoxFuture<'a, Result<TurnDecision, ModuleError>> {
        Box::pin(async move {
            let policy = &self.original.continuation.as_ref().unwrap().policy;
            let decision = policy.after_turn(input).await?;
            let end = &self.calls.end;
            end.turns.lock().unwrap().push(decision);
            if end.late {
                end.entered.notify_one();
                end.release.notified().await;
            }
            Ok(decision)
        })
    }
}

impl NativeHook for Calls {
    fn id(&self) -> &str {
        "remaining-work"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::HeadlessRun, HookPoint::TurnStop]
    }
    fn headless_run<'a>(
        &'a self,
        i: NativeHeadlessRunInput,
    ) -> BoxFuture<'a, Result<Option<String>, HostError>> {
        Box::pin(async move {
            assert!(matches!(
                i.phase,
                HeadlessRunPhase::TurnEnded {
                    finish: FinishReason::Stop
                }
            ));
            self.end.ended.fetch_add(1, Ordering::Relaxed);
            Ok((!self.end.late).then(|| "private hook work".into()))
        })
    }
    fn turn_stop<'a>(&'a self, _: NativeTurnStopInput) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            self.end.stops.fetch_add(1, Ordering::Relaxed);
            Ok(true)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Finish,
    Stop,
    Revoke,
}

fn metered(mut steps: Vec<S>, input: u64) -> Vec<S> {
    steps.insert(
        steps.len() - 1,
        S::Usage(TokenUsage {
            input,
            output: 2,
            ..Default::default()
        }),
    );
    steps
}

async fn exercise(
    layout: Layout,
    f: &Fixture,
    refresh: &Arc<InstalledBundleRefresh>,
    case: End,
) -> anyhow::Result<()> {
    let calls = Arc::new(Calls {
        end: Endings {
            late: case != End::Finish,
            ..Default::default()
        },
        ..Default::default()
    });
    let end = &calls.end;
    let announce = "Now let me check the tests.";
    let provider = Arc::new(
        FakeProvider::scripted_turns(vec![
            metered(S::text_round("Seed reply."), 125),
            metered(S::tool_round("read", json!({"path":"hello.txt"})), 76_000),
            metered(S::text_round(announce), 23),
            metered(S::text_round(announce), 24),
        ])
        .with_max_context(100_000),
    );
    let db = f._dir.path().join(format!("{case:?}.sqlite3"));
    let path = db.to_str().unwrap();
    let engine = SessionEngine::new(
        SessionStore::connect(path).await?,
        Arc::new(ProviderRouter::new().with(provider.clone())),
        f.engine.runtime_registry(),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    )
    .with_module_source(Arc::new(Observe {
        layout,
        refresh: refresh.clone(),
        calls: calls.clone(),
    }))
    .with_hooks(calls.clone());
    let agent = crate::fixtures::agent("build", "tail", f._dir.path().into());
    let s = engine
        .create(crate::fixtures::project(
            None,
            "build",
            "tail",
            f._dir.path().to_string_lossy(),
        ))
        .await?;
    engine.admit_user_prompt(s, "seed".into()).await?;
    assert_eq!(
        engine.run_turn(s, &agent, CancellationToken::new()).await?,
        FinishReason::Stop
    );
    {
        let mut lead = std::pin::pin!(run_headless_lead(
            &engine,
            s,
            &agent,
            CancellationToken::new(),
            LeadPrompt {
                text: "work".into(),
                command: None
            },
        ));
        if end.late {
            tokio::select! {
                result = &mut lead => panic!("{layout:?} {case:?}: closed before decision: {result:?}"),
                () = end.entered.notified() => {}
            }
            assert!(!engine.turn_active(s));
            if case == End::Stop {
                assert!(engine.stop_user_turn(s).await);
            } else {
                write(
                    f,
                    &layout.config("composed").replace(", \"answer_tail\"", ""),
                );
                refresh.refresh_module_grants().await;
            }
            end.release.notify_one();
        }
        let result = lead.await;
        if case == End::Revoke {
            let err = format!("{:#}", result.unwrap_err());
            assert!(
                err.contains("cancelled") || err.contains("revoked"),
                "{err}"
            );
        } else {
            assert_eq!(result?, FinishReason::Stop);
        }
    }
    assert!(!engine.turn_active(s));
    assert_eq!(provider.requests().len(), 4);
    assert_eq!(*calls.tools.lock().unwrap(), ["tail", "tail"]);
    assert_eq!(end.ended.load(Ordering::Relaxed), 1);
    assert_eq!(
        end.stops.load(Ordering::Relaxed),
        usize::from(case == End::Stop)
    );
    assert_eq!(
        *end.rounds.lock().unwrap(),
        [RoundDecision::RequestCompletion, RoundDecision::Finish]
    );
    assert_eq!(
        *end.turns.lock().unwrap(),
        [if end.late {
            TurnDecision::Remind
        } else {
            TurnDecision::Finish
        }]
    );
    let builds = std::mem::take(&mut *calls.builds.lock().unwrap());
    assert_eq!(
        builds.iter().map(|b| b.summary).collect::<Vec<_>>(),
        [false, false, true, true],
        "{builds:?}"
    );
    let rebuilt = &builds[2];
    assert!(
        rebuilt.base.is_none() && rebuilt.keep == 0 && rebuilt.replace_prompt,
        "{builds:?}"
    );

    let log = engine.replay(s).await?;
    let mut usage = Vec::new();
    let mut finishes = Vec::new();
    let (mut cuts, mut requests, mut results, mut prompts, mut summaries) = (0, 0, 0, 0, 0);
    for row in &log {
        match &row.event {
            Event::UsageRecorded {
                purpose, tokens, ..
            } => {
                assert_eq!(*purpose, UsagePurpose::Turn);
                usage.push((tokens.input, tokens.output));
            }
            Event::MessageFinished {
                role: Role::Assistant,
                finish,
                ..
            } => finishes.push(*finish),
            Event::ContextCompacted { folded_count, .. } => {
                assert_eq!(*folded_count, 2);
                cuts += 1;
            }
            Event::ToolCallRequested { name, .. } => {
                assert_eq!(name.as_str(), "read");
                requests += 1;
            }
            Event::ToolResult { .. } => results += 1,
            Event::TextDelta { delta, .. } => {
                assert!(!delta.contains("HEADLESS RUN") && !delta.contains("private hook work"));
                if delta.starts_with(COMPACT_CONTEXT_MARKER) {
                    assert!(delta.contains("composed seed"), "{delta}");
                    summaries += 1;
                }
                if delta.contains("remaining work now") {
                    prompts += 1;
                }
            }
            Event::Extension { kind, .. } if kind == "module_fallback" => {
                panic!("unexpected fallback")
            }
            _ => {}
        }
    }
    assert_eq!(usage, [(125, 2), (76_000, 2), (23, 2), (24, 2)]);
    assert_eq!(finishes, [FinishReason::Stop; 2]);
    assert_eq!(
        (cuts, requests, results, prompts, summaries),
        (1, 1, 1, 1, 1)
    );
    let live = engine.read_projection(s).await?;
    assert_eq!(Projection::from_events(&log), live);
    drop(engine);
    let reopened = SessionStore::connect(path).await?;
    assert_eq!(reopened.read_projection(s).await?, live);
    assert_eq!(reopened.replay(s).await?, log);
    Ok(())
}

#[tokio::test]
async fn fold_complete_and_reopen_without_repeating_a_side_effect() {
    for layout in LAYOUTS {
        let f = Fixture::build_without_direct_load().await;
        let refresh = layout.publish(&f).await;
        for case in [End::Finish, End::Stop, End::Revoke] {
            exercise(layout, &f, &refresh, case)
                .await
                .unwrap_or_else(|e| panic!("{layout:?} {case:?}: {e:#}"));
        }
    }
}
