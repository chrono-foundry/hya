#![allow(clippy::unwrap_used)]
use super::{SessionEngine, fixture as fixtures};
use crate::{
    engine::{
        EventBus,
        test_support::{runtime, stand_in_registry},
    },
    permission::{PermissionPlane, PermissionPolicy},
    provider::ProviderRouter,
    provider_test_support::{FakeProvider, FakeStep},
};

use crate::{
    engine::{
        HookChain, HookEntry, HookPoint, NativeHook,
        hooks::{ChatParamsContext, ChatParamsHook, ChatParamsScalarPatch, ChatParamsState},
    },
    modules::{
        ContextBuilder, ContextInput, ContextItem, ContextKind, ContextPart, ContextPlan,
        ModuleError,
    },
};
use futures::future::BoxFuture;
use hya_domain::domain::{Message, Part, Projection, Role, context::current_turn_start};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio_util::sync::CancellationToken;

async fn engine(provider: Arc<FakeProvider>) -> SessionEngine {
    SessionEngine::new(
        crate::store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(provider)),
        runtime(stand_in_registry()),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    )
    .with_pure_context(true)
}

#[derive(Default)]
struct Observe(Mutex<Vec<Vec<Message>>>);
impl NativeHook for Observe {
    fn id(&self) -> &str {
        "observe"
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
            self.0
                .lock()
                .unwrap()
                .push(state.request().messages.clone());
            state.patch_scalars(ChatParamsScalarPatch {
                system: Some(Some(format!(
                    "{}\nextra",
                    state.request().system.as_deref().unwrap()
                ))),
                ..Default::default()
            });
        })
    }
}

struct Relevant(AtomicUsize);
impl ContextBuilder for Relevant {
    fn build<'a>(
        &'a self,
        input: &'a ContextInput<'_>,
    ) -> BoxFuture<'a, Result<ContextPlan, ModuleError>> {
        Box::pin(async move {
            assert_eq!(input.model.as_str(), "fake");
            assert_eq!(input.budget.max_context, Some(200_000));
            assert!(!input.system.ends_with("extra"));
            assert!(input.units.iter().all(|u| u.estimated_tokens > 0));
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            if n == 3 {
                let last = input.units.last().unwrap();
                let feedback = last.messages.last().unwrap();
                assert_eq!(feedback.role, Role::User);
                assert_eq!(feedback.origin, crate::modules::ContextOrigin::Notice);
                assert!(
                    last.messages
                        .iter()
                        .flat_map(|m| m.parts())
                        .any(|p| matches!(
                            p,
                            ContextPart::Tool {
                                name: "missing",
                                ..
                            }
                        ))
                );
            }
            if n != 2 {
                return Ok(ContextPlan::Preserve);
            }
            let [a, b, active] = input.units else {
                return Err(ModuleError::InvalidDecision);
            };
            assert_eq!(active.kind, ContextKind::ActiveTurn);
            assert!(active.required && !a.required && !b.required);
            let mut history = [a, b];
            history.sort_by_key(|u| {
                !u.messages[0]
                    .parts()
                    .any(|p| matches!(p, ContextPart::Text("lime")))
            });
            let keep = |unit_ref| ContextItem::Use {
                unit_ref,
                limits: vec![],
            };
            Ok(ContextPlan::Compose {
                items: vec![
                    keep(history[0].unit_ref),
                    keep(history[1].unit_ref),
                    ContextItem::Inject {
                        text: "combined notes".into(),
                        sources: vec![a.unit_ref, b.unit_ref],
                    },
                    ContextItem::Inject {
                        text: "local note".into(),
                        sources: vec![],
                    },
                    keep(active.unit_ref),
                ],
            })
        })
    }
}

fn lines(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .flat_map(|message| match message {
            Message::Assistant { parts, .. } | Message::User { parts, .. } => parts.as_slice(),
            Message::System { .. } => &[],
        })
        .filter_map(|part| match part {
            Part::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn builder_precedes_hooks_and_preserves_tool_history_and_replay() {
    for (replace, first, second) in [
        (false, "pear", "lime"),
        (true, "pear", "lime"),
        (true, "lime", "pear"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeProvider::scripted_turns(vec![
            FakeStep::text_round("one"),
            FakeStep::text_round("two"),
            FakeStep::tool_round("missing", serde_json::json!({"n": 1})),
            FakeStep::text_round("done"),
        ]));
        let observe = Arc::new(Observe::default());
        let builder = Arc::new(Relevant(AtomicUsize::new(0)));
        let mut host = engine(provider.clone())
            .await
            .with_hook_chain(HookChain::new(vec![
                HookEntry::new(observe.clone()).with_chat_params_hook(observe.clone()),
            ]));
        if replace {
            host = host.with_context_builder(builder.clone());
        }
        let session = host
            .create(fixtures::project(
                None,
                "resident",
                "fake",
                dir.path().to_string_lossy(),
            ))
            .await
            .unwrap();
        for prompt in [first, second, "find lime"] {
            host.admit_user_prompt(session, prompt.into())
                .await
                .unwrap();
            host.run_turn(
                session,
                &fixtures::agent("resident", "fake", dir.path().into()),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        }
        let requests = provider.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            builder.0.load(Ordering::SeqCst),
            if replace { 4 } else { 0 }
        );
        let seen = observe.0.lock().unwrap().clone();
        assert_eq!(seen.len(), requests.len());
        for (observed, req) in seen.iter().zip(&requests) {
            assert_eq!(observed, &req.messages);
            assert!(req.system.as_ref().unwrap().ends_with("\nextra"));
            assert_eq!(req.system.as_ref().unwrap().matches("\nextra").count(), 1);
        }
        let texts = lines(&seen[2]);
        if replace {
            let expected = if first == "lime" {
                ["lime", "one", "pear", "two"]
            } else {
                ["lime", "two", "pear", "one"]
            };
            assert_eq!(texts[..4], expected);
            assert!(texts[4].contains("embedded") && texts[4].ends_with("combined notes"));
            assert!(texts[5].ends_with("local note"));
            assert_eq!(texts[6], "find lime");
            assert!(matches!(&seen[2][1], Message::Assistant { .. }));
            assert_eq!(current_turn_start(&seen[2]), Some(6));
        } else {
            assert_eq!(texts, [first, "one", second, "two", "find lime"]);
        }
        let restored = lines(&seen[3]);
        assert_eq!(restored[..5], [first, "one", second, "two", "find lime"]);
        assert_eq!(restored.len(), 6);
        assert!(restored[5].starts_with("[hya] Tool feedback:"));
        assert_eq!(current_turn_start(&seen[3]), Some(4));
        let events = host.replay(session).await.unwrap();
        let projection = host.read_projection(session).await.unwrap();
        assert_eq!(projection, Projection::from_events(&events));
        assert_eq!(
            projection
                .session
                .messages
                .iter()
                .filter(|m| m.role == Role::User)
                .count(),
            3
        );
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains("combined notes")
        );
    }
}

struct Invalid;
impl ContextBuilder for Invalid {
    fn build<'a>(
        &'a self,
        _: &'a ContextInput<'_>,
    ) -> BoxFuture<'a, Result<ContextPlan, ModuleError>> {
        Box::pin(async { Ok(ContextPlan::Compose { items: Vec::new() }) })
    }
}

#[tokio::test]
async fn omitting_current_input_fails_before_hooks_and_provider() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(FakeProvider::scripted(FakeStep::text_round("wrong")));
    let observe = Arc::new(Observe::default());
    let host = engine(provider.clone())
        .await
        .with_context_builder(Arc::new(Invalid))
        .with_hook_chain(HookChain::new(vec![
            HookEntry::new(observe.clone()).with_chat_params_hook(observe.clone()),
        ]));
    let session = host
        .create(fixtures::project(
            None,
            "resident",
            "fake",
            dir.path().to_string_lossy(),
        ))
        .await
        .unwrap();
    host.admit_user_prompt(session, "keep".into())
        .await
        .unwrap();
    let error = host
        .run_turn(
            session,
            &fixtures::agent("resident", "fake", dir.path().into()),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("invalid module decision"),
        "{error}"
    );
    assert!(provider.requests().is_empty());
    assert!(observe.0.lock().unwrap().is_empty());
}

struct Rewrite(bool);
impl NativeHook for Rewrite {
    fn id(&self) -> &str {
        "rewrite"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ChatParams]
    }
}

impl ChatParamsHook for Rewrite {
    fn patch_chat_params<'a, 'b>(
        &'a self,
        _: &'a ChatParamsContext,
        state: &'a mut ChatParamsState<'b>,
    ) -> BoxFuture<'a, ()> {
        use crate::engine::hooks::ChatParamsScope;
        use hya_domain::domain::{MessageId, PartId, ToolCallId, ToolName, ToolPartState};
        Box::pin(async move {
            assert_eq!(lines(&state.request().messages), ["original"]);
            let part = if self.0 {
                Part::Tool {
                    id: PartId::new(),
                    call_id: ToolCallId::new(),
                    name: ToolName::new("read"),
                    state: ToolPartState::Running {
                        input: serde_json::Value::Null,
                    },
                    provider_data: None,
                }
            } else {
                Part::Text {
                    id: PartId::new(),
                    text: "replacement".into(),
                }
            };
            state.replace_messages(
                ChatParamsScope::FullHistory,
                vec![Message::User {
                    id: MessageId::new(),
                    parts: vec![part],
                }],
            );
        })
    }
}

#[tokio::test]
async fn history_hook_can_replace_the_current_input_but_cannot_forge_a_tool_batch() {
    for invalid in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeProvider::scripted(FakeStep::text_round("done")));
        let hook = Arc::new(Rewrite(invalid));
        let host = engine(provider.clone())
            .await
            .with_context_builder(Arc::new(Relevant(AtomicUsize::new(0))))
            .with_hook_chain(HookChain::new(vec![
                HookEntry::new(hook.clone()).with_chat_params_hook(hook),
            ]));
        let session = host
            .create(fixtures::project(
                None,
                "resident",
                "fake",
                dir.path().to_string_lossy(),
            ))
            .await
            .unwrap();
        host.admit_user_prompt(session, "original".into())
            .await
            .unwrap();
        let result = host
            .run_turn(
                session,
                &fixtures::agent("resident", "fake", dir.path().into()),
                CancellationToken::new(),
            )
            .await;
        if invalid {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("invalid chat.params history")
            );
            assert!(provider.requests().is_empty());
        } else {
            result.unwrap();
            assert_eq!(lines(&provider.requests()[0].messages), ["replacement"]);
        }
        let events = host.replay(session).await.unwrap();
        let serialized = serde_json::to_string(&events).unwrap();
        assert!(serialized.contains("original") && !serialized.contains("replacement"));
    }
}

struct Hung(crate::modules::ModuleBinding, tokio::sync::Notify);
impl ContextBuilder for Hung {
    fn binding(&self) -> Option<&crate::modules::ModuleBinding> {
        Some(&self.0)
    }
    fn build<'a>(
        &'a self,
        _: &'a ContextInput<'_>,
    ) -> BoxFuture<'a, Result<ContextPlan, ModuleError>> {
        self.1.notify_one();
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn revoking_a_grant_ends_a_context_decision_that_never_returns() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(FakeProvider::scripted(FakeStep::text_round("unexpected")));
    let builder = Arc::new(Hung(
        crate::modules::ModuleBinding {
            provider: "test/context".into(),
            max_output_bytes: 1024,
            fallback: true,
            revoked: CancellationToken::new(),
        },
        Default::default(),
    ));
    let engine = engine(provider.clone())
        .await
        .with_context_builder(builder.clone());
    let agent = fixtures::agent("resident", "fake", dir.path().to_path_buf());
    let s = engine
        .create(fixtures::project(
            None,
            agent.name.clone(),
            agent.model.clone(),
            dir.path().to_string_lossy(),
        ))
        .await
        .unwrap();
    engine.admit_user_prompt(s, "go".into()).await.unwrap();
    let (result, ()) = tokio::join!(
        engine.run_turn(s, &agent, CancellationToken::new()),
        async {
            builder.1.notified().await;
            builder.0.revoked.cancel();
        }
    );
    let error = result.unwrap_err().to_string();
    assert!(error.contains("module cancelled"), "{error}");
    assert!(provider.requests().is_empty());
}
