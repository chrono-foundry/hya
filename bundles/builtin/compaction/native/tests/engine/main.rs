//! `hya/compaction` through the engine's turn loop: tool-output eviction and
//! its restart stickiness, mid-turn spilling that escalates to the kernel
//! rewrite, the per-round `context_status` record its reducer folds, and the
//! native provider compaction. The bundle's rewriters and reducers come from
//! this crate's own library, which Cargo builds in the same invocation.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

mod support;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::{StreamExt, stream};
use hya_engine::EventBus;
use hya_proto::{
    CompactionStrategy, Envelope, Event, FinishReason, MessageId, ModelRef, PartId, PartProjection,
    Projection, Role, SessionId, ToolPartState,
};
use hya_provider::{
    Capabilities, CompactedWindow, CompletionRequest, EventStream, Provider, ProviderError,
    ProviderRouter,
};
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_store::SessionStore;
use hya_tool::{Action, Mode, PermissionPlane, PermissionRules, Rule};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// 240 lines of 100 `R`s, each behind a `LINE#HASH:` anchor: a read output
/// heavy enough to put the second round over the threshold (a plain `R` run
/// tokenizes too compactly to).
fn big_file_text() -> String {
    (1..=240_u32)
        .map(|line| {
            let hash = line.wrapping_mul(2_654_435_761) >> 16;
            format!("{line}#{hash:04X}:{}\n", "R".repeat(100))
        })
        .collect()
}

fn rewrite_count(envelopes: &[Envelope]) -> usize {
    envelopes
        .iter()
        .filter(|e| matches!(e.event, Event::ContextCompacted { .. }))
        .count()
}

/// Payloads of the `hya/compaction` records of `kind`.
fn compaction_records<'a>(
    envelopes: &'a [Envelope],
    kind: &'a str,
) -> impl Iterator<Item = &'a serde_json::Value> {
    envelopes.iter().filter_map(move |e| match &e.event {
        Event::Extension {
            bundle,
            kind: k,
            payload,
            ..
        } if bundle == "hya/compaction" && k == kind => Some(payload),
        _ => None,
    })
}

fn eviction_count(envelopes: &[Envelope]) -> usize {
    compaction_records(envelopes, "context_evicted").count()
}

#[tokio::test]
async fn tool_output_eviction_avoids_rewrite_sticks_and_matches_after_restart() {
    let dir = support::TestDir::new("turn-evict-restart");
    let big_file = dir.path().join("big.txt");
    tokio::fs::write(&big_file, big_file_text()).await.unwrap();
    let provider = Arc::new(
        FakeProvider::scripted_turns(vec![
            vec![
                FakeStep::ToolCall {
                    name: "read".into(),
                    input: json!({ "path": big_file.to_string_lossy() }),
                },
                FakeStep::Finish(FinishReason::ToolCalls),
            ],
            vec![
                FakeStep::Text("read it".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
            vec![FakeStep::Finish(FinishReason::Stop)],
            vec![
                FakeStep::Text("restarted".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
            vec![
                FakeStep::Text("third turn".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
        ])
        .with_max_context(26_000),
    );
    let db = dir.path().join("hya.db").to_string_lossy().into_owned();
    let build_engine = |store: SessionStore| {
        let (perm, _rx) = PermissionPlane::new(PermissionRules::new(vec![Rule::new(
            Action::Read,
            "/**",
            Mode::Allow,
        )]));
        let provider = provider.clone();
        async move {
            support::fixture_engine(
                store,
                Arc::new(ProviderRouter::new().with(provider)),
                support::builtin_test_runtime(),
                perm,
                EventBus::default(),
            )
            .await
            .with_rewriters(support::compaction_rewriters(1))
        }
    };
    let agent = support::agent_spec("build", "fake", dir.path());

    let engine = build_engine(SessionStore::connect(&db).await.unwrap()).await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    for prompt in ["read big".to_string(), "now summarize ".repeat(3_000)] {
        engine.admit_user_prompt(session, prompt).await.unwrap();
        engine
            .run_turn(session, &agent, CancellationToken::new())
            .await
            .unwrap();
    }
    let envelopes = engine.replay(session).await.unwrap();
    assert_eq!(eviction_count(&envelopes), 1);
    assert_eq!(rewrite_count(&envelopes), 0);
    // Log keeps full fidelity even though the request evicted the stale output.
    let proj = Projection::from_events(&envelopes);
    assert!(
        proj.session
            .messages
            .iter()
            .any(|m| m.parts.iter().any(|p| matches!(
                p,
                PartProjection::Tool { state: ToolPartState::Completed { output, .. }, .. }
                    if output.to_string().contains("RRRRRRRRRR")
            )))
    );
    drop(engine);

    // Reopened engine sends the identical evicted request without re-evicting,
    // and a follow-up prompt stays sticky without escalating to rewrite.
    let engine = build_engine(SessionStore::connect(&db).await.unwrap()).await;
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    let requests = provider.requests();
    let [.., before, after] = requests.as_slice() else {
        panic!("expected requests before and after restart");
    };
    let before = format!("{before:?}");
    assert!(before.contains("artifact://"));
    assert_eq!(before, format!("{after:?}"));

    engine
        .admit_user_prompt(session, "and once more".into())
        .await
        .unwrap();
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    let after_envelopes = engine.replay(session).await.unwrap();
    assert_eq!(eviction_count(&after_envelopes), 1);
    assert_eq!(rewrite_count(&after_envelopes), 0);
}

#[tokio::test]
async fn context_status_reports_round_occupancy_and_accounting_mode() {
    let dir = support::TestDir::new("turn-ctx-status");
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted_turns(vec![vec![
            FakeStep::Text("done".into()),
            FakeStep::Finish(FinishReason::Stop),
        ]])),
        PermissionRules::default(),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine
        .admit_user_prompt(session, "hello".into())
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

    let envelopes = engine.store().replay(session).await.unwrap();
    let statuses: Vec<_> = compaction_records(&envelopes, "context_status").collect();
    assert_eq!(statuses.len(), 1);
    let status = statuses[0];
    assert!(status["tokens"].as_u64().is_some_and(|tokens| tokens > 0));
    assert_eq!(
        (&status["mode"], &status["source"], &status["threshold"]),
        (&json!("auto"), &json!("estimate"), &json!(160_000))
    );
    // The bundle's reducer folds the record into its extension state.
    let projection = engine.read_projection(session).await.unwrap();
    assert_eq!(
        &projection.extensions["hya/compaction"]["context_status"],
        status
    );
}

#[tokio::test]
async fn stale_tool_outputs_spill_mid_turn_and_escalate_to_rewrite_when_needed() {
    let dir = support::TestDir::new("turn-spill");
    let big_file = dir.path().join("big.txt");
    tokio::fs::write(&big_file, big_file_text()).await.unwrap();
    let path = big_file.to_string_lossy().into_owned();
    let read = || FakeStep::ToolCall {
        name: "read".into(),
        input: json!({ "path": path }),
    };
    let read_rules = || PermissionRules::new(vec![Rule::new(Action::Read, "/**", Mode::Allow)]);

    // 1. Mid-turn spilling inside one assistant message keeps rewrites at 0.
    let provider = FakeProvider::scripted_turns(vec![
        vec![read(), FakeStep::Finish(FinishReason::ToolCalls)],
        vec![read(), FakeStep::Finish(FinishReason::ToolCalls)],
        vec![read(), FakeStep::Finish(FinishReason::ToolCalls)],
        vec![
            FakeStep::Text("done".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ])
    .with_max_context(30_000);
    let engine = support::engine_with_provider(Arc::new(provider), read_rules())
        .await
        .with_rewriters(support::compaction_rewriters(1));
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine
        .admit_user_prompt(session, "read three times".into())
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
    let envelopes = engine.replay(session).await.unwrap();
    assert_eq!(
        Projection::from_events(&envelopes)
            .session
            .messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count(),
        1
    );
    assert!(eviction_count(&envelopes) > 0 && rewrite_count(&envelopes) == 0);

    // 2. When spilling alone is insufficient, kernel rewrites before sending the round.
    let tokenizer = hya_engine::tokens::TokenAccounting::default();
    let unit = "earlier context ".repeat(100);
    let prompt = unit.repeat(40_000 / tokenizer.tokenizer().count_text(&unit) + 1);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let window = Arc::new(AtomicU32::new(10_000_000));
    let route = OpaqueReasoningRoute {
        inner: FakeProvider::scripted_turns(vec![
            vec![read(), FakeStep::Finish(FinishReason::ToolCalls)],
            vec![read(), FakeStep::Finish(FinishReason::ToolCalls)],
            vec![read(), FakeStep::Finish(FinishReason::ToolCalls)],
            vec![
                FakeStep::Text("read".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
            vec![
                FakeStep::Text("done".into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
        ]),
        blob: String::new(),
        max_context: Arc::clone(&window),
        requests: Arc::clone(&requests),
    };
    let engine = support::engine_with_provider(Arc::new(route), read_rules())
        .await
        .with_rewriters(support::compaction_rewriters(2));
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    let agent = support::agent_spec("build", "fake", dir.path());
    engine.admit_user_prompt(session, prompt).await.unwrap();
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    window.store(80_000, Ordering::SeqCst);
    engine
        .admit_user_prompt(session, "go on".into())
        .await
        .unwrap();
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    let reductions: Vec<_> = engine
        .replay(session)
        .await
        .unwrap()
        .iter()
        .filter_map(|e| {
            if eviction_count(std::slice::from_ref(e)) == 1 {
                return Some("spill");
            }
            match e.event {
                Event::ContextCompacted {
                    strategy: hya_proto::CompactionStrategy::Rewrite,
                    ..
                } => Some("rewrite"),
                Event::StepStarted { .. } => Some("step"),
                _ => None,
            }
        })
        .collect();
    assert_eq!(
        reductions,
        ["step", "step", "step", "step", "spill", "rewrite", "step"]
    );
    let last = format!("{:?}", requests.lock().unwrap().last().unwrap());
    assert!(!last.contains(&"R".repeat(100)) && last.contains("HYA_COMPACTED_CONTEXT"));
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

struct CompactCall {
    model: String,
    system: Option<String>,
}

/// A provider that answers every round with text and compacts natively.
struct RecordingProvider {
    requests: Mutex<Vec<CompletionRequest>>,
    compact_calls: Mutex<Vec<CompactCall>>,
    max_context: u32,
    native_compact: Value,
}

impl RecordingProvider {
    fn with_native_compact(max_context: u32, native_compact: Value) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            compact_calls: Mutex::new(Vec::new()),
            max_context,
            native_compact,
        })
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Provider for RecordingProvider {
    fn id(&self) -> &str {
        "recording"
    }

    fn capabilities(&self, _model: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            usage_reporting: true,
            reasoning_request: true,
            max_context: self.max_context,
            ..Capabilities::default()
        })
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.requests.lock().unwrap().push(request);
        Ok(Box::pin(stream::iter([
            Ok(Event::TextDelta {
                session,
                message,
                part: PartId::new(),
                delta: "Captured output".into(),
            }),
            Ok(Event::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            }),
        ])))
    }

    async fn compact_responses(
        &self,
        model: &ModelRef,
        _: &[hya_proto::Message],
        system: Option<&str>,
    ) -> Result<Option<CompactedWindow>, ProviderError> {
        self.compact_calls.lock().unwrap().push(CompactCall {
            model: model.to_string(),
            system: system.map(str::to_string),
        });
        Ok(Some(CompactedWindow {
            items: vec![self.native_compact.clone()],
        }))
    }
}

fn allow_all() -> PermissionRules {
    PermissionRules::new(vec![
        Rule::new(Action::Tool, "*", Mode::Allow),
        Rule::new(Action::Bash, "**", Mode::Allow),
        Rule::new(Action::Skill, "*", Mode::Allow),
    ])
}

#[tokio::test]
async fn native_compact_replaces_the_window_with_the_provider_compaction() {
    let dir = support::TestDir::new("fixed-compact");
    let provider = RecordingProvider::with_native_compact(
        30_000,
        json!({ "role": "user", "content": "native-compacted-window" }),
    );
    let router = Arc::new(ProviderRouter::new().with(provider.clone()));
    let engine = support::engine_with_router_and_runtime(
        router,
        support::builtin_test_runtime(),
        allow_all(),
    )
    .await
    .with_rewriters(support::compaction_rewriters(1));

    let sess = support::create_root_session(&engine, "hya-main", "session-model", dir.path()).await;
    let tok = hya_engine::tokens::TokenAccounting::default();
    let unit = "lorem ipsum dolor sit amet ".repeat(100);
    let filler = unit.repeat(5_000 / tok.tokenizer().count_text(&unit) + 1);
    for i in 0..4 {
        engine
            .admit_user_prompt(sess, format!("detail {i} {filler}"))
            .await
            .unwrap();
    }
    let mut spec = support::agent_spec("hya-main", "session-model", dir.path());
    spec.system_prompt = "ROOT_PROMPT".into();
    assert_eq!(
        engine
            .run_turn(sess, &spec, CancellationToken::new())
            .await
            .unwrap(),
        FinishReason::Stop
    );
    {
        let calls = provider.compact_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            (calls[0].model.as_str(), calls[0].system.as_deref()),
            ("session-model", None)
        );
    }
    let strategies: Vec<_> = engine
        .replay(sess)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.event {
            Event::ContextCompacted { strategy, .. } => Some(strategy),
            _ => None,
        })
        .collect();
    assert_eq!(strategies, [CompactionStrategy::Native]);
    assert!(format!("{:?}", provider.requests()[0].messages).contains("native-compacted-window"));
}
