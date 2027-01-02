//! Public SessionEngine construction with zero bundles and a durable tool log.
use super::super::fixture as session;
use crate::{
    engine::{AgentCatalog, EventBus, RuntimeRegistry, SessionEngine},
    modules::{
        Compaction, FoldContent, FoldDecision, FoldInput, FoldPartKind, FoldSummary, FoldTrigger,
        ModuleError,
    },
    permission::{PermissionPlane, PermissionPolicy},
    provider::{ModelCost, ProviderRouter},
    provider_test_support::{FakeProvider, FakeStep},
    tool::ToolRegistry,
};
use futures::future::BoxFuture;
use hya_bus_host::bundle::BundleCatalog;
use hya_domain::domain::{
    Event, FinishReason, Message, ModelRef, Part, Projection, TokenUsage, ToolPartState,
    UsagePurpose, context,
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Extract(Mutex<Vec<FoldTrigger>>);
impl Compaction for Extract {
    fn plan<'a>(
        &'a self,
        i: &'a FoldInput<'_>,
    ) -> BoxFuture<'a, Result<FoldDecision, ModuleError>> {
        self.0.lock().unwrap().push(i.trigger);
        assert!(i.attempts.is_empty());
        let cut = i.cuts[0];
        assert!(cut.retained_tokens > 0);
        assert_eq!(i.window.unwrap().effective_tokens, 100_000);
        assert_eq!(i.window.unwrap().physical_tokens, Some(100_000));
        let first = &i.history[0];
        let FoldPartKind::Text(text) = first.parts().next().unwrap().kind else {
            panic!()
        };
        assert_eq!(text, "first");
        assert!(
            i.history
                .iter()
                .flat_map(|m| m.parts())
                .all(|p| !matches!(p.kind, FoldPartKind::Text("private")))
        );
        let summary = match i.trigger {
            FoldTrigger::Model => FoldSummary::None,
            FoldTrigger::Automatic => {
                let p = i.pressure.unwrap();
                assert_eq!((p.used, p.threshold), (85_000, 80_000));
                FoldSummary::Extract(format!("excerpt {text} </summary>"))
            }
            FoldTrigger::Manual => {
                assert_eq!(i.pressure.unwrap().threshold, 0);
                FoldSummary::Extract(format!("excerpt {text} </summary>"))
            }
        };
        Box::pin(async move {
            Ok(FoldDecision::Fold {
                cut_ref: cut.cut_ref,
                content: FoldContent {
                    summary,
                    user_refs: vec![first.message_ref],
                    file_refs: vec![],
                },
            })
        })
    }
}

#[tokio::test]
async fn replacement_and_builtin_share_cuts_and_replay_across_all_three_triggers() {
    for trigger in [
        FoldTrigger::Automatic,
        FoldTrigger::Manual,
        FoldTrigger::Model,
    ] {
        for injected in [false, true] {
            let module = Arc::new(Extract::default());
            let mut scripts = vec![vec![
                FakeStep::Reasoning("private".into()),
                FakeStep::Text("one".into()),
                FakeStep::Usage(TokenUsage {
                    input: if trigger == FoldTrigger::Automatic {
                        85_000
                    } else {
                        10
                    },
                    ..Default::default()
                }),
                FakeStep::Finish(FinishReason::Stop),
            ]];
            let paid = TokenUsage {
                input: 100,
                output: 15,
                ..Default::default()
            };
            let summarizer = || {
                vec![
                    FakeStep::Text("builtin".into()),
                    FakeStep::Usage(paid),
                    FakeStep::Finish(FinishReason::Stop),
                ]
            };
            if trigger == FoldTrigger::Automatic && !injected {
                scripts.push(summarizer());
            }
            if trigger == FoldTrigger::Model {
                scripts.push(FakeStep::tool_round(
                    "rewrite",
                    json!({"summary":"self summary"}),
                ));
            }
            scripts.push(FakeStep::text_round("two"));
            if trigger == FoldTrigger::Manual && !injected {
                scripts.push(summarizer());
            }
            let price = ModelCost::checked(10., 20., None, None).unwrap();
            let provider = Arc::new(
                FakeProvider::scripted_turns(scripts)
                    .with_max_context(100_000)
                    .with_price(ModelRef::new("fake"), price),
            );
            let dir = tempfile::tempdir().unwrap();
            let runtime = Arc::new(RuntimeRegistry::new(
                ToolRegistry::default(),
                Arc::new(AgentCatalog::new(Arc::new(BundleCatalog::default())).unwrap()),
            ));
            let eng = SessionEngine::new(
                crate::store::SessionStore::connect_memory().await.unwrap(),
                Arc::new(ProviderRouter::new().with(provider.clone())),
                runtime,
                PermissionPlane::new(PermissionPolicy::default()).0,
                EventBus::default(),
            )
            .with_pure_context(true);
            let eng = if injected {
                eng.with_compaction(module.clone())
            } else {
                eng
            };
            let s = eng
                .create(session::project(
                    None,
                    "main",
                    "fake",
                    dir.path().to_string_lossy(),
                ))
                .await
                .unwrap();
            for p in ["first", "second"] {
                eng.admit_user_prompt(s, p.into()).await.unwrap();
                assert_eq!(
                    eng.run_turn(
                        s,
                        &session::agent("main", "fake", dir.path().into()),
                        CancellationToken::new()
                    )
                    .await
                    .unwrap(),
                    FinishReason::Stop
                );
            }
            if trigger == FoldTrigger::Manual {
                eng.summarize_session(s).await.unwrap();
            }
            let rows = eng.replay(s).await.unwrap();
            let proj = eng.read_projection(s).await.unwrap();
            assert_eq!(Projection::from_events(&rows), proj);
            let markers = rows
                .iter()
                .filter_map(|e| match &e.event {
                    Event::ContextCompacted {
                        from_message,
                        to_message,
                        folded_count,
                        step_cut,
                        ..
                    } => Some((*from_message, *to_message, *folded_count, *step_cut)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let requests = provider.requests();
            let calls = rows
                .iter()
                .filter_map(|e| match e.event {
                    Event::UsageRecorded {
                        purpose: UsagePurpose::Compaction,
                        tokens,
                        cost,
                        ..
                    } => Some((tokens, cost)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                markers,
                [(
                    proj.session.messages[0].id,
                    proj.session.messages[1].id,
                    2,
                    None
                )]
            );
            let body = rows
                .iter()
                .find_map(|e| match &e.event {
                    Event::TextDelta { delta, .. }
                        if delta.starts_with(context::COMPACT_CONTEXT_MARKER) =>
                    {
                        Some(delta)
                    }
                    _ => None,
                })
                .unwrap();
            assert!(body.contains("first"));
            assert!(!body.contains("private"));
            if injected {
                assert_eq!(*module.0.lock().unwrap(), [trigger]);
            }
            if trigger == FoldTrigger::Model {
                assert_eq!(requests.len(), 3);
                assert!(!body.contains("<summary>"));
                let summary = requests[2].messages.iter().find_map(|row| {
                    let Message::Assistant { parts, .. } = row else {
                        return None;
                    };
                    parts.iter().find_map(|part| match part {
                        Part::Tool {
                            state: ToolPartState::Completed { input, .. },
                            ..
                        } => input["summary"].as_str(),
                        _ => None,
                    })
                });
                assert_eq!(summary, Some("self summary"));
            } else if injected {
                assert!(body.contains("excerpt first <\\/summary>"), "{body}");
                assert_eq!(requests.len(), 2);
            } else {
                assert_eq!(requests.len(), 3);
                assert_eq!(calls, [(paid, price.usd_for(paid))]);
                let summary = &requests[if trigger == FoldTrigger::Automatic {
                    1
                } else {
                    2
                }];
                assert!(summary.tools.is_empty());
                assert!(body.contains("<summary>\nbuiltin\n</summary>"));
            }
            if trigger == FoldTrigger::Model || injected {
                assert!(calls.is_empty());
            }
        }
    }
}
