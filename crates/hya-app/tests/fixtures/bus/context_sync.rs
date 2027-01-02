//! Compare both SDKs with the original borrowed input before any edits.
use super::*;
use hya_domain::domain::{Role, ToolPartState};
use hya_engine::modules::{
    ContextBuilder, ContextInput, ContextItem, ContextKind, ContextOrigin, ContextPart,
    ContextPlan, ModuleBinding,
};
use serde_json::Value;

fn encode(part: ContextPart<'_>, refs: &mut Vec<u64>) -> Value {
    let (name, state, result_ref) = match part {
        ContextPart::Text(s) => return json!(["text", s]),
        ContextPart::Reasoning(s) => return json!(["reasoning", s]),
        ContextPart::Media {
            media_type,
            data,
            filename,
        } => return json!(["media", media_type, filename, data]),
        ContextPart::Tool {
            name,
            state,
            result_ref,
        } => (name, state, result_ref),
    };
    refs.extend(result_ref);
    match state {
        ToolPartState::Pending { input } => {
            json!(["tool", name, 1, input.to_string(), null, null, null])
        }
        ToolPartState::Running { input } => {
            json!(["tool", name, 2, input.to_string(), null, null, null])
        }
        ToolPartState::Error {
            input,
            value,
            message,
        } => {
            let details = value.as_ref().map(Value::to_string);
            json!([
                "tool",
                name,
                4,
                input.to_string(),
                details,
                null,
                ["error", message]
            ])
        }
        ToolPartState::Completed {
            input,
            output,
            time_ms,
        } => {
            let data = if let Some(text) = output.as_str() {
                json!(["text", text])
            } else {
                json!(["json", output.to_string()])
            };
            json!(["tool", name, 3, input.to_string(), null, time_ms, data])
        }
    }
}

fn fields(input: &ContextInput<'_>) -> Value {
    let tools = input
        .tools
        .iter()
        .map(|t| {
            json!([
                t.name.as_str(),
                t.description,
                t.input_schema.to_string(),
                t.output_schema.as_ref().map(Value::to_string)
            ])
        })
        .collect::<Vec<_>>();
    let units = input
        .units
        .iter()
        .map(|u| {
            let kind = match u.kind {
                ContextKind::Summary => 1,
                ContextKind::HistoryTurn => 2,
                ContextKind::ActiveTurn => 3,
                ContextKind::Notice => 4,
            };
            let batches = u
                .messages
                .iter()
                .map(|m| {
                    let origin = match m.origin {
                        ContextOrigin::Summary => 1,
                        ContextOrigin::User => 2,
                        ContextOrigin::Steering => 3,
                        ContextOrigin::Assistant => 4,
                        ContextOrigin::Notice => 5,
                    };
                    let role = match m.role {
                        Role::User => 1,
                        Role::Assistant => 2,
                        Role::System => 3,
                    };
                    let mut refs = Vec::new();
                    let parts = m
                        .parts()
                        .map(|part| encode(part, &mut refs))
                        .collect::<Vec<_>>();
                    json!([origin, role, m.batch, refs, parts])
                })
                .collect::<Vec<_>>();
            json!([u.unit_ref, kind, u.required, u.estimated_tokens, batches])
        })
        .collect::<Vec<_>>();
    json!([
        input.model.as_str(),
        input.budget.max_context,
        input.budget.overhead_tokens,
        input.budget.reserved_output_tokens,
        input.system,
        tools,
        units
    ])
}

struct Compared {
    inner: Arc<dyn ContextBuilder>,
    prefixes: Mutex<Vec<usize>>,
    pause: bool,
    ready: Notify,
    resume: Notify,
}

impl ContextBuilder for Compared {
    fn binding(&self) -> Option<&ModuleBinding> {
        self.inner.binding()
    }

    fn build<'a>(
        &'a self,
        input: &'a ContextInput<'_>,
    ) -> BoxFuture<'a, Result<ContextPlan, ModuleError>> {
        Box::pin(async move {
            let transfer = input.transfer.as_ref().unwrap();
            let ContextPlan::Compose { items } = self.inner.build(input).await? else {
                panic!("expected snapshot");
            };
            let [
                ContextItem::Inject { text, .. },
                ContextItem::Use { unit_ref, .. },
            ] = items.as_slice()
            else {
                panic!("expected one snapshot and the current unit");
            };
            assert_eq!(*unit_ref, input.units.last().unwrap().unit_ref);
            assert_eq!(serde_json::from_str::<Value>(text).unwrap(), fields(input));
            assert_eq!(transfer.keep == 0, transfer.base.is_none());
            assert_eq!(transfer.replace_prompt, transfer.keep == 0);
            let first = {
                let mut prefixes = self.prefixes.lock().unwrap();
                prefixes.push(transfer.keep);
                prefixes.len() == 1
            };
            if first && self.pause {
                self.ready.notify_one();
                self.resume.notified().await;
            }
            // Keep the diagnostic outside the request, hooks and replay.
            Ok(ContextPlan::Preserve)
        })
    }
}

async fn exercise(f: &Fixture, refresh: &InstalledBundleRefresh, id: &str) {
    let mut cases = Vec::new();
    for policy in [
        "",
        "cache_bytes = 65536",
        "cache_bytes = 0",
        "cache_bytes = 1",
    ] {
        configure_context(f, id, policy, "by_id");
        let provider = Arc::new(
            FakeProvider::scripted_turns(vec![
                FakeStep::tool_round("read", json!({"path":"hello.txt"})),
                FakeStep::tool_round("read", json!({"path":"hello.txt"})),
                FakeStep::tool_round("read", json!({"path":"hello.txt"})),
                FakeStep::text_round("done"),
            ])
            .with_max_context(1_000_000),
        );
        let observer = Arc::new(Observe::default());
        let engine = SessionEngine::new(
            f.store.clone(),
            Arc::new(ProviderRouter::new().with(provider.clone())),
            f.engine.runtime_registry(),
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        )
        .with_hook_chain(HookChain::new(vec![
            HookEntry::new(observer.clone()).with_chat_params_hook(observer.clone()),
        ]));
        let session = session(f, &engine, None).await;
        let table = refresh.bind(session, &Arc::default()).await.unwrap();
        let builder = Arc::new(Compared {
            inner: table.context.clone().unwrap(),
            prefixes: Mutex::default(),
            pause: policy.is_empty(),
            ready: Notify::new(),
            resume: Notify::new(),
        });
        let engine = engine.with_context_builder(builder.clone());
        // Even the original text of the first session alone exceeds the next
        // budget. A second successful retain forces a miss in the first.
        let previous = if policy.is_empty() {
            "a".repeat(84_000)
        } else {
            policy.into()
        };
        engine.admit_user_prompt(session, previous).await.unwrap();
        engine
            .admit_user_prompt_with_attachments(
                session,
                MessageId::new(),
                "echo context".into(),
                vec![PromptAttachment {
                    name: "photo.png".into(),
                    mime: "image/png".into(),
                    data: b"\x89PNG\r\n\x1a\nctx".to_vec(),
                    path: None,
                }],
            )
            .await
            .unwrap();
        cases.push((engine, session, builder, provider, observer));
    }
    let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
    let run = |i: usize| {
        let (engine, session, ..) = &cases[i];
        engine.run_turn(*session, &agent, CancellationToken::new())
    };
    let first = &cases[0].2;
    let (old, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run(0), async {
            first.ready.notified().await;
            assert_eq!(run(1).await.unwrap(), FinishReason::Stop);
            first.resume.notify_one();
        })
    })
    .await
    .unwrap();
    assert_eq!(old.unwrap(), FinishReason::Stop);
    for i in [2, 3] {
        assert_eq!(run(i).await.unwrap(), FinishReason::Stop);
    }
    for (i, (engine, s, builder, provider, observer)) in cases.into_iter().enumerate() {
        let prefixes = builder.prefixes.lock().unwrap().clone();
        assert_eq!(prefixes.len(), 4);
        assert_eq!(prefixes[0], 0);
        assert!(
            prefixes[1..].iter().all(|&k| (k > 0) == (i < 2)),
            "{i} {prefixes:?}"
        );
        assert_eq!(observer.0.load(Ordering::Relaxed), 4);
        let requests = provider.requests();
        assert_eq!(requests.len(), 4);
        for req in &requests {
            assert_eq!(texts(&req.messages)[1], "echo context");
            assert!(req.system.as_deref().unwrap().ends_with("hook saw 0"));
        }
        let events = engine.replay(s).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e.event, Event::ToolResult { .. }))
                .count(),
            3
        );
        assert!(!serde_json::to_string(&events).unwrap().contains("hook saw"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_reconstruction() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &prepare("engine", "apis, services")).await;
    exercise(&f, &refresh, NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_reconstruction() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &process(&f, "pure")).await;
    exercise(&f, &refresh, PROCESS).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_sync_never_reaches_the_model_or_allows_recovery() {
    for (case, accepted) in [
        ("wrong target", 0),
        ("no base", 0),
        ("double terminal", 0),
        ("wrong repair", 1),
        ("double repair", 1),
        ("early result", 1),
    ] {
        let f = Fixture::build_without_direct_load().await;
        let (refresh, _) = install(&f, &process_variant(&f, "pure", 2 << 20, case)).await;
        configure_context(&f, PROCESS, "on_failure = 'builtin'", "by_id");
        let observer = Arc::new(Observe::default());
        let provider = Arc::new(FakeProvider::scripted_turns(vec![
            FakeStep::tool_round("read", json!({"path":"hello.txt"})),
            FakeStep::text_round("unreachable"),
        ]));
        let engine = host(&f, &refresh, provider.clone(), &observer);
        let s = session(&f, &engine, None).await;
        let result = turn(&f, &engine, s, case).await;
        assert!(result.is_err(), "{case} {result:?}");
        assert_eq!(observer.0.load(Ordering::Relaxed), accepted, "{case}");
        assert_eq!(provider.requests().len(), accepted, "{case}");
    }
}
