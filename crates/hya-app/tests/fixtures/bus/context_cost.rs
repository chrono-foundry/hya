//! End-to-end experiment. Keep network latency and provider request copies out
//! of the comparison. Each sample includes the real session journal and tools.
use super::*;
use crate::provider::{BatchEventStream, CompletionRequestView};
use hya_domain::domain::TokenUsage;
use hya_engine::modules::{ContextBuilder, ContextInput, ContextPlan, ModuleBinding};
use std::time::Instant;

struct Timed {
    inner: Arc<dyn ContextBuilder>,
    calls: Mutex<Vec<(u128, usize)>>,
}

impl ContextBuilder for Timed {
    fn binding(&self) -> Option<&ModuleBinding> {
        self.inner.binding()
    }
    fn build<'a>(
        &'a self,
        input: &'a ContextInput<'_>,
    ) -> BoxFuture<'a, Result<ContextPlan, ModuleError>> {
        Box::pin(async move {
            let start = Instant::now();
            let plan = self.inner.build(input).await?;
            let us = start.elapsed().as_micros();
            let transfer = input.transfer.as_ref().unwrap();
            self.calls.lock().unwrap().push((us, transfer.keep));
            Ok(plan)
        })
    }
}

struct Script {
    store: hya_store::store::SessionStore,
    replace_every: usize,
    rounds: usize,
    initial: usize,
    delta: String,
    first: Arc<Mutex<Vec<Instant>>>,
}

#[async_trait::async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self, _: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            usage_reporting: true,
            max_context: 100_000_000,
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        _: CompletionRequest,
        _: SessionId,
        _: MessageId,
    ) -> Result<EventStream, ProviderError> {
        unreachable!("experiment uses the borrowing provider entry")
    }
    async fn stream_view(
        &self,
        view: CompletionRequestView<'_>,
        s: SessionId,
        m: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        let round = self.first.lock().unwrap().len();
        let lines = texts(&view.request().messages);
        assert_eq!(lines[0].len(), self.initial);
        assert_eq!(lines.len(), round + 1);
        if round > 0 {
            assert_eq!(lines[round].len(), self.delta.len());
        }
        let last = round + 1 == self.rounds;
        if let Some(edits) = round.checked_div(self.replace_every) {
            let edited = edits % 2 == 1;
            assert!(lines[0].starts_with(if edited { 'y' } else { 'x' }));
            if !last && (round + 1).is_multiple_of(self.replace_every) {
                let Message::User { id, parts } = &view.request().messages[0] else {
                    panic!("expected first prompt");
                };
                let Part::Text { id: part, .. } = parts[0] else {
                    panic!("expected prompt text")
                };
                self.store
                    .append_event(
                        s,
                        &Event::TextReplace {
                            session: s,
                            message: *id,
                            part,
                            text: (if edited { "x" } else { "y" }).repeat(self.initial),
                        },
                    )
                    .await
                    .unwrap();
            }
        }
        let mut steps = vec![FakeStep::Text(if last {
            "done".into()
        } else {
            self.delta.clone()
        })];
        if !last {
            steps.push(FakeStep::tool("read", json!({"path":"hello.txt"})));
        }
        steps.push(FakeStep::Usage(TokenUsage {
            input: 100 + round as u64,
            output: 1,
            ..Default::default()
        }));
        steps.push(FakeStep::Finish(if last {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        }));
        let batch = FakeProvider::materialize(&steps, s, m);
        let first = self.first.clone();
        Ok(Box::pin(futures::stream::once(async move {
            first.lock().unwrap().push(Instant::now());
            Ok(batch)
        })))
    }
}

// HYA_CONTEXT_PROFILE='native 4194304 32768 120 1' (or process, builtin).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual Engine Bus latency and throughput measurement"]
async fn context_profile() {
    let opt = std::env::var("HYA_CONTEXT_PROFILE").unwrap();
    let mut fields = opt.split_ascii_whitespace();
    let mode = fields.next().unwrap();
    let [initial, delta, rounds, parallel] =
        [(); 4].map(|()| fields.next().unwrap().parse::<usize>().unwrap());
    let f = Fixture::build_without_direct_load().await;
    let (catalog, id) = match mode {
        "process" => (process(&f, "pure"), PROCESS),
        "native" => (prepare("engine", "apis, services"), NATIVE),
        "builtin" => (prepare("engine", "apis, services"), "builtin"),
        _ => panic!("unrecognized provider"),
    };
    let (refresh, _) = install(&f, &catalog).await;
    if mode != "builtin" {
        configure_context(&f, id, fields.next().unwrap_or(""), "by_id");
    }
    let replace_every =
        std::env::var("HYA_CONTEXT_REPLACE_EVERY").map_or(0, |v| v.parse().unwrap());
    let mut cases = Vec::new();
    for _ in 0..parallel {
        let first = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(Script {
            store: f.store.clone(),
            replace_every,
            rounds,
            initial,
            delta: "z".repeat(delta),
            first: first.clone(),
        });
        let mut engine = SessionEngine::new(
            f.store.clone(),
            Arc::new(ProviderRouter::new().with(provider)),
            f.engine.runtime_registry(),
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        )
        .with_compact_max_context(100_000_000);
        let s = session(&f, &engine, None).await;
        let table = refresh.bind(s, &Arc::default()).await.unwrap();
        let timed = table.context.as_ref().map(|inner| {
            Arc::new(Timed {
                inner: inner.clone(),
                calls: Mutex::default(),
            })
        });
        assert_eq!(timed.is_none(), mode == "builtin");
        if let Some(builder) = &timed {
            engine = engine.with_context_builder(builder.clone());
        }
        engine
            .admit_user_prompt(s, "x".repeat(initial))
            .await
            .unwrap();
        cases.push((engine, s, timed, first));
    }
    let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
    let start = Instant::now();
    let results = futures::future::join_all(
        cases
            .iter()
            .map(|(engine, s, _, _)| engine.run_turn(*s, &agent, CancellationToken::new())),
    )
    .await;
    let elapsed = start.elapsed().as_micros();
    for result in results {
        assert_eq!(result.unwrap(), FinishReason::Stop);
    }
    for (engine, s, timed, first) in cases {
        let events = engine.replay(s).await.unwrap();
        let tools = events
            .iter()
            .filter(|e| matches!(e.event, Event::ToolResult { .. }))
            .count();
        let usage = events
            .iter()
            .filter(|e| matches!(e.event, Event::UsageRecorded { .. }))
            .count();
        assert_eq!((tools, usage), (rounds - 1, rounds));
        let first = first.lock().unwrap();
        assert_eq!(first.len(), rounds);
        let calls = timed
            .map(|t| t.calls.lock().unwrap().clone())
            .unwrap_or_default();
        assert_eq!(calls.len(), if mode == "builtin" { 0 } else { rounds });
        let (times, prefix): (Vec<_>, Vec<_>) = calls.into_iter().unzip();
        let since_start = first
            .iter()
            .map(|t| t.duration_since(start).as_micros())
            .collect::<Vec<_>>();
        println!(
            "context_profile {}",
            json!({"mode":mode,"initial":initial,"delta":delta,"parallel":parallel,"tools":tools,
            "usage":usage,"elapsed_us":elapsed,"build_us":times,"first_us":since_start,"prefix":prefix})
        );
    }
}
