use super::*;
use crate::engine::{
    HookChain, HookEntry, HookPoint, NativeHook,
    attachments::PromptAttachment,
    hooks::{ChatParamsContext, ChatParamsHook, ChatParamsScalarPatch, ChatParamsState},
};
use futures::future::BoxFuture;
use hya_domain::domain::{Message, Part};

fn configure_context(f: &Fixture, id: &str, policy: &str, grants: &str) {
    std::fs::write(f._dir.path().join("config.toml"), format!(
        "schema_version = 3\n[engine.modules]\ncontext = {id:?}\n[engine.module_policy.context]\n{policy}\n[engine.grants.{grants}]\n{id:?} = ['context']\n"
    )).unwrap();
}

fn texts(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .flat_map(|message| match message {
            Message::User { parts, .. } | Message::Assistant { parts, .. } => parts.as_slice(),
            Message::System { .. } => &[],
        })
        .filter_map(|part| match part {
            Part::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[derive(Default)]
struct Observe(AtomicUsize);
impl NativeHook for Observe {
    fn id(&self) -> &str {
        "view"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ChatParams]
    }
}
impl ChatParamsHook for Observe {
    fn patch_chat_params<'a, 'b>(
        &'a self,
        _: &'a ChatParamsContext,
        state: &'a mut ChatParamsState<'b>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::Relaxed);
            let request = state.request();
            let lines = texts(&request.messages);
            let notes = lines
                .iter()
                .filter(|line| line.starts_with("[hya] Reference material from "))
                .count();
            let system = request.system.as_deref().unwrap_or_default();
            assert!(!system.contains("hook saw"));
            state.patch_scalars(ChatParamsScalarPatch {
                system: Some(Some(format!("{system}\nhook saw {notes}"))),
                ..Default::default()
            });
        })
    }
}

fn host(
    f: &Fixture,
    refresh: &Arc<InstalledBundleRefresh>,
    provider: Arc<dyn Provider>,
    observer: &Arc<Observe>,
) -> SessionEngine {
    SessionEngine::new(
        f.store.clone(),
        Arc::new(ProviderRouter::new().with(provider)),
        f.engine.runtime_registry(),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    )
    .with_module_source(refresh.clone())
    .with_hook_chain(HookChain::new(vec![
        HookEntry::new(observer.clone()).with_chat_params_hook(observer.clone()),
    ]))
    .with_round_retry_waits(&[Duration::ZERO])
}

async fn session(f: &Fixture, engine: &SessionEngine, parent: Option<SessionId>) -> SessionId {
    engine
        .create(crate::fixtures::project(
            parent,
            "build",
            "fake",
            f._dir.path().to_string_lossy(),
        ))
        .await
        .unwrap()
}

async fn turn(
    f: &Fixture,
    engine: &SessionEngine,
    s: SessionId,
    prompt: &str,
) -> Result<FinishReason, crate::core_kernel::CoreError> {
    if prompt == "check media" {
        engine
            .admit_user_prompt_with_attachments(
                s,
                MessageId::new(),
                prompt.into(),
                vec![PromptAttachment {
                    name: "sample.png".into(),
                    mime: "image/png".into(),
                    data: b"\x89PNG\r\n\x1a\np27".to_vec(),
                    path: None,
                }],
            )
            .await?;
    } else {
        engine.admit_user_prompt(s, prompt.into()).await?;
    }
    let mut agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
    agent.system_prompt = "context fixture".into();
    engine.run_turn(s, &agent, CancellationToken::new()).await
}

async fn exercise(f: &Fixture, refresh: &Arc<InstalledBundleRefresh>, id: &str) {
    configure_context(f, id, "", "official");
    let cfg = engine_config(refresh.config_file(), "default").unwrap();
    let registry = f.engine.runtime_registry();
    assert!(refresh.validate_modules(&registry, &cfg).await.is_err());
    assert!(refresh.bind(f.root, &Arc::default()).await.is_err());
    configure_context(f, id, "", "by_id");
    let cfg = engine_config(refresh.config_file(), "default").unwrap();
    refresh.validate_modules(&registry, &cfg).await.unwrap();
    for (a, b) in [("pear", "lime"), ("lime", "pear")] {
        let provider = Arc::new(FakeProvider::scripted_turns(vec![
            FakeStep::text_round("one"),
            FakeStep::text_round("two"),
            FakeStep::text_round("three"),
            FakeStep::text_round("four"),
            FakeStep::text_round("five"),
            FakeStep::tool_round("missing", json!({"n":1})),
            FakeStep::text_round("six"),
        ]));
        let observer = Arc::new(Observe::default());
        let engine = host(f, refresh, provider.clone(), &observer);
        let s = session(f, &engine, None).await;
        for prompt in [a, b, "find lime", "plain", "check media", "check tools"] {
            turn(f, &engine, s, prompt)
                .await
                .unwrap_or_else(|e| panic!("{id} {prompt}: {e}"));
        }
        let requests = provider.requests();
        assert_eq!(observer.0.load(Ordering::Relaxed), 7);
        assert_eq!(requests.len(), 7);
        let list = |i: usize| texts(&requests[i].messages);
        let lines = list(2);
        assert_eq!(lines[0], "lime");
        assert_eq!(lines[2], "pear");
        assert!(lines[4].starts_with(&format!(
            "[hya] Reference material from {id} (reported sources ["
        )));
        assert!(lines[4].ends_with("combined") && lines[5].ends_with("local"));
        assert_eq!(lines[6], "find lime");
        assert_eq!(list(3), [a, "one", b, "two", "find lime", "three", "plain"]);
        assert!(list(4)[0].ends_with("media received"));
        assert!(list(6)[0].ends_with("tool received"));
        assert!(!requests[6].tools.is_empty());
        for (req, notes) in requests.iter().zip([0, 0, 2, 0, 1, 0, 1]) {
            assert!(
                req.system
                    .as_deref()
                    .unwrap()
                    .ends_with(&format!("hook saw {notes}"))
            );
        }
        let events = engine.replay(s).await.unwrap();
        let log = serde_json::to_string(&events).unwrap();
        assert!(!log.contains("combined") && !log.contains("hook saw"));
        configure_context(f, id, "", "official");
        refresh.refresh_module_grants().await;
        assert!(turn(f, &engine, s, "revoked").await.is_err());
        configure_context(f, id, "", "by_id");
        assert!(turn(f, &engine, s, "not restored").await.is_err());
        assert_eq!(observer.0.load(Ordering::Relaxed), 7);
    }
    // A new subtree inherits its parent's selection but starts with its own history.
    let provider = Arc::new(FakeProvider::scripted_turns(vec![
        FakeStep::text_round("ok");
        2
    ]));
    let observer = Arc::new(Observe::default());
    let engine = host(f, refresh, provider.clone(), &observer);
    let parent = session(f, &engine, None).await;
    turn(f, &engine, parent, "parent only").await.unwrap();
    let child = session(f, &engine, Some(parent)).await;
    std::fs::write(refresh.config_file(), format!(
        "schema_version = 3\n[engine.modules]\ncontext = 'builtin'\n[engine.grants.by_id]\n{id:?} = ['context']\n"
    )).unwrap();
    turn(f, &engine, child, "note").await.unwrap();
    let requests = provider.requests();
    let lines = texts(&requests[1].messages);
    assert_eq!(lines.len(), 2);
    assert!(lines[0].ends_with("extra") && lines[1] == "note");

    configure_context(f, id, "", "by_id");
    let failing = Arc::new(FailFirst {
        status: 503,
        calls: AtomicUsize::new(0),
    });
    let observer = Arc::new(Observe::default());
    let engine = host(f, refresh, failing.clone(), &observer);
    let s = session(f, &engine, None).await;
    turn(f, &engine, s, "note").await.unwrap();
    assert_eq!(failing.calls.load(Ordering::Relaxed), 2);
    assert_eq!(observer.0.load(Ordering::Relaxed), 1);

    for (prompt, policy, success) in [
        ("bad ref", "on_failure = 'builtin'", false),
        ("duplicate", "on_failure = 'builtin'", false),
        ("omit", "on_failure = 'builtin'", false),
        (
            "note",
            "on_failure = 'builtin'\nmax_output_bytes = 6",
            false,
        ),
        ("fail build", "", false),
        ("fail build", "on_failure = 'builtin'", true),
    ] {
        configure_context(f, id, policy, "by_id");
        let provider = Arc::new(FakeProvider::scripted(FakeStep::text_round("done")));
        let observer = Arc::new(Observe::default());
        let engine = host(f, refresh, provider.clone(), &observer);
        let s = session(f, &engine, None).await;
        let result = turn(f, &engine, s, prompt).await;
        assert_eq!(result.is_ok(), success, "{id} {prompt}: {result:?}");
        assert_eq!(observer.0.load(Ordering::Relaxed), usize::from(success));
        assert_eq!(provider.requests().len(), usize::from(success));
        let events = engine.replay(s).await.unwrap();
        let fallbacks: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.event {
                Event::Extension { kind, payload, .. } if kind == "module_fallback" => {
                    Some(payload)
                }
                _ => None,
            })
            .collect();
        assert_eq!(fallbacks.len(), usize::from(success));
        if success {
            assert_eq!(fallbacks[0]["slot"], "context");
            assert_eq!(texts(&provider.requests()[0].messages), [prompt]);
        }
    }
    configure_context(f, id, "", "by_id");
    let provider = Arc::new(
        FakeProvider::scripted(FakeStep::text_round("done")).with_max_context(100_000_000),
    );
    let observer = Arc::new(Observe::default());
    let engine =
        host(f, refresh, provider.clone(), &observer).with_compact_max_context(100_000_000);
    let s = session(f, &engine, None).await;
    engine
        .admit_user_prompt(s, "x".repeat(17_000_000) + "終")
        .await
        .unwrap();
    turn(f, &engine, s, "verify large").await.unwrap();
    assert!(texts(&provider.requests()[0].messages)[0].ends_with("large received"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_context() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &prepare("engine", "apis, services")).await;
    exercise(&f, &refresh, NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_context() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &process(&f, "pure")).await;
    exercise(&f, &refresh, PROCESS).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_context_decisions_never_reach_hooks_or_the_model() {
    for case in [
        "double terminal",
        "early end",
        "timeout",
        "cancel",
        "revoke",
    ] {
        let f = Fixture::build_without_direct_load().await;
        let (refresh, _) = install(&f, &process(&f, "pure")).await;
        configure_context(
            &f,
            PROCESS,
            if case == "timeout" {
                "timeout_ms = 100\non_failure = 'builtin'"
            } else {
                "on_failure = 'builtin'"
            },
            "by_id",
        );
        let provider = Arc::new(FakeProvider::scripted(FakeStep::text_round("unexpected")));
        let observer = Arc::new(Observe::default());
        let engine = host(&f, &refresh, provider.clone(), &observer);
        let s = session(&f, &engine, None).await;
        let prompt = match case {
            "double terminal" | "early end" => case,
            _ => "block",
        };
        engine.admit_user_prompt(s, prompt.into()).await.unwrap();
        let token = CancellationToken::new();
        let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
        let (result, ()) = tokio::join!(engine.run_turn(s, &agent, token.clone()), async {
            if matches!(case, "cancel" | "revoke") {
                tokio::time::timeout(Duration::from_secs(3), async {
                    while !f._dir.path().join("started").exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
                if case == "cancel" {
                    token.cancel();
                } else {
                    configure_context(&f, PROCESS, "", "official");
                    refresh.refresh_module_grants().await;
                }
            }
        });
        assert!(
            result.is_err() || matches!(result, Ok(FinishReason::Cancelled)),
            "{case} {result:?}"
        );
        assert_eq!(observer.0.load(Ordering::Relaxed), 0, "{case}");
        assert!(provider.requests().is_empty());
        let events = engine.replay(s).await.unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(&e.event, Event::Extension {kind,..} if kind=="module_fallback"))
        );
    }
}

#[cfg(feature = "builtins")]
#[path = "context_cost.rs"]
mod cost;
