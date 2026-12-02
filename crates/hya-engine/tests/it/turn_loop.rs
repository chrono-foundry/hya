//! Core turn loop, streaming delta/snapshot parity, kernel context rewrite,
//! single-active-turn serialization, and event-sourced todo projection.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::support;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::{StreamExt, stream};
use hya_engine::{AgentSpec, CoreError, CreateSession, EventBus, SessionEngine};
use hya_proto::{
    AgentName, Envelope, Event, FinishReason, Message, MessageId, MessageProjection, ModelRef,
    Part, PartId, PartProjection, Projection, Role, SessionId, SessionProjection, TodoItem,
    TodoStatus, TokenUsage, ToolPartState,
};
use hya_provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
};
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_store::SessionStore;
use hya_tool::{Action, Mode, PermissionPlane, PermissionRules, Rule};
use serde_json::json;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

fn rewrite_count(envelopes: &[Envelope]) -> usize {
    envelopes
        .iter()
        .filter(|e| matches!(e.event, Event::ContextCompacted { .. }))
        .count()
}

#[tokio::test]
async fn text_tool_result_text_round_trip_and_order() {
    let dir = support::TestDir::new("turn-roundtrip");
    let file = dir.path().join("foo.txt");
    tokio::fs::write(&file, "42 lines").await.unwrap();
    let path = file.to_string_lossy().into_owned();
    let read_input = json!({ "path": path });

    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::Text("I'll read it".into()),
            FakeStep::ToolCall {
                name: "read".into(),
                input: read_input.clone(),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![
            FakeStep::Text("The file says 42 lines".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ]);
    let engine = support::engine_with_provider(
        Arc::new(provider),
        PermissionRules::new(vec![Rule::new(Action::Read, "/**", Mode::Allow)]),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine
        .admit_user_prompt(session, "read foo.txt".into())
        .await
        .unwrap();
    assert_eq!(
        engine
            .run_turn(
                session,
                &support::agent_spec("build", "fake", dir.path()),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        FinishReason::Stop
    );

    let events = engine.store().replay(session).await.unwrap();
    assert!(events.iter().any(|res| {
        let Event::ToolResult { call: res_call, .. } = &res.event else {
            return false;
        };
        events.iter().any(|req| {
            matches!(
                &req.event,
                Event::ToolCallRequested { call, name, input, .. }
                    if call == res_call && name.as_str() == "read" && input == &read_input
            )
        })
    }));
    let proj = engine.store().read_projection(session).await.unwrap();
    let assistant = proj
        .session
        .messages
        .iter()
        .find(|m| m.role == Role::Assistant)
        .unwrap();
    let kinds: Vec<_> = assistant
        .parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            PartProjection::Tool {
                name,
                state: ToolPartState::Completed { output, .. },
                ..
            } if name.as_str() == "read" && output["output"] == "42 lines" => Some("<read>"),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, ["I'll read it", "<read>", "The file says 42 lines"]);
}

#[tokio::test]
async fn turn_continues_past_twenty_five_tool_rounds() {
    let dir = support::TestDir::new("turn-26-rounds");
    let mut scripts: Vec<_> = (0..26)
        .map(|_| {
            vec![
                FakeStep::ToolCall {
                    name: "unknown".into(),
                    input: json!({}),
                },
                FakeStep::Finish(FinishReason::ToolCalls),
            ]
        })
        .collect();
    scripts.push(vec![
        FakeStep::Text("continued after twenty-five tool rounds".into()),
        FakeStep::Finish(FinishReason::Stop),
    ]);
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted_turns(scripts)),
        PermissionRules::default(),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    assert_eq!(
        engine
            .run_turn(
                session,
                &support::agent_spec("build", "fake", dir.path()),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        FinishReason::Stop
    );
    assert_eq!(
        support::assistant_text(&engine, session).await,
        "continued after twenty-five tool rounds"
    );
}

#[tokio::test]
async fn cancel_provider_error_and_usage_record_on_assistant_projection() {
    let dir = support::TestDir::new("turn-outcomes");

    // 1. Pre-cancelled turn finishes Cancelled.
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted_turns(vec![vec![
            FakeStep::Text("hi".into()),
            FakeStep::Finish(FinishReason::Stop),
        ]])),
        PermissionRules::default(),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        engine
            .run_turn(
                session,
                &support::agent_spec("build", "fake", dir.path()),
                cancel
            )
            .await
            .unwrap(),
        FinishReason::Cancelled
    );

    // 2. Provider usage is recorded on assistant projection.
    let usage = TokenUsage {
        input: 11,
        output: 3,
        reasoning: 2,
        cache_read: 5,
        cache_write: 0,
        reasoning_unknown: false,
    };
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted_turns(vec![vec![
            FakeStep::Text("hi".into()),
            FakeStep::Usage(usage),
            FakeStep::Finish(FinishReason::Stop),
        ]])),
        PermissionRules::default(),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine
        .run_turn(
            session,
            &support::agent_spec("build", "fake", dir.path()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let proj = engine.store().read_projection(session).await.unwrap();
    assert_eq!(
        proj.session
            .messages
            .iter()
            .find(|m| m.role == Role::Assistant)
            .unwrap()
            .tokens,
        Some(usage)
    );

    // 3. Unresolved model surfaces error and still closes assistant message with Error.
    let engine = support::engine_with_router_and_runtime(
        Arc::new(ProviderRouter::new()),
        support::builtin_test_runtime(),
        PermissionRules::default(),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "no-such-model", dir.path()).await;
    engine
        .admit_user_prompt(session, "hello".into())
        .await
        .unwrap();
    assert!(
        engine
            .run_turn(
                session,
                &support::agent_spec("build", "no-such-model", dir.path()),
                CancellationToken::new(),
            )
            .await
            .is_err()
    );
    let proj = engine.store().read_projection(session).await.unwrap();
    assert_eq!(
        proj.session
            .messages
            .iter()
            .find(|m| m.role == Role::Assistant)
            .unwrap()
            .finish,
        Some(FinishReason::Error)
    );
}

#[tokio::test]
async fn kernel_rewrite_persists_and_does_not_repeat_next_turn() {
    let dir = support::TestDir::new("turn-rewrite");
    let provider = Arc::new(
        FakeProvider::scripted_turns(vec![
            vec![
                FakeStep::Text("detail across the earlier turn ".repeat(7_000)),
                FakeStep::Finish(FinishReason::Stop),
            ],
            vec![
                FakeStep::Text("second".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
            vec![
                FakeStep::Text("third".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
        ])
        .with_max_context(40_000),
    );
    let engine = support::engine_with_provider(provider.clone(), PermissionRules::default()).await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    let agent = support::agent_spec("build", "fake", dir.path());

    for prompt in ["ORIGINAL_PROMPT_0", "NEXT_PROMPT_1", "THIRD_PROMPT"] {
        engine
            .admit_user_prompt(session, prompt.into())
            .await
            .unwrap();
        engine
            .run_turn(session, &agent, CancellationToken::new())
            .await
            .unwrap();
    }

    let envelopes = engine.replay(session).await.unwrap();
    let records: Vec<_> = envelopes
        .iter()
        .filter_map(|e| match &e.event {
            Event::ContextCompacted {
                message,
                strategy,
                from_message,
                to_message,
                folded_count,
                threshold,
                ..
            } => Some((
                *message,
                *strategy,
                *from_message,
                *to_message,
                *folded_count,
                *threshold,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(records.len(), 1);
    let (marker_id, strategy, from_msg, to_msg, folded_count, threshold) = records[0];
    assert_eq!(
        (strategy, threshold),
        (hya_proto::CompactionStrategy::Rewrite, 32_000)
    );

    let proj = Projection::from_events(&envelopes);
    let marker = proj
        .session
        .messages
        .iter()
        .find(|m| m.id == marker_id)
        .unwrap();
    assert_eq!(marker.role, Role::System);
    let marker_text: String = marker
        .parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        marker_text.starts_with("HYA_COMPACTED_CONTEXT")
            && marker_text.contains("ORIGINAL_PROMPT_0")
    );
    let ids: Vec<_> = proj.session.messages.iter().map(|m| m.id).collect();
    let from_idx = ids.iter().position(|id| *id == from_msg).unwrap();
    let to_idx = ids.iter().position(|id| *id == to_msg).unwrap();
    assert_eq!(to_idx - from_idx + 1, folded_count as usize);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    for req in &requests[1..] {
        assert!(!format!("{req:?}").contains("detail across the earlier turn"));
    }
}

/// A reducer's tool-output overrides become the tool part's eviction notice,
/// whichever bundle registered the reducer.
#[tokio::test]
async fn reducer_tool_output_overrides_replace_the_tool_output() {
    struct NoteReducer;
    impl hya_runtime_abi::ProjectionReducer for NoteReducer {
        fn bundle_id(&self) -> &str {
            "acme/notes"
        }
        fn apply(
            &self,
            _state: &mut serde_json::Value,
            _event: &hya_runtime_abi::ExtensionEventContext,
        ) -> Result<(), hya_runtime_abi::HostError> {
            Ok(())
        }
        fn tool_output_overrides(
            &self,
            event: &hya_runtime_abi::ExtensionEventContext,
        ) -> Vec<hya_runtime_abi::ToolOutputOverride> {
            vec![hya_runtime_abi::ToolOutputOverride {
                part: serde_json::from_value(event.payload["part"].clone()).unwrap(),
                output: "[noted]".into(),
            }]
        }
    }

    let dir = support::TestDir::new("turn-output-override");
    let file = dir.path().join("note.txt");
    tokio::fs::write(&file, "hello\n").await.unwrap();
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted_turns(vec![
            vec![
                FakeStep::ToolCall {
                    name: "read".into(),
                    input: json!({ "path": file.to_string_lossy() }),
                },
                FakeStep::Finish(FinishReason::ToolCalls),
            ],
            vec![
                FakeStep::Text("read it".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
        ])),
        PermissionRules::new(vec![Rule::new(Action::Read, "/**", Mode::Allow)]),
    )
    .await;
    engine
        .register_native_projection_reducers(vec![Arc::new(NoteReducer)])
        .unwrap();
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine
        .admit_user_prompt(session, "read the note".into())
        .await
        .unwrap();
    engine
        .run_turn(
            session,
            &support::agent_spec("build", "fake", dir.path()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let tool_part = |projection: &Projection| {
        projection
            .session
            .messages
            .iter()
            .flat_map(|row| row.parts.iter())
            .find_map(|part| match part {
                PartProjection::Tool {
                    id,
                    eviction_notice,
                    ..
                } => Some((*id, eviction_notice.clone())),
                _ => None,
            })
            .unwrap()
    };
    let (part, notice) = tool_part(&engine.read_projection(session).await.unwrap());
    assert_eq!(notice, None);

    engine
        .store()
        .append_events(
            session,
            vec![Event::Extension {
                session,
                bundle: "acme/notes".into(),
                kind: "noted".into(),
                payload: json!({ "part": part }),
            }],
        )
        .await
        .unwrap();
    let (_, notice) = tool_part(&engine.read_projection(session).await.unwrap());
    assert_eq!(notice.as_deref(), Some("[noted]"));
}

struct OpaqueReasoningRoute {
    inner: FakeProvider,
    blob: String,
    max_context: Arc<AtomicU32>,
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

#[async_trait]
impl Provider for OpaqueReasoningRoute {
    fn id(&self) -> &str {
        "fake"
    }

    fn capabilities(&self, _model: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            max_context: self.max_context.load(Ordering::SeqCst),
            ..Capabilities::default()
        })
    }

    fn reasoning_replay_policy(&self) -> hya_provider::ReasoningReplayPolicy {
        hya_provider::ReasoningReplayPolicy::ProviderData
    }

    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.requests.lock().unwrap().push(req.clone());
        let blob = self.blob.clone();
        let stream = self.inner.stream(req, session, message).await?;
        Ok(Box::pin(stream.map(move |event| match event {
            Ok(Event::ReasoningEnd {
                session,
                message,
                part,
                ..
            }) => Ok(Event::ReasoningEnd {
                session,
                message,
                part,
                provider_data: Some(json!({
                    "type": "reasoning",
                    "id": part.to_string(),
                    "encrypted_content": blob,
                })),
            }),
            other => other,
        })))
    }
}

#[tokio::test]
async fn kernel_rewrite_runs_before_preflight_rejects_under_threshold_provider_count() {
    struct CompactTokenizerRoute {
        inner: OpaqueReasoningRoute,
    }
    #[async_trait]
    impl Provider for CompactTokenizerRoute {
        fn id(&self) -> &str {
            "fake"
        }
        fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
            let mut caps = self.inner.capabilities(model)?;
            caps.usage_reporting = true;
            Some(caps)
        }
        fn reasoning_replay_policy(&self) -> hya_provider::ReasoningReplayPolicy {
            self.inner.reasoning_replay_policy()
        }
        async fn stream(
            &self,
            req: CompletionRequest,
            session: SessionId,
            message: MessageId,
        ) -> Result<EventStream, ProviderError> {
            let tokenizer = hya_engine::tokens::TokenAccounting::default();
            let estimated = tokenizer.estimate_with_reasoning_policy(
                &req.messages,
                hya_provider::ReasoningReplayPolicy::ProviderData,
            );
            let reported = (estimated * 68) / 100;
            let stream = self.inner.stream(req, session, message).await?;
            Ok(Box::pin(stream.map(move |event| match event {
                Ok(Event::MessageFinished {
                    session,
                    message,
                    role,
                    finish,
                    cause,
                    ..
                }) => Ok(Event::MessageFinished {
                    session,
                    message,
                    role,
                    finish,
                    tokens: Some(TokenUsage {
                        input: reported as u64,
                        output: 100,
                        ..TokenUsage::default()
                    }),
                    cause,
                }),
                other => other,
            })))
        }
    }

    let dir = support::TestDir::new("turn-preflight-rewrite");
    let file = dir.path().join("small.txt");
    tokio::fs::write(&file, "ok").await.unwrap();
    let path = file.to_string_lossy().into_owned();
    let tokenizer = hya_engine::tokens::TokenAccounting::default();
    let unit = "lorem ipsum dolor sit amet ".repeat(100);
    let blob = unit.repeat(20_000 / tokenizer.tokenizer().count_text(&unit) + 1);
    let item_tokens = tokenizer.tokenizer().count_text(&blob);
    let max_context = u32::try_from(item_tokens * 4 + item_tokens * 3 / 4).unwrap();
    let mut scripts: Vec<_> = (0..6)
        .map(|step| {
            vec![
                FakeStep::Reasoning(format!("thinking step {step}")),
                FakeStep::ToolCall {
                    name: "read".into(),
                    input: json!({ "path": path }),
                },
                FakeStep::Finish(FinishReason::ToolCalls),
            ]
        })
        .collect();
    scripts.push(vec![
        FakeStep::Text("done".into()),
        FakeStep::Finish(FinishReason::Stop),
    ]);
    let route = CompactTokenizerRoute {
        inner: OpaqueReasoningRoute {
            inner: FakeProvider::scripted_turns(scripts),
            blob,
            max_context: Arc::new(AtomicU32::new(max_context)),
            requests: Arc::new(Mutex::new(Vec::new())),
        },
    };
    let engine = support::engine_with_provider(
        Arc::new(route),
        PermissionRules::new(vec![Rule::new(Action::Read, "/**", Mode::Allow)]),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine
        .admit_user_prompt(session, "work".into())
        .await
        .unwrap();
    assert_eq!(
        engine
            .run_turn(
                session,
                &support::agent_spec("build", "fake", dir.path()),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        FinishReason::Stop
    );
    assert!(rewrite_count(&engine.replay(session).await.unwrap()) > 0);
}

#[tokio::test]
async fn invalid_tool_argument_json_fails_without_running() {
    use hya_provider::Protocol as _;
    let decoded = |args: &str| {
        let args = serde_json::to_string(args).unwrap();
        let mut decoder =
            hya_provider::OpenAiChatProtocol.decoder(SessionId::new(), MessageId::new(), None);
        let mut events = decoder
            .push(&format!(
                r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":0,"id":"c","function":{{"name":"x","arguments":{args}}}}}]}},"finish_reason":"length"}}]}}"#
            ))
            .unwrap();
        events.extend(decoder.finish().unwrap());
        events
            .into_iter()
            .find_map(|e| match e {
                Event::ToolCallRequested { input, .. } => Some(input),
                _ => None,
            })
            .unwrap()
    };

    #[derive(Default)]
    struct Optional(AtomicUsize);
    #[async_trait]
    impl hya_tool::Tool for Optional {
        fn name(&self) -> &str {
            "optional"
        }
        fn schema(&self) -> hya_proto::ToolSchema {
            hya_proto::ToolSchema {
                name: hya_proto::ToolName::new("optional"),
                description: "optional args".into(),
                input_schema: json!({"type": "object", "properties": {"note": {"type": "string"}}}),
                output_schema: None,
            }
        }
        async fn execute(
            &self,
            _: &hya_tool::ToolCtx,
            _: serde_json::Value,
        ) -> Result<serde_json::Value, hya_tool::ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!("ran"))
        }
    }

    let dir = support::TestDir::new("turn-bad-json");
    let provider = Arc::new(FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "read".into(),
                input: decoded(r#"{"filePath":"a"#),
            },
            FakeStep::Finish(FinishReason::Length),
        ],
        vec![
            FakeStep::ToolCall {
                name: "optional".into(),
                input: decoded(r#"{"note":"a"}}"#),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![
            FakeStep::Text("done".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ]));
    let tools = support::stand_in_registry();
    let optional = Arc::new(Optional::default());
    tools.register(optional.clone()).unwrap();
    let engine = support::engine_with_router_and_runtime(
        Arc::new(ProviderRouter::new().with(provider.clone())),
        support::test_runtime(Arc::new(tools)),
        PermissionRules::new(vec![
            Rule::new(Action::Tool, "*", Mode::Allow),
            Rule::new(Action::Read, "/**", Mode::Allow),
        ]),
    )
    .await;
    let session = support::create_root_session(&engine, "general", "fake", dir.path()).await;
    engine
        .admit_user_prompt(session, "call".into())
        .await
        .unwrap();
    assert_eq!(
        engine
            .run_turn(
                session,
                &support::agent_spec("general", "fake", dir.path()),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        FinishReason::Stop
    );
    assert_eq!(optional.0.load(Ordering::SeqCst), 0);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    for (request, err_msg) in [
        (
            &requests[1],
            "EOF while parsing a string at line 1 column 14",
        ),
        (&requests[2], "trailing characters at line 1 column 13"),
    ] {
        let msg = request
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::Assistant { parts, .. } => Some(parts),
                _ => None,
            })
            .flatten()
            .filter_map(|p| match p {
                Part::Tool {
                    state: ToolPartState::Error { message, .. },
                    ..
                } => Some(message.as_str()),
                _ => None,
            })
            .next_back()
            .unwrap();
        assert_eq!(
            msg,
            format!(
                "arguments are not valid JSON: {err_msg}. Nothing was run; call the tool \
                 again with its arguments as one valid JSON object."
            )
        );
    }
}

// ---------------------------------------------------------------------------
// Stream round: live deltas, snapshots, partial failure, reasoning replay
// ---------------------------------------------------------------------------

struct GatedDeltaProvider {
    release: Arc<Notify>,
    request: Arc<Mutex<Option<CompletionRequest>>>,
}

#[async_trait]
impl Provider for GatedDeltaProvider {
    fn id(&self) -> &str {
        "gated-delta"
    }
    fn capabilities(&self, _model: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            ..Capabilities::default()
        })
    }
    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        *self.request.lock().unwrap() = Some(req);
        let part = PartId::new();
        let events = vec![
            Event::TextStart {
                session,
                message,
                part,
            },
            Event::TextDelta {
                session,
                message,
                part,
                delta: "hello".into(),
            },
            Event::TextDelta {
                session,
                message,
                part,
                delta: " world".into(),
            },
            Event::TextEnd {
                session,
                message,
                part,
            },
            Event::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
        ];
        let release = Arc::clone(&self.release);
        Ok(Box::pin(stream::unfold(
            (events.into_iter(), 0usize),
            move |(mut events, index)| {
                let release = Arc::clone(&release);
                async move {
                    let event = events.next()?;
                    if index == 2 {
                        release.notified().await;
                    }
                    Some((Ok(event), (events, index + 1)))
                }
            },
        )))
    }
}

struct PartialFailureProvider;

#[async_trait]
impl Provider for PartialFailureProvider {
    fn id(&self) -> &str {
        "partial-failure"
    }
    fn capabilities(&self, _model: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            ..Capabilities::default()
        })
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let reasoning = PartId::new();
        let part = PartId::new();
        Ok(Box::pin(stream::iter([
            Ok(Event::ReasoningStart {
                session,
                message,
                part: reasoning,
                reason: None,
            }),
            Ok(Event::ReasoningDelta {
                session,
                message,
                part: reasoning,
                delta: "partial thought".into(),
            }),
            Ok(Event::TextStart {
                session,
                message,
                part,
            }),
            Ok(Event::TextDelta {
                session,
                message,
                part,
                delta: "partial".into(),
            }),
            Err(ProviderError::Decode("invalid event payload".into())),
        ])))
    }
}

async fn next_text_delta(live: &mut broadcast::Receiver<Envelope>, expected: &str) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Event::TextDelta { delta, .. } = live.recv().await.unwrap().event
                && delta == expected
            {
                return;
            }
        }
    })
    .await
    .expect("live delta");
}

#[tokio::test]
async fn live_delta_flood_does_not_lag_host_observers() {
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted(vec![])),
        PermissionRules::default(),
    )
    .await;
    let host = engine.host_runtime();
    let mut durable = host.event_bus().subscribe().unwrap();
    let mut client = engine.bus().subscribe_stream();
    let session = SessionId::new();
    let message = MessageId::new();
    let part = PartId::new();
    let lifecycle = Envelope {
        seq: hya_proto::EventSeq(1),
        ts_millis: 0,
        event: Event::TextStart {
            session,
            message,
            part,
        },
    };
    engine.publish_envelopes(vec![lifecycle.clone()]);
    let deltas = [
        Event::TextDelta {
            session,
            message,
            part,
            delta: "text".into(),
        },
        Event::ReasoningDelta {
            session,
            message,
            part,
            delta: "reason".into(),
        },
        Event::ToolInputDelta {
            session,
            message,
            part,
            call: hya_proto::ToolCallId::new(),
            name: "read".into(),
            delta: "{}".into(),
        },
    ];
    for i in 0..engine.bus().capacity() * 2 {
        engine.publish_envelopes(vec![Envelope {
            seq: hya_proto::EventSeq(0),
            ts_millis: 0,
            event: deltas[i % deltas.len()].clone(),
        }]);
    }

    assert!(matches!(
        client.try_recv(),
        Err(broadcast::error::TryRecvError::Lagged(_))
    ));
    assert_eq!(durable.try_recv().unwrap(), lifecycle);
    assert!(matches!(
        durable.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn stream_deltas_are_live_while_replay_commits_snapshots_once() {
    let dir = support::TestDir::new("stream-live");

    // 1. Live text deltas arrive before completion; replay commits final snapshot once.
    let release = Arc::new(Notify::new());
    let engine = Arc::new(
        support::engine_with_provider(
            Arc::new(GatedDeltaProvider {
                release: Arc::clone(&release),
                request: Arc::new(Mutex::new(None)),
            }),
            PermissionRules::default(),
        )
        .await,
    );
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine
        .admit_user_prompt(session, "stream".into())
        .await
        .unwrap();
    let mut live = engine.bus().subscribe_stream();
    let runner = engine.clone();
    let agent = support::agent_spec("build", "fake", dir.path());
    let turn = tokio::spawn(async move {
        runner
            .run_turn(session, &agent, CancellationToken::new())
            .await
    });
    next_text_delta(&mut live, "hello").await;
    assert!(!turn.is_finished());
    release.notify_one();
    assert_eq!(turn.await.unwrap().unwrap(), FinishReason::Stop);
    next_text_delta(&mut live, " world").await;

    let replay = engine.store().replay(session).await.unwrap();
    let assistant_id = replay.iter().find_map(|e| match e.event {
        Event::MessageStarted {
            message,
            role: Role::Assistant,
            ..
        } => Some(message),
        _ => None,
    });
    assert_eq!(
        support::assistant_text(&engine, session).await,
        "hello world"
    );
    let durable_deltas = replay
        .iter()
        .filter(|e| matches!(e.event, Event::TextDelta { message, .. } if Some(message) == assistant_id))
        .count();
    assert!(durable_deltas <= 1);

    // 2. Reasoning deltas snapshot once without durable ReasoningDelta entries.
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted(vec![
            FakeStep::Reasoning("think one and two".into()),
            FakeStep::Finish(FinishReason::Stop),
        ])),
        PermissionRules::default(),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine
        .admit_user_prompt(session, "reasoning".into())
        .await
        .unwrap();
    engine
        .run_turn(
            session,
            &support::agent_spec("build", "fake", dir.path()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let replay = engine.store().replay(session).await.unwrap();
    assert_eq!(
        replay
            .iter()
            .filter(|e| matches!(
                e.event,
                Event::ReasoningStart { .. }
                    | Event::ReasoningReplace { .. }
                    | Event::ReasoningEnd { .. }
            ))
            .count(),
        3
    );
    assert!(
        !replay
            .iter()
            .any(|e| matches!(e.event, Event::ReasoningDelta { .. }))
    );

    // 3. Partial text and reasoning persist on mid-stream decode failure.
    let engine =
        support::engine_with_provider(Arc::new(PartialFailureProvider), PermissionRules::default())
            .await;
    let session =
        support::create_root_session(&engine, "build", "partial-failure", dir.path()).await;
    engine
        .admit_user_prompt(session, "fail".into())
        .await
        .unwrap();
    assert!(
        engine
            .run_turn(
                session,
                &support::agent_spec("build", "partial-failure", dir.path()),
                CancellationToken::new(),
            )
            .await
            .is_err()
    );
    let replay = engine.store().replay(session).await.unwrap();
    let proj = Projection::from_events(&replay);
    let assistant = proj
        .session
        .messages
        .iter()
        .find(|m| m.role == Role::Assistant)
        .unwrap();
    assert_eq!(assistant.finish, Some(FinishReason::Error));
    assert!(
        assistant
            .parts
            .iter()
            .any(|p| matches!(p, PartProjection::Text { text, .. } if text == "partial"))
    );
    assert!(
        assistant.parts.iter().any(
            |p| matches!(p, PartProjection::Reasoning { text, .. } if text == "partial thought")
        )
    );
}

#[tokio::test]
async fn tool_arguments_stream_live_and_late_subscribers_recover_full_input() {
    struct GatedArgsProvider {
        inner: FakeProvider,
        resume: Arc<Notify>,
    }
    #[async_trait]
    impl Provider for GatedArgsProvider {
        fn id(&self) -> &str {
            self.inner.id()
        }
        fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
            self.inner.capabilities(model)
        }
        async fn stream(
            &self,
            req: CompletionRequest,
            session: SessionId,
            message: MessageId,
        ) -> Result<EventStream, ProviderError> {
            let resume = Arc::clone(&self.resume);
            let events = self.inner.stream(req, session, message).await?;
            Ok(Box::pin(events.then(move |event| {
                let resume = Arc::clone(&resume);
                async move {
                    if matches!(&event, Ok(Event::ToolCallRequested { .. })) {
                        resume.notified().await;
                    }
                    event
                }
            })))
        }
    }

    let dir = support::TestDir::new("stream-tool-args");
    let path = dir.path().join("input.txt");
    std::fs::write(&path, "content").unwrap();
    let input = json!({ "path": path });
    let resume = Arc::new(Notify::new());
    let provider = GatedArgsProvider {
        inner: FakeProvider::scripted_turns(vec![
            vec![
                FakeStep::ToolCall {
                    name: "read".into(),
                    input: input.clone(),
                },
                FakeStep::Finish(FinishReason::ToolCalls),
            ],
            vec![
                FakeStep::Text("done".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
        ]),
        resume: Arc::clone(&resume),
    };
    let engine = Arc::new(
        support::engine_with_provider(
            Arc::new(provider),
            PermissionRules::new(vec![Rule::new(Action::Read, "/**", Mode::Allow)]),
        )
        .await,
    );
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine
        .admit_user_prompt(session, "read".into())
        .await
        .unwrap();
    let mut live = engine.bus().subscribe_stream();
    let runner = engine.clone();
    let agent = support::agent_spec("build", "fake", dir.path());
    let turn = tokio::spawn(async move {
        runner
            .run_turn(session, &agent, CancellationToken::new())
            .await
    });
    let (start, delta) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut start = None;
        loop {
            let env = live.recv().await.unwrap();
            match env.event {
                Event::ToolInputStart { .. } => start = Some(env),
                Event::ToolInputDelta { .. } => break (start.unwrap(), env),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(start.seq.0, 0);
    assert_eq!(delta.seq.0, 0);
    assert!(
        matches!(&delta.event, Event::ToolInputDelta { delta, .. } if delta == &input.to_string())
    );
    assert!(!turn.is_finished());

    let mut late = engine.bus().subscribe();
    let pending = engine.store().replay(session).await.unwrap();
    assert!(!pending.iter().any(|e| matches!(
        e.event,
        Event::ToolInputStart { .. }
            | Event::ToolInputDelta { .. }
            | Event::ToolCallRequested { .. }
    )));
    resume.notify_one();
    assert_eq!(turn.await.unwrap().unwrap(), FinishReason::Stop);

    let replay = engine.store().replay(session).await.unwrap();
    assert!(
        !replay
            .iter()
            .any(|e| matches!(e.event, Event::ToolInputDelta { .. }))
    );
    assert_eq!(replay.iter().filter(|e| e.event == start.event).count(), 1);
    let find_input = |events: &[Envelope]| {
        events.iter().find_map(|e| match &e.event {
            Event::ToolCallRequested { input, .. } => Some(input.clone()),
            _ => None,
        })
    };
    assert_eq!(find_input(&replay), Some(input.clone()));
    let mut late_events = Vec::new();
    while let Ok(env) = late.try_recv() {
        late_events.push(env);
    }
    assert_eq!(find_input(&late_events), Some(input));
}

#[tokio::test]
async fn forked_reasoning_provider_data_reaches_next_request() {
    let dir = support::TestDir::new("stream-fork-reasoning");
    let request = Arc::new(Mutex::new(None));
    let release = Arc::new(Notify::new());
    release.notify_one();
    let engine = support::engine_with_provider(
        Arc::new(GatedDeltaProvider {
            release,
            request: Arc::clone(&request),
        }),
        PermissionRules::default(),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    let provider_data = json!({
        "type": "reasoning",
        "id": "rs_123",
        "encrypted_content": "opaque",
    });
    let source = Projection {
        session: SessionProjection {
            messages: vec![MessageProjection {
                id: MessageId::new(),
                role: Role::Assistant,
                agent: None,
                model: None,
                time_created: None,
                time_updated: None,
                config_generation: None,
                last_step_start: None,
                folded_parts: 0,
                finish: Some(FinishReason::Stop),
                tokens: None,
                usage: None,
                files: Vec::new(),
                agents: Vec::new(),
                parts: vec![PartProjection::Reasoning {
                    id: PartId::new(),
                    text: "visible summary".into(),
                    reason: Some("high".into()),
                    provider_data: Some(provider_data.clone()),
                }],
                file_changes: Vec::new(),
                error: None,
                cause: None,
            }],
            ..SessionProjection::default()
        },
        ..Projection::default()
    };
    engine
        .copy_messages_to_session(session, &source, None)
        .await
        .unwrap();
    engine
        .admit_user_prompt(session, "continue".into())
        .await
        .unwrap();
    engine
        .run_turn(
            session,
            &support::agent_spec("build", "fake", dir.path()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let captured = request.lock().unwrap();
    let sent = captured
        .as_ref()
        .unwrap()
        .messages
        .iter()
        .find_map(|m| match m {
            Message::Assistant { parts, .. } => parts.iter().find_map(|p| match p {
                Part::Reasoning { provider_data, .. } => provider_data.as_ref(),
                _ => None,
            }),
            _ => None,
        });
    assert_eq!(sent, Some(&provider_data));
}

// ---------------------------------------------------------------------------
// Single-active-turn serialization
// ---------------------------------------------------------------------------

#[derive(Default)]
struct GateProvider {
    gated: Mutex<HashSet<SessionId>>,
    entered: Notify,
    release: Notify,
    streams: Mutex<HashMap<SessionId, usize>>,
}

impl GateProvider {
    fn gate(&self, session: SessionId) {
        self.gated.lock().unwrap().insert(session);
    }

    fn streams_for(&self, session: SessionId) -> usize {
        self.streams
            .lock()
            .unwrap()
            .get(&session)
            .copied()
            .unwrap_or(0)
    }
}

#[async_trait]
impl Provider for GateProvider {
    fn id(&self) -> &str {
        "hya"
    }
    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        (model.as_str() == "hya/offline").then_some(Capabilities {
            streaming_tool_calls: true,
            usage_reporting: true,
            max_context: 200_000,
            ..Capabilities::default()
        })
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        *self.streams.lock().unwrap().entry(session).or_default() += 1;
        if self.gated.lock().unwrap().remove(&session) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let events = FakeProvider::materialize(
            &[
                FakeStep::Text("ok".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
            session,
            message,
        );
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

async fn gate_engine() -> (Arc<SessionEngine>, AgentSpec, Arc<GateProvider>) {
    let provider = Arc::new(GateProvider::default());
    let engine =
        Arc::new(support::engine_with_provider(provider.clone(), PermissionRules::default()).await);
    let agent = support::agent_spec("hya-task", "hya/offline", "/tmp");
    (engine, agent, provider)
}

async fn make_team_session(
    engine: &SessionEngine,
    parent: Option<SessionId>,
    agent: &str,
) -> SessionId {
    engine
        .create(CreateSession {
            parent,
            agent: AgentName::new(agent),
            model: ModelRef::new("hya/offline"),
            workdir: "/tmp".into(),
            project: None,
            kind: hya_proto::SessionKind::Project,
        })
        .await
        .unwrap()
}

fn max_open_assistant(events: &[Envelope], session: SessionId) -> usize {
    let mut open = HashSet::new();
    let mut max = 0;
    for env in events {
        match &env.event {
            Event::MessageStarted {
                session: s,
                message,
                role: Role::Assistant,
                ..
            } if *s == session => {
                open.insert(*message);
                max = max.max(open.len());
            }
            Event::MessageFinished {
                session: s,
                message,
                role: Role::Assistant,
                ..
            } if *s == session => {
                open.remove(message);
            }
            _ => {}
        }
    }
    max
}

async fn assistant_count(engine: &SessionEngine, session: SessionId, finished: bool) -> usize {
    engine
        .replay(session)
        .await
        .unwrap()
        .iter()
        .filter(|e| {
            if finished {
                matches!(&e.event, Event::MessageFinished { session: s, role: Role::Assistant, .. } if *s == session)
            } else {
                matches!(&e.event, Event::MessageStarted { session: s, role: Role::Assistant, .. } if *s == session)
            }
        })
        .count()
}

#[tokio::test]
async fn concurrent_turns_serialize_queued_cancel_and_claim_error() {
    // 1. Duplicate try_begin_turn is typed TurnAlreadyActive; distinct sessions stay independent.
    let (engine, agent, provider) = gate_engine().await;
    let root = make_team_session(&engine, None, "hya-main").await;
    let other = make_team_session(&engine, None, "hya-main").await;
    let lease = engine.try_begin_turn(root).unwrap();
    assert!(
        matches!(engine.try_begin_turn(root), Err(CoreError::TurnAlreadyActive { session }) if session == root)
    );
    drop(engine.try_begin_turn(other).unwrap());
    drop(lease);
    assert!(!engine.turn_active(root));

    // 2. Concurrent run_turn serializes; a queued turn can be cancelled before starting.
    provider.gate(root);
    engine
        .admit_user_prompt(root, "first".into())
        .await
        .unwrap();
    let first = {
        let (e, a) = (engine.clone(), agent.clone());
        tokio::spawn(async move { e.run_turn(root, &a, CancellationToken::new()).await })
    };
    tokio::time::timeout(Duration::from_secs(5), provider.entered.notified())
        .await
        .unwrap();
    let second = {
        let (e, a) = (engine.clone(), agent.clone());
        tokio::spawn(async move { e.run_turn(root, &a, CancellationToken::new()).await })
    };
    let cancel = CancellationToken::new();
    let cancelled = {
        let (e, a, c) = (engine.clone(), agent.clone(), cancel.clone());
        tokio::spawn(async move { e.run_turn(root, &a, c).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(provider.streams_for(root), 1);
    cancel.cancel();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), cancelled)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        FinishReason::Cancelled
    );
    provider.release.notify_one();
    for task in [first, second] {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            FinishReason::Stop
        );
    }
    let events = engine.replay(root).await.unwrap();
    assert_eq!(assistant_count(&engine, root, false).await, 2);
    assert_eq!(max_open_assistant(&events, root), 1);
}

#[tokio::test]
async fn todo_list_survives_restart_and_builds_on_prior_state() {
    let dir = support::TestDir::new("turn-todo");
    let store = SessionStore::connect_memory().await.unwrap();
    let call_todo = |input: serde_json::Value| {
        vec![
            vec![
                FakeStep::ToolCall {
                    name: "todo".into(),
                    input,
                },
                FakeStep::Finish(FinishReason::ToolCalls),
            ],
            vec![
                FakeStep::Text("ok".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
        ]
    };
    let make_engine = |script: Vec<Vec<FakeStep>>| {
        let (perm, _rx) = PermissionPlane::new(PermissionRules::default());
        support::fixture_engine(
            store.clone(),
            Arc::new(ProviderRouter::new().with(Arc::new(FakeProvider::scripted_turns(script)))),
            support::builtin_test_runtime(),
            perm,
            EventBus::default(),
        )
    };
    async fn run(engine: &SessionEngine, session: SessionId, workdir: &Path) {
        let agent = support::agent_spec("build", "fake", workdir);
        engine
            .admit_user_prompt(session, "go".into())
            .await
            .unwrap();
        engine
            .run_turn(session, &agent, CancellationToken::new())
            .await
            .unwrap();
    }

    let first = make_engine(call_todo(json!({"ops": [
        {"op": "add", "content": "first"},
        {"op": "add", "content": "second"}
    ]})))
    .await;
    let session = support::create_root_session(&first, "build", "fake", dir.path()).await;
    run(&first, session, dir.path()).await;
    drop(first);

    let second = make_engine(call_todo(
        json!({"ops": [{"op": "status", "id": "2", "status": "completed"}]}),
    ))
    .await;
    run(&second, session, dir.path()).await;

    let proj = store.read_projection(session).await.unwrap();
    assert_eq!(
        proj.session.todos,
        Some(vec![
            TodoItem {
                id: "1".into(),
                content: "first".into(),
                status: TodoStatus::Pending
            },
            TodoItem {
                id: "2".into(),
                content: "second".into(),
                status: TodoStatus::Completed
            },
        ])
    );
    assert_eq!(
        store
            .replay(session)
            .await
            .unwrap()
            .iter()
            .filter(|e| matches!(e.event, Event::TodosUpdated { .. }))
            .count(),
        2
    );
}

#[tokio::test]
async fn enabling_observed_reducer_or_bumping_schema_invalidates_snapshots_with_real_seq_and_ts() {
    use hya_runtime_abi::{ExtensionEventContext, HostError, ProjectionReducer};
    use serde_json::Value;

    struct ObserverOnly;
    impl ProjectionReducer for ObserverOnly {
        fn bundle_id(&self) -> &str {
            "acme/observer"
        }
        fn observed_bundles(&self) -> &[&str] {
            &["acme/observed"]
        }
        fn initial_state(&self) -> Value {
            json!({ "seen": [] })
        }
        fn apply(&self, state: &mut Value, event: &ExtensionEventContext) -> Result<(), HostError> {
            state["seen"].as_array_mut().unwrap().push(json!({
                "bundle": event.bundle,
                "seq": event.seq.0,
                "ts_positive": event.ts_millis > 0,
            }));
            Ok(())
        }
    }

    struct ObservedOwner {
        version: u32,
    }
    impl ProjectionReducer for ObservedOwner {
        fn bundle_id(&self) -> &str {
            "acme/observed"
        }
        fn schema_version(&self) -> u32 {
            self.version
        }
        fn initial_state(&self) -> Value {
            json!({ "schema": self.version, "events": [] })
        }
        fn apply(&self, state: &mut Value, event: &ExtensionEventContext) -> Result<(), HostError> {
            state["events"].as_array_mut().unwrap().push(json!({
                "seq": event.seq.0,
                "ts_positive": event.ts_millis > 0,
                "n": event.payload["n"],
            }));
            Ok(())
        }
    }

    let db_path = std::env::temp_dir()
        .join(format!("hya-snap-invalidation-{}.db", SessionId::new()))
        .to_string_lossy()
        .into_owned();
    let make_engine = |store: SessionStore| {
        let (perm, _asks) = PermissionPlane::new(PermissionRules::default());
        SessionEngine::new(
            store,
            Arc::new(ProviderRouter::new().with(Arc::new(FakeProvider::scripted(vec![])))),
            support::builtin_test_runtime(),
            perm,
            EventBus::default(),
        )
    };

    // 1. Engine #1: observer enabled, observed owner ABSENT -> writes durable snapshot.
    let store1 = SessionStore::connect(&db_path).await.unwrap();
    let engine1 = make_engine(store1);
    engine1
        .register_native_projection_reducers(vec![Arc::new(ObserverOnly)])
        .unwrap();
    let session = support::create_root_session(&engine1, "hya-main", "fake", Path::new(".")).await;
    let committed = engine1
        .host_runtime()
        .session_store()
        .append_extension_event(session, "acme/observed", "tick", json!({ "n": 42 }), None)
        .await
        .unwrap();
    let warm1 = engine1.read_projection(session).await.unwrap();
    assert!(!warm1.extensions.contains_key("acme/observed"));
    assert_eq!(
        warm1.extensions["acme/observer"],
        json!({ "seen": [{ "bundle": "acme/observed", "seq": committed.seq.0, "ts_positive": true }] })
    );
    drop(engine1);

    // 2. Engine #2 on SAME DB: enable owner (v1). Stale snapshot MUST invalidate so warm == cold.
    let store2 = SessionStore::connect(&db_path).await.unwrap();
    let engine2 = make_engine(store2);
    engine2
        .register_native_projection_reducers(vec![
            Arc::new(ObserverOnly),
            Arc::new(ObservedOwner { version: 1 }),
        ])
        .unwrap();
    let warm2 = engine2.read_projection(session).await.unwrap();
    assert_eq!(
        warm2.extensions["acme/observed"],
        json!({ "schema": 1, "events": [{ "seq": committed.seq.0, "ts_positive": true, "n": 42 }] })
    );
    let cold_store = SessionStore::connect(&db_path).await.unwrap();
    let cold_engine = make_engine(cold_store);
    cold_engine
        .register_native_projection_reducers(vec![
            Arc::new(ObserverOnly),
            Arc::new(ObservedOwner { version: 1 }),
        ])
        .unwrap();
    let cold_envelopes = cold_engine.replay(session).await.unwrap();
    let cold_proj = cold_engine.read_projection(session).await.unwrap();
    assert_eq!(warm2.last_seq, cold_envelopes.last().unwrap().seq.0);
    assert_eq!(
        serde_json::to_value(&warm2).unwrap(),
        serde_json::to_value(&cold_proj).unwrap(),
        "warm snapshot read and cold replay must match bit-for-bit"
    );
    drop(cold_engine);
    drop(engine2);

    // 3. Engine #3 on SAME DB: bump schema_version to 2 -> invalidates v1 snapshot.
    let store3 = SessionStore::connect(&db_path).await.unwrap();
    let engine3 = make_engine(store3);
    engine3
        .register_native_projection_reducers(vec![
            Arc::new(ObserverOnly),
            Arc::new(ObservedOwner { version: 2 }),
        ])
        .unwrap();
    let warm3 = engine3.read_projection(session).await.unwrap();
    assert_eq!(
        warm3.extensions["acme/observed"],
        json!({ "schema": 2, "events": [{ "seq": committed.seq.0, "ts_positive": true, "n": 42 }] })
    );
    drop(engine3);

    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{db_path}{suffix}"));
    }
}

#[tokio::test]
async fn duplicate_projection_reducer_owner_is_rejected() {
    use hya_runtime_abi::{ExtensionEventContext, HostError, ProjectionReducer};
    use serde_json::Value;

    struct DupReducer;
    impl ProjectionReducer for DupReducer {
        fn bundle_id(&self) -> &str {
            "acme/dup"
        }
        fn initial_state(&self) -> Value {
            json!({})
        }
        fn apply(&self, _: &mut Value, _: &ExtensionEventContext) -> Result<(), HostError> {
            Ok(())
        }
    }

    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted(vec![])),
        PermissionRules::default(),
    )
    .await;
    engine
        .register_native_projection_reducers(vec![Arc::new(DupReducer)])
        .unwrap();
    let err = engine
        .register_native_projection_reducers(vec![Arc::new(DupReducer)])
        .expect_err("duplicate ProjectionReducer owner must fail");
    assert!(
        err.to_string().contains("acme/dup"),
        "expected duplicate owner diagnostic: {err}"
    );
}

#[tokio::test]
async fn slow_event_observer_does_not_block_append_events() {
    use std::sync::mpsc;

    struct BlockingObserver {
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<mpsc::Receiver<()>>,
    }

    #[async_trait]
    impl hya_engine::NativeHook for BlockingObserver {
        fn id(&self) -> &str {
            "blocking-observer"
        }
        fn hook_points(&self) -> &[hya_runtime_abi::HookPoint] {
            &[hya_runtime_abi::HookPoint::EventObserve]
        }
        fn on_event(&self, envelope: &hya_proto::Envelope) {
            if matches!(envelope.event, Event::Extension { .. })
                && let Some(tx) = self.entered_tx.lock().unwrap().take()
            {
                let _ = tx.send(());
                let _ = self.release_rx.lock().unwrap().recv();
            }
        }
    }

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted(vec![])),
        PermissionRules::default(),
    )
    .await
    .with_hooks(Arc::new(BlockingObserver {
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(release_rx),
    }));
    let session = support::create_root_session(&engine, "hya-main", "fake", Path::new(".")).await;

    // First append triggers the blocking observer; it must still return promptly.
    let store = engine.host_runtime();
    tokio::time::timeout(
        Duration::from_secs(2),
        store.session_store().append_extension_event(
            session,
            "acme/slow",
            "first",
            json!({}),
            None,
        ),
    )
    .await
    .expect("first append must not wait on slow observer")
    .unwrap();

    // Wait until the observer is actively blocked inside `on_event`.
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(2)))
        .await
        .unwrap()
        .expect("observer entered");

    // Second append while observer is blocked MUST still complete immediately.
    tokio::time::timeout(
        Duration::from_secs(2),
        store.session_store().append_extension_event(
            session,
            "acme/slow",
            "second",
            json!({}),
            None,
        ),
    )
    .await
    .expect("second append must not block behind stuck observer")
    .unwrap();

    let _ = release_tx.send(());
    engine.flush_event_observers().await;
}

#[tokio::test]
async fn active_sessions_keeps_known_native_work_when_persistence_or_listing_is_stalled() {
    use hya_runtime_abi::{HostError, HostRuntime, NativeService, ServiceHealth};
    use sqlx::{Connection as _, sqlite::SqliteConnectOptions};

    struct BusyService(SessionId);

    #[async_trait]
    impl NativeService for BusyService {
        fn id(&self) -> &str {
            "busy-test"
        }

        async fn start(&self, _: Arc<dyn HostRuntime>) -> Result<(), HostError> {
            Ok(())
        }

        async fn stop(&self) -> Result<(), HostError> {
            Ok(())
        }

        async fn health(&self) -> ServiceHealth {
            ServiceHealth::healthy("running")
        }

        fn is_session_busy(&self, session: SessionId) -> bool {
            self.0 == session
        }
    }

    let dir = support::TestDir::new("busy-ram-ack");
    let path = dir.path().join("events.db");
    let store = SessionStore::connect_with_write_timeout(
        path.to_str().unwrap(),
        Duration::from_millis(100),
    )
    .await
    .unwrap();
    let (permission, _) = PermissionPlane::new(PermissionRules::default());
    let engine = SessionEngine::new(
        store.clone(),
        Arc::new(ProviderRouter::new()),
        support::builtin_test_runtime(),
        permission,
        EventBus::default(),
    );

    let mut external =
        sqlx::SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(path))
            .await
            .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut external)
        .await
        .unwrap();
    let session = SessionId::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        store.append_events(
            session,
            vec![Event::SessionCreated {
                session,
                parent: None,
                agent: "build".into(),
                model: "fake".into(),
                workdir: dir.path().display().to_string(),
                project: None,
                kind: hya_proto::SessionKind::Temporary,
            }],
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(store.write_queue_metrics().unwrap().degraded);
    assert!(store.list_sessions().await.unwrap().is_empty());
    engine.register_native_services(vec![Arc::new(BusyService(session))]);
    assert_eq!(engine.active_sessions().await, (vec![session], true));

    sqlx::query("COMMIT").execute(&mut external).await.unwrap();
    assert!(matches!(
        store.drain_for_exit(Duration::from_secs(5)).await,
        hya_store::ExitDrainReport::Recovered { .. }
    ));

    let persisted = SessionId::new();
    store
        .append_events(
            persisted,
            vec![Event::SessionCreated {
                session: persisted,
                parent: None,
                agent: "build".into(),
                model: "fake".into(),
                workdir: dir.path().display().to_string(),
                project: None,
                kind: hya_proto::SessionKind::Temporary,
            }],
        )
        .await
        .unwrap();
    assert!(!store.in_memory_session_ids().contains(&persisted));
    engine.register_native_services(vec![Arc::new(BusyService(persisted))]);
    sqlx::query("ALTER TABLE event_log RENAME TO unavailable_log")
        .execute(&mut external)
        .await
        .unwrap();
    assert_eq!(engine.active_sessions().await, (vec![session], false));

    sqlx::query("ALTER TABLE unavailable_log RENAME TO event_log")
        .execute(&mut external)
        .await
        .unwrap();
    let (active, complete) = engine.active_sessions().await;
    assert!(complete);
    assert_eq!(
        active.into_iter().collect::<HashSet<_>>(),
        HashSet::from([session, persisted])
    );
}
