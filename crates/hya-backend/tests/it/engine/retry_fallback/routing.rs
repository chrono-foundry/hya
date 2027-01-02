//! Exercise routing through the public engine, including actual provider opens.
use super::*;
use hya_backend::engine::{CategoryEntry, CategoryRegistry, SessionInit};
use hya_engine::modules::{
    CandidateId, FallbackDecision, FallbackFailure, FallbackInput, FallbackPolicy, ModelSelection,
    ModelSelectionInput, ModelSelector, ModuleError, NoRetry,
};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

type FailureTrace = (FallbackFailure, Vec<usize>, Vec<usize>);

#[derive(Default)]
struct Policy {
    pick: usize,
    fallback: Option<usize>,
    selections: Mutex<Vec<Vec<usize>>>,
    failures: Mutex<Vec<FailureTrace>>,
    previous: Mutex<Option<CandidateId>>,
}

impl ModelSelector for Policy {
    fn select<'a>(
        &'a self,
        input: &'a ModelSelectionInput<'_>,
    ) -> BoxFuture<'a, Result<ModelSelection, ModuleError>> {
        Box::pin(async move {
            assert_eq!(input.default_id, input.candidates[0].id);
            assert!(input.candidates.len() > 1);
            self.selections
                .lock()
                .unwrap()
                .push(input.candidates.iter().map(|m| m.config_index).collect());
            let id = input
                .candidates
                .iter()
                .find(|m| m.config_index == self.pick)
                .map_or(CandidateId([0; 16]), |m| m.id);
            let mut last = self.previous.lock().unwrap();
            assert_ne!(*last, Some(id));
            *last = Some(id);
            Ok(ModelSelection { candidate_id: id })
        })
    }
}

impl FallbackPolicy for Policy {
    fn select<'a>(
        &'a self,
        input: &'a FallbackInput<'_>,
    ) -> BoxFuture<'a, Result<FallbackDecision, ModuleError>> {
        Box::pin(async move {
            assert!(!input.available.is_empty());
            assert_eq!(input.remaining_attempts, input.available.len());
            self.failures.lock().unwrap().push((
                input.failure,
                input.tried.iter().map(|m| m.config_index).collect(),
                input.available.iter().map(|m| m.config_index).collect(),
            ));
            let Some(pick) = self.fallback else {
                return Ok(FallbackDecision::Stop);
            };
            let id = match pick {
                usize::MAX => self.previous.lock().unwrap().unwrap(),
                _ => {
                    input
                        .available
                        .iter()
                        .find(|m| m.config_index == pick)
                        .unwrap_or_else(|| input.tried.last().unwrap())
                        .id
                }
            };
            Ok(FallbackDecision::Select(id))
        })
    }
}

type Attempts = Arc<Mutex<Vec<String>>>;

async fn role_fixture(
    role: &str,
    candidates: &[&str],
    scripts: Vec<(&'static str, Vec<FallbackOutcome>)>,
    setup: impl FnOnce(SessionEngine) -> SessionEngine,
) -> (FallbackFixture, Attempts) {
    let attempts = Attempts::default();
    let mut router = ProviderRouter::new();
    for (name, outcomes) in scripts {
        let mut provider = ScriptedModelProvider::new(name, outcomes, attempts.clone());
        match name {
            "text" => provider.image_input = Some(false),
            "tiny" => provider.max_context = 1,
            "priced" => {
                provider.cost = Some(hya_backend::provider::ModelCost {
                    input: 2.0,
                    output: 4.0,
                    cache_read: None,
                    cache_write: None,
                })
            }
            _ => {}
        }
        router = router.with(Arc::new(provider));
    }
    let roles = CategoryRegistry::from_entries(HashMap::from([
        (
            "coding".into(),
            CategoryEntry::from_candidates(&["a".into(), "wrong".into()]).unwrap(),
        ),
        (
            role.to_owned(),
            CategoryEntry::from_candidates(
                &candidates.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
            )
            .unwrap(),
        ),
    ]));
    let mut chains = chain("a", &["wrong"]);
    chains.extend(chain("x", &["y"]));
    let engine = setup(
        fallback_engine(router)
            .await
            .with_model_categories(Arc::new(roles))
            .with_model_fallbacks(chains)
            .with_retry_policy(Arc::new(NoRetry)),
    );
    let dir = support::TestDir::new("role-routing");
    let session = engine
        .create_initialized(
            None,
            crate::fixtures::project(
                None,
                "build",
                candidates[0],
                dir.path().to_string_lossy().into_owned(),
            ),
            SessionInit {
                model_role: Some(role.to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    engine.admit_ok(session, "go".into()).await;
    let agent = support::agent_spec("build", candidates[0], dir.path());
    (
        FallbackFixture {
            _dir: dir,
            engine,
            session,
            agent,
        },
        attempts,
    )
}
fn fail(code: u16) -> FallbackOutcome {
    FallbackOutcome::PreStreamFailure(http_failure(code, "sensitive body", None))
}
fn ok() -> FallbackOutcome {
    FallbackOutcome::Complete("ok")
}

#[tokio::test]
async fn role_beats_the_shared_global_suffix_and_the_model_is_requested_only_once() {
    for (first, policy, expected) in [
        (0, None, ["a", "b"]),
        (1, None, ["b", "a"]),
        (1, Some(3), ["b", "c"]),
    ] {
        let select = Arc::new(Policy {
            pick: first,
            fallback: policy,
            ..Default::default()
        });
        let (fx, attempts) = role_fixture(
            "review",
            &["a", "b", "a", "c", "missing", "c#high"],
            vec![
                ("a", vec![if first == 0 { fail(503) } else { ok() }]),
                ("b", vec![if first == 1 { fail(503) } else { ok() }]),
                ("c", vec![ok()]),
                ("c#high", vec![ok()]),
                ("wrong", vec![ok()]),
            ],
            |mut engine| {
                if first > 0 {
                    engine = engine.with_model_selector(select.clone())
                }
                if policy.is_some() {
                    engine = engine.with_fallback_policy(select.clone())
                }
                engine
            },
        )
        .await;
        fx.expect_stop().await;
        assert_eq!(*attempts.lock().unwrap(), expected);
        if first > 0 {
            assert_eq!(*select.selections.lock().unwrap(), [vec![0, 1, 3, 5]]);
        }
        if policy.is_some() {
            assert_eq!(
                *select.failures.lock().unwrap(),
                [(FallbackFailure::Server, vec![1], vec![0, 3, 5])]
            );
        }
        let log = fx.engine.replay(fx.session).await.unwrap();
        let projection = Projection::from_events(&log);
        let model = projection
            .session
            .messages
            .iter()
            .find(|m| m.role == Role::Assistant)
            .unwrap()
            .model
            .as_ref()
            .unwrap();
        assert_eq!(model.as_str(), expected[0]);
        assert_eq!(projection.session.model.unwrap().as_str(), "a");
        assert_eq!(projection.session.model_role.as_deref(), Some("review"));
        assert!(
            !log.iter()
                .any(|env| matches!(env.event, Event::ModelSwitched { .. }))
        );
    }
}

#[tokio::test]
async fn only_remaining_model_can_be_declined_and_stale_or_tried_ids_never_reach_hooks() {
    for (pick, fallback) in [(0, None), (0, Some(0)), (0, Some(usize::MAX)), (9, None)] {
        let policy = Arc::new(Policy {
            pick,
            fallback,
            ..Default::default()
        });
        let (hook, consults) = FallbackHook::scripted(vec![retry_model("b")]);
        let (fx, attempts) = role_fixture(
            "review",
            &["a", "b"],
            vec![("a", vec![fail(429)]), ("b", vec![ok()])],
            |e| {
                e.with_model_selector(policy.clone())
                    .with_fallback_policy(policy.clone())
                    .with_hooks(hook)
            },
        )
        .await;
        let error = fx.run().await.unwrap_err();
        if pick == 0 && fallback.is_none() {
            assert!(matches!(
                provider_err(&error),
                ProviderError::HttpStatus { status: 429, .. }
            ));
        } else {
            assert!(
                error.to_string().contains("invalid module decision"),
                "{error}"
            );
        }
        if pick == 0 {
            assert_eq!(
                *policy.failures.lock().unwrap(),
                [(FallbackFailure::RateLimited, vec![0], vec![1])]
            );
            assert_eq!(*attempts.lock().unwrap(), ["a"]);
        } else {
            assert!(attempts.lock().unwrap().is_empty());
        }
        assert!(consults.lock().unwrap().is_empty());
    }
}

struct Rewrite {
    model: &'static str,
    calls: AtomicUsize,
    fallback: Option<&'static str>,
    hook: AtomicUsize,
}
impl NativeHook for Rewrite {
    crate::doubles::hook!("Rewrite", ChatParams, ModelFallback);

    fn chat_params<'a>(
        &'a self,
        input: NativeChatParamsInput,
    ) -> BoxFuture<'a, Result<serde_json::Value, hya_backend::tool::host_runtime::HostError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Relaxed);
            let mut params = input.params;
            params["model"] = json!(self.model);
            Ok(params)
        })
    }
    fn model_fallback<'a>(
        &'a self,
        _: NativeModelFallbackInput,
    ) -> BoxFuture<'a, Result<Option<ModelRef>, hya_backend::tool::host_runtime::HostError>> {
        Box::pin(async move {
            self.hook.fetch_add(1, Relaxed);
            Ok(self.fallback.map(ModelRef::new))
        })
    }
}

#[tokio::test]
async fn hook_retarget_keeps_or_exits_just_the_original_role() {
    for (model, hook_model, expected) in [
        ("a", None, vec!["a", "b"]),
        ("x", None, vec!["x"]),
        ("x", Some("c"), vec!["x", "c"]),
    ] {
        let hook = Arc::new(Rewrite {
            model,
            calls: AtomicUsize::new(0),
            fallback: hook_model,
            hook: AtomicUsize::new(0),
        });
        let policy = Arc::new(Policy {
            pick: 1,
            fallback: Some(1),
            ..Default::default()
        });
        let (fx, attempts) = role_fixture(
            "review",
            &["a", "b", "c"],
            vec![
                ("a", vec![fail(503)]),
                ("b", vec![ok()]),
                ("c", vec![ok()]),
                ("x", vec![fail(503)]),
                ("y", vec![ok()]),
            ],
            |e| {
                e.with_hooks(hook.clone())
                    .with_model_selector(policy.clone())
                    .with_fallback_policy(policy.clone())
            },
        )
        .await;
        assert_eq!(fx.run().await.is_ok(), expected.len() == 2);
        assert_eq!(*attempts.lock().unwrap(), expected);
        assert_eq!(hook.calls.load(Relaxed), 1);
        assert_eq!(hook.hook.load(Relaxed), usize::from(model == "x"));
        if model == "a" {
            assert_eq!(
                *policy.failures.lock().unwrap(),
                [(FallbackFailure::Server, vec![0], vec![1, 2])]
            );
        } else {
            assert!(policy.failures.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn image_admission_skips_known_text_only_models_and_fallback_checks_the_request_window() {
    let policy = Arc::new(Policy {
        pick: 1,
        fallback: Some(3),
        ..Default::default()
    });
    let (fx, attempts) = role_fixture(
        "review",
        &["text", "vision", "tiny", "priced"],
        vec![
            ("text", vec![ok()]),
            ("vision", vec![fail(503)]),
            ("tiny", vec![ok()]),
            (
                "priced",
                vec![FallbackOutcome::Round(vec![
                    FakeStep::Text("ok".into()),
                    FakeStep::Usage(hya_native_v3_wire::domain::TokenUsage {
                        input: 123,
                        ..Default::default()
                    }),
                    FakeStep::Finish(FinishReason::Stop),
                ])],
            ),
        ],
        |e| {
            e.with_model_selector(policy.clone())
                .with_fallback_policy(policy.clone())
        },
    )
    .await;
    let (m, caps) = fx
        .engine
        .root_turn_model_with_capabilities(fx.session, &fx.agent)
        .await
        .unwrap();
    assert_eq!(m.as_str(), "vision");
    assert_eq!(caps.unwrap().image_input, None);
    assert!(policy.selections.lock().unwrap().is_empty());
    fx.engine
        .admit_user_prompt_with_attachments(
            fx.session,
            MessageId::new(),
            "look".into(),
            vec![hya_engine::engine::attachments::PromptAttachment {
                name: "pic.png".into(),
                mime: "image/png".into(),
                data: b"\x89PNG\r\n\x1a\n\x00\x00".to_vec(),
                path: None,
            }],
        )
        .await
        .unwrap();
    fx.expect_stop().await;
    assert_eq!(*attempts.lock().unwrap(), ["vision", "priced"]);
    assert_eq!(*policy.selections.lock().unwrap(), [vec![1, 2, 3]]);
    assert_eq!(
        *policy.failures.lock().unwrap(),
        [(FallbackFailure::Server, vec![1], vec![3])]
    );
    let log = fx.engine.replay(fx.session).await.unwrap();
    assert!(log.iter().any(
        |env| matches!(&env.event, Event::UsageRecorded{model,tokens,cost:Some(cost),..}
        if model.as_str()=="priced" && tokens.input==123 && (*cost-0.000246).abs()<1e-12)
    ));
}

#[tokio::test]
async fn explicit_model_equal_to_a_role_default_cannot_be_retargeted() {
    for retarget in [false, true] {
        let policy = Arc::new(Policy {
            pick: 1,
            ..Default::default()
        });
        let (fx, attempts) = role_fixture(
            "review",
            &["a", "b"],
            vec![("a", vec![ok()]), ("b", vec![ok()])],
            |e| {
                let e = e.with_model_selector(policy.clone());
                if retarget {
                    e.with_hooks(Arc::new(Rewrite {
                        model: "b",
                        calls: AtomicUsize::new(0),
                        fallback: None,
                        hook: AtomicUsize::new(0),
                    }))
                } else {
                    e
                }
            },
        )
        .await;
        let answer = fx
            .engine
            .run_turn_with_external_dirs_and_guidance(
                fx.session,
                &fx.agent,
                CancellationToken::new(),
                &[],
                None,
                Some(ModelRef::new("a")),
            )
            .await;
        if retarget {
            assert!(answer.unwrap_err().to_string().contains("fixed model"));
            assert!(attempts.lock().unwrap().is_empty());
        } else {
            assert_eq!(answer.unwrap(), FinishReason::Stop);
            assert_eq!(*attempts.lock().unwrap(), ["a"]);
        }
        assert!(policy.selections.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn model_policy_wait_does_not_lock_messages_or_override_a_new_fixed_choice() {
    #[derive(Default)]
    struct Paused {
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }
    impl ModelSelector for Paused {
        fn select<'a>(
            &'a self,
            input: &'a ModelSelectionInput<'_>,
        ) -> BoxFuture<'a, Result<ModelSelection, ModuleError>> {
            Box::pin(async move {
                self.started.notify_one();
                self.resume.notified().await;
                Ok(ModelSelection {
                    candidate_id: input.candidates[1].id,
                })
            })
        }
    }
    let paused = Arc::new(Paused::default());
    let (fx, attempts) = role_fixture(
        "review",
        &["a", "b"],
        vec![("a", vec![ok()]), ("b", vec![ok()])],
        |e| e.with_model_selector(paused.clone()),
    )
    .await;
    let change = async {
        paused.started.notified().await;
        fx.engine
            .switch_model(fx.session, ModelRef::new("a"))
            .await
            .unwrap();
        paused.resume.notify_one();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(fx.expect_stop(), change)
    })
    .await
    .unwrap();
    assert_eq!(*attempts.lock().unwrap(), ["a"]);
    let log = fx.engine.replay(fx.session).await.unwrap();
    assert!(log.iter().any(|env|matches!(&env.event,Event::MessageStarted{role:Role::Assistant,model:Some(m),..} if m.as_str()=="a")));
}

#[tokio::test]
async fn auth_failure_skips_policy_but_hook_can_choose_a_model() {
    let policy = Arc::new(Policy {
        fallback: Some(1),
        ..Default::default()
    });
    let (hook, consults) = FallbackHook::scripted(vec![retry_model("c")]);
    let (fx, attempts) = role_fixture(
        "review",
        &["a", "b"],
        vec![("a", vec![fail(401)]), ("b", vec![ok()]), ("c", vec![ok()])],
        |e| e.with_fallback_policy(policy.clone()).with_hooks(hook),
    )
    .await;
    fx.expect_stop().await;
    assert!(policy.failures.lock().unwrap().is_empty());
    assert_eq!(consults.lock().unwrap().len(), 1);
    assert_eq!(*attempts.lock().unwrap(), ["a", "c"]);
}

fn retry_once(e: SessionEngine) -> SessionEngine {
    e.with_retry_policy(Arc::new(hya_engine::modules::BuiltinRetry))
        .with_round_retry_waits(&[Duration::ZERO])
}

#[tokio::test]
async fn a_selected_request_survives_round_retry_and_only_compatible_failover() {
    use hya_engine::modules::{ToolSelection, ToolSelectionInput, ToolSelector};
    #[derive(Default)]
    struct Keep(AtomicUsize);
    impl ToolSelector for Keep {
        fn select<'a>(
            &'a self,
            i: &'a ToolSelectionInput<'_>,
        ) -> BoxFuture<'a, Result<ToolSelection, ModuleError>> {
            Box::pin(async move {
                self.0.fetch_add(1, Relaxed);
                assert_eq!(i.model, "gpt-5.5");
                assert!(i.candidates.iter().any(|c| c.name == "apply_patch"));
                Ok(ToolSelection::Preserve)
            })
        }
    }
    let policy = Arc::new(Keep::default());
    let routing = Arc::new(Policy {
        fallback: Some(3),
        ..Policy::default()
    });
    let (fx, attempts) = role_fixture(
        "review",
        &["gpt-5.5", "glm-5.3", "tiny", "gpt-5.4"],
        vec![
            ("gpt-5.5", vec![fail(503)]),
            ("glm-5.3", vec![ok()]),
            ("tiny", vec![ok()]),
            (
                "gpt-5.4",
                vec![
                    FallbackOutcome::MidStreamFailure(ProviderError::StreamInterrupted(
                        "closed".into(),
                    )),
                    ok(),
                ],
            ),
        ],
        |e| {
            retry_once(e)
                .with_tool_selector(policy.clone())
                .with_fallback_policy(routing.clone())
        },
    )
    .await;
    fx.expect_stop().await;
    assert_eq!(*attempts.lock().unwrap(), ["gpt-5.5", "gpt-5.4", "gpt-5.4"]);
    assert_eq!(
        *routing.failures.lock().unwrap(),
        [(FallbackFailure::Server, vec![0], vec![3])]
    );
    assert_eq!(policy.0.load(Relaxed), 1);
}

#[tokio::test]
async fn stream_retry_stays_with_serving_model_then_the_next_step_uses_the_original_choice() {
    let policy = Arc::new(Policy {
        pick: 1,
        fallback: Some(2),
        ..Default::default()
    });
    let (fx, attempts) = role_fixture(
        "review",
        &["a", "b", "c"],
        vec![
            ("a", vec![ok()]),
            ("b", vec![fail(503), ok()]),
            (
                "c",
                vec![
                    FallbackOutcome::MidStreamFailure(ProviderError::StreamInterrupted(
                        "drop".into(),
                    )),
                    FallbackOutcome::Round(vec![
                        FakeStep::tool("read", json!({"path":"example"})),
                        FakeStep::Finish(FinishReason::ToolCalls),
                    ]),
                ],
            ),
        ],
        |e| {
            retry_once(e)
                .with_model_selector(policy.clone())
                .with_fallback_policy(policy.clone())
        },
    )
    .await;
    std::fs::write(fx._dir.path().join("example"), "ready").unwrap();
    fx.expect_stop().await;
    assert_eq!(*attempts.lock().unwrap(), ["b", "c", "c", "b"]);
    assert_eq!(*policy.selections.lock().unwrap(), [vec![0, 1, 2]]);
    assert_eq!(policy.failures.lock().unwrap().len(), 1);
    let log = fx.engine.replay(fx.session).await.unwrap();
    assert_eq!(
        log.iter()
            .filter(|env| matches!(&env.event, Event::ToolResult { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn stop_and_out_of_role_hook_leave_round_retry_independent() {
    for model in ["b", "x"] {
        let policy = Arc::new(Policy {
            pick: 1,
            ..Default::default()
        });
        let hook = Arc::new(Rewrite {
            model,
            calls: AtomicUsize::new(0),
            fallback: None,
            hook: AtomicUsize::new(0),
        });
        let (fx, attempts) = role_fixture(
            "review",
            &["a", "b"],
            vec![
                ("a", vec![ok()]),
                ("b", vec![fail(503), ok()]),
                ("x", vec![fail(503), ok()]),
                ("y", vec![ok()]),
            ],
            |e| {
                retry_once(e)
                    .with_hooks(hook.clone())
                    .with_model_selector(policy.clone())
                    .with_fallback_policy(policy.clone())
            },
        )
        .await;
        fx.expect_stop().await;
        assert_eq!(*attempts.lock().unwrap(), [model, model]);
        assert_eq!(hook.calls.load(Relaxed), 1);
        assert_eq!(hook.hook.load(Relaxed), usize::from(model == "x"));
        assert_eq!(policy.selections.lock().unwrap().len(), 1);
        assert_eq!(
            policy.failures.lock().unwrap().len(),
            usize::from(model == "b")
        );
    }
}

#[tokio::test]
async fn ordinary_role_exhaustion_is_independent_of_the_hooks_eight_attempt_limit() {
    let models = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
    let scripts = models
        .iter()
        .map(|&name| (name, vec![if name == "i" { ok() } else { fail(503) }]))
        .collect();
    let (hook, consults) = FallbackHook::scripted(vec![retry_model("wrong")]);
    let (fx, attempts) = role_fixture("review", &models, scripts, |e| e.with_hooks(hook)).await;
    fx.expect_stop().await;
    assert_eq!(*attempts.lock().unwrap(), models);
    assert!(consults.lock().unwrap().is_empty());
}
