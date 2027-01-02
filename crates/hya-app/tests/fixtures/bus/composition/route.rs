//! An external context plan runs before the full-history hook. Only the
//! post-hook request can reach a serving route, including on stream retry.
use super::*;
use crate::engine::{
    CategoryEntry, HookChain, HookEntry, SessionInit,
    hooks::{
        ChatParamsContext, ChatParamsHook, ChatParamsScalarPatch, ChatParamsScope, ChatParamsState,
    },
};
use crate::provider::{ModelCost, ReasoningEffort as Effort};
use crate::tool::host_runtime::NativeModelFallbackInput;
use hya_domain::domain::{Message, Part, PartId, Projection, TokenUsage, UsagePurpose};
use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
struct ProviderLog(Mutex<Vec<CompletionRequest>>);
#[async_trait::async_trait]
impl Provider for ProviderLog {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self, m: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            reasoning_request: true,
            usage_reporting: true,
            max_context: if m.as_str() == "tiny" { 2048 } else { 200_000 },
            cost: ModelCost::checked(if m.as_str() == "z" { 2.0 } else { 4.0 }, 8.0, None, None),
            ..Default::default()
        })
    }
    fn reasoning_default(&self, _: &ModelRef) -> Option<Effort> {
        Some(Effort::Medium)
    }
    fn supports_reasoning_effort(&self, _: &ModelRef, e: Effort) -> Option<bool> {
        Some(matches!(e, Effort::Low | Effort::Medium | Effort::High))
    }
    async fn stream(
        &self,
        r: CompletionRequest,
        s: SessionId,
        m: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let mut requests = self.0.lock().unwrap();
        requests.push(r);
        let mut steps = match requests.len() {
            1 | 4 => {
                return Err(ProviderError::HttpStatus {
                    status: 503,
                    message: "private body".into(),
                    retry_after: None,
                });
            }
            2 => {
                return Ok(Box::pin(futures::stream::once(async {
                    Err(ProviderError::StreamInterrupted("dropped".into()))
                })));
            }
            3 => vec![
                FakeStep::tool("read", json!({"path":"hello.txt"})),
                FakeStep::tool("grep", json!({"pattern":"fixture"})),
                FakeStep::tool("write", json!({"path":"forbidden","content":"no"})),
                FakeStep::Finish(FinishReason::ToolCalls),
            ],
            _ => FakeStep::text_round("Finished."),
        };
        steps.insert(
            steps.len() - 1,
            FakeStep::Usage(TokenUsage {
                input: 30,
                output: 10,
                ..Default::default()
            }),
        );
        let events = FakeProvider::materialize(&steps, s, m);
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

struct Rewrite {
    tiny: bool,
    patches: AtomicUsize,
    fallbacks: AtomicUsize,
}
impl NativeHook for Rewrite {
    fn id(&self) -> &str {
        "rewrite-view"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ChatParams, HookPoint::ModelFallback]
    }
    fn model_fallback<'a>(
        &'a self,
        i: NativeModelFallbackInput,
    ) -> BoxFuture<'a, Result<Option<ModelRef>, HostError>> {
        Box::pin(async move {
            let model = if self.tiny { "tiny" } else { "x" };
            assert_eq!(i.model.as_str(), model);
            assert_eq!(i.tried, [ModelRef::new(model)]);
            assert!(!i.error_message.contains("private body"));
            self.fallbacks.fetch_add(1, Ordering::Relaxed);
            Ok((!self.tiny).then(|| "z#high".into()))
        })
    }
}
impl ChatParamsHook for Rewrite {
    fn patch_chat_params<'a, 'b>(
        &'a self,
        _: &'a ChatParamsContext,
        state: &'a mut ChatParamsState<'b>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let n = self.patches.fetch_add(1, Ordering::Relaxed);
            let request = state.request();
            assert_eq!(request.model.as_str(), "b");
            assert!(!request.system.as_deref().unwrap().contains("<tools>"));
            let tools = &request.tools;
            assert!(
                tools.iter().any(|t| t.name.as_str() == "grep")
                    && tools.iter().any(|t| t.name.as_str() == "read")
            );
            assert!(!tools.iter().any(|t| t.name.as_str() == "write"));
            let view = serde_json::to_string(&request.messages).unwrap();
            assert!(view.contains("extra") && view.contains("note"), "{view}");
            assert!(!view.contains("edited message"));
            if n != 0 {
                return;
            }
            let final_tools = tools
                .iter()
                .filter(|t| t.name.as_str() != "grep")
                .cloned()
                .collect();
            let prompt = Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "edited message".into(),
                }],
            };
            state.replace_messages(ChatParamsScope::FullHistory, vec![prompt]);
            state.replace_tools(final_tools);
            state.patch_scalars(ChatParamsScalarPatch {
                model: Some(if self.tiny { "tiny" } else { "x#high" }.into()),
                reasoning: Some(Some(Effort::High)),
                system: Some(Some(if self.tiny {
                    "expanded system ".repeat(3000)
                } else {
                    "edited instructions".into()
                })),
                max_output_tokens: Some(Some(256)),
                ..Default::default()
            });
        })
    }
}

async fn exercise(layout: Layout, tiny: bool) {
    let f = Fixture::build_without_direct_load().await;
    let refresh = layout.publish(&f).await;
    let calls = Arc::new(Calls::default());
    let observer = Arc::new(Observe {
        layout,
        refresh,
        calls: calls.clone(),
    });
    let provider = Arc::new(ProviderLog::default());
    let rewrite = Arc::new(Rewrite {
        tiny,
        patches: AtomicUsize::new(0),
        fallbacks: AtomicUsize::new(0),
    });
    let role = CategoryEntry::from_candidates(&["a".into(), "b".into(), "c".into()]).unwrap();
    let engine = test_engine(&f, provider.clone())
        .with_module_source(observer)
        .with_model_categories(Arc::new(CategoryRegistry::from_entries(
            [("lead".into(), role)].into(),
        )))
        .with_model_fallbacks(HashMap::from([("x".into(), vec!["x".into(), "y".into()])]))
        .with_round_retry_waits(&[Duration::ZERO])
        .with_hook_chain(HookChain::new(vec![
            HookEntry::new(rewrite.clone()).with_chat_params_hook(rewrite.clone()),
        ]));
    let s = engine
        .create_initialized(
            None,
            crate::fixtures::project(None, "build", "a", f._dir.path().to_string_lossy()),
            SessionInit {
                model_role: Some("lead".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut agent = crate::fixtures::agent("build", "a", f._dir.path().into());
    agent.system_prompt = "initial instructions".into();
    engine.admit_user_prompt(s, "note".into()).await.unwrap();
    let result = engine.run_turn(s, &agent, CancellationToken::new()).await;
    let requests = std::mem::take(&mut *provider.0.lock().unwrap());
    let attempts: Vec<_> = requests.iter().map(|r| r.model.as_str()).collect();
    let log = engine.replay(s).await.unwrap();
    let builds = std::mem::take(&mut *calls.builds.lock().unwrap());
    assert_eq!(
        calls.tools.lock().unwrap().as_slice(),
        ["b"],
        "{layout:?}: {result:?}"
    );
    if tiny {
        assert!(requests.is_empty(), "{attempts:?}");
        assert_eq!(builds.len(), 1);
        assert_eq!(rewrite.fallbacks.load(Ordering::Relaxed), 1);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("context window"), "{error}");
        return;
    }
    assert_eq!(
        attempts,
        ["x", "z", "z", "b", "c"],
        "{layout:?}: {result:?}"
    );
    assert_eq!(result.unwrap(), FinishReason::Stop);
    assert_eq!(rewrite.patches.load(Ordering::Relaxed), 2);
    assert_eq!(rewrite.fallbacks.load(Ordering::Relaxed), 1);
    assert_eq!(
        calls.effort.lock().unwrap().as_slice(),
        ["x", "z", "b", "c"]
    );
    assert_eq!(builds.len(), 2, "{builds:?}");
    assert!(builds.iter().all(|b| b.model == "b"));
    assert_eq!(builds[0].base, None);
    assert!(builds[0].replace_prompt);
    assert_ne!(builds[0].target, builds[1].target);
    // The retry notice is an extension. It invalidates the transcript prefix
    // for the next step, while the retry itself reuses the assembled request.
    assert_eq!(log.iter().filter(|r|matches!(&r.event,Event::Extension{bundle,kind,..} if bundle=="hya/engine" && kind=="round_retry")).count(),1);
    assert_eq!(builds[1].keep, 0);
    assert!(builds[1].base.is_none() && builds[1].replace_prompt);
    for (n, req) in requests.iter().enumerate() {
        assert_eq!(req.reasoning, Some(Effort::Low));
        let system = req.system.as_deref().unwrap();
        assert!(
            system.contains("- read:") && !system.contains("- write:"),
            "{system}"
        );
        let names: Vec<_> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"read") && !names.contains(&"write"));
        assert_eq!(names.contains(&"grep"), n >= 3);
        assert_eq!(system.contains("- grep:"), n >= 3);
        if n < 3 {
            assert!(system.starts_with("edited instructions\n\n<tools>"));
            assert_eq!(req.messages.len(), 1);
            assert!(
                matches!(&req.messages[0],Message::User{parts,..} if matches!(parts.as_slice(),[Part::Text{text,..}] if text=="edited message"))
            );
        }
    }
    assert_eq!(requests[1].messages, requests[2].messages);
    assert!(!f._dir.path().join("forbidden").exists());
    let mut pending = BTreeMap::new();
    let (mut succeeded, mut rejected, mut usage) = (vec![], vec![], vec![]);
    for row in &log {
        match &row.event {
            Event::ToolCallRequested { call, name, .. } => {
                pending.insert(*call, name.as_str());
            }
            Event::ToolError {
                call,
                value: Some(error),
                ..
            } => {
                assert_eq!(error["error"]["code"], "TOOL_UNAVAILABLE");
                rejected.push(pending.remove(call).unwrap());
            }
            Event::ToolResult { call, .. } => succeeded.push(pending.remove(call).unwrap()),
            Event::UsageRecorded {
                purpose: UsagePurpose::Turn,
                tokens,
                cost,
                ..
            } => {
                assert_eq!((tokens.input, tokens.output), (30, 10));
                usage.push(*cost);
            }
            _ => {}
        }
    }
    rejected.sort_unstable();
    assert_eq!(rejected, ["grep", "write"]);
    assert_eq!(succeeded, ["read"]);
    assert!(pending.is_empty());
    assert_eq!(usage.len(), 2);
    assert!(usage[0] < usage[1]);
    let replayed = Projection::from_events(&log);
    assert_eq!(replayed, engine.read_projection(s).await.unwrap());
    assert_eq!(replayed.session.model.unwrap().as_str(), "a");
    let persisted = serde_json::to_string(&log).unwrap();
    for ephemeral in ["edited instructions", "edited message", "private body"] {
        assert!(!persisted.contains(ephemeral));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn scoped_patches_and_retries_share_one_validated_request() {
    for layout in LAYOUTS {
        exercise(layout, false).await;
        exercise(layout, true).await;
    }
}
