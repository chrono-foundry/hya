//! Compare identical model inputs. Only the first short turn is folded.
//! The long second turn travels in the snapshot but stays in the request.
use super::*;
use crate::provider::{BatchEventStream, CompletionRequestView};
use hya_domain::domain::SessionId;
use hya_domain::domain::{Message, Part};
use hya_engine::modules::{
    CompactionModule, EngineModules, ExternalCompaction, FoldExchange, ModuleBinding, ModuleSource,
};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Default)]
struct Timings {
    decide: Vec<u128>,
    plan: Vec<u128>,
}

struct Timed {
    inner: Arc<dyn ExternalCompaction>,
    times: Mutex<Timings>,
}

impl ExternalCompaction for Timed {
    fn binding(&self) -> &ModuleBinding {
        self.inner.binding()
    }
    fn check_live(&self) -> Result<(), ModuleError> {
        self.inner.check_live()
    }
    fn open_plan(&self) -> Box<dyn FoldExchange + '_> {
        Box::new(Exchange {
            inner: self.inner.open_plan(),
            times: &self.times,
        })
    }
    fn decide<'a>(
        &'a self,
        i: &'a CompactionInput<'_>,
    ) -> BoxFuture<'a, Result<CompactionDecision, ModuleError>> {
        Box::pin(async move {
            let start = Instant::now();
            let d = self.inner.decide(i).await?;
            self.times
                .lock()
                .unwrap()
                .decide
                .push(start.elapsed().as_nanos());
            Ok(d)
        })
    }
}

struct Bound(Arc<EngineModules>);

impl ModuleSource for Bound {
    fn bind<'a>(
        &'a self,
        _: SessionId,
        _: &'a Arc<EngineModules>,
    ) -> BoxFuture<'a, Result<Arc<EngineModules>, String>> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}

struct Exchange<'a> {
    inner: Box<dyn FoldExchange + 'a>,
    times: &'a Mutex<Timings>,
}

impl FoldExchange for Exchange<'_> {
    fn plan<'a>(
        &'a mut self,
        i: &'a FoldInput<'_>,
    ) -> BoxFuture<'a, Result<FoldDecision, ModuleError>> {
        Box::pin(async move {
            let start = Instant::now();
            let d = self.inner.plan(i).await?;
            self.times
                .lock()
                .unwrap()
                .plan
                .push(start.elapsed().as_nanos());
            Ok(d)
        })
    }
}

fn user(req: &CompletionRequest) -> &str {
    let [Message::User { parts, .. }] = &req.messages[..] else {
        panic!()
    };
    let [Part::Text { text, .. }] = &parts[..] else {
        panic!()
    };
    text
}

struct Input {
    system: String,
    user: String,
    marker: String,
}

async fn reference(f: &Fixture) -> Input {
    let provider = Arc::new(
        FakeProvider::scripted_turns(vec![
            reply("one", 85_000_000),
            reply("paid", 123),
            FakeStep::text_round("two"),
        ])
        .with_max_context(100_000_000),
    );
    let engine = test_engine(f, provider.clone()).with_compact_max_context(100_000_000);
    let s = history(f, &engine, "first", "x").await;
    let calls = provider.requests();
    assert_eq!(calls.len(), 3);
    Input {
        system: calls[1].system.clone().unwrap(),
        user: user(&calls[1]).to_owned(),
        marker: marker(&engine, s).await,
    }
}

struct Script {
    reference: Arc<Input>,
    size: usize,
    rounds: usize,
    fold: bool,
    paid: AtomicUsize,
    first: Arc<Mutex<Vec<Instant>>>,
}

#[async_trait::async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self, _: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            usage_reporting: true,
            streaming_tool_calls: true,
            max_context: 100_000_000,
            cost: ModelCost::checked(10., 20., None, None),
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        request: CompletionRequest,
        s: SessionId,
        m: MessageId,
    ) -> Result<EventStream, ProviderError> {
        assert!(self.fold && request.tools.is_empty());
        assert_eq!(self.paid.fetch_add(1, Ordering::Relaxed), 0);
        assert_eq!(
            request.system.as_deref(),
            Some(self.reference.system.as_str())
        );
        assert_eq!(user(&request), self.reference.user);
        let batch = FakeProvider::materialize(&reply("paid", 123), s, m);
        Ok(Box::pin(futures::stream::iter(batch.into_iter().map(Ok))))
    }
    async fn stream_view(
        &self,
        view: CompletionRequestView<'_>,
        s: SessionId,
        m: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        let round = self.first.lock().unwrap().len();
        let req = view.request();
        let mut lines = req
            .messages
            .iter()
            .flat_map(|msg| match msg {
                Message::User { parts, .. } | Message::Assistant { parts, .. } => parts.as_slice(),
                Message::System { .. } => &[],
            })
            .filter_map(|p| {
                if let Part::Text { text, .. } = p {
                    Some(text.as_str())
                } else {
                    None
                }
            });
        let steps = if round == 0 {
            assert_eq!(lines.next(), Some("first"));
            reply("one", if self.fold { 85_000_000 } else { 10 })
        } else {
            if self.fold {
                assert_eq!(self.paid.load(Ordering::Relaxed), 1);
                assert!(
                    matches!(&req.messages[0], Message::System {content,..} if content == &self.reference.marker)
                );
            } else {
                assert_eq!(lines.next(), Some("first"));
                assert_eq!(lines.next(), Some("one"));
            }
            let prompt = lines.next().unwrap();
            assert_eq!(prompt.len(), self.size);
            assert!(prompt.starts_with('x') && prompt.ends_with('x'));
            assert_eq!(lines.filter(|s| s.len() == 32768).count(), round - 1);
            if round == self.rounds {
                reply("two", 10)
            } else {
                vec![
                    FakeStep::Text("z".repeat(32768)),
                    FakeStep::tool("read", json!({"path":"hello.txt"})),
                    FakeStep::Usage(TokenUsage {
                        input: 100,
                        ..Default::default()
                    }),
                    FakeStep::Finish(FinishReason::ToolCalls),
                ]
            }
        };
        let batch = FakeProvider::materialize(&steps, s, m);
        let first = self.first.clone();
        Ok(Box::pin(futures::stream::once(async move {
            first.lock().unwrap().push(Instant::now());
            Ok(batch)
        })))
    }
}

// HYA_FOLD_PROFILE='native fold 4194304 9' or process/builtin and ordinary/append.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual Engine Bus latency and throughput measurement"]
async fn fold_profile() {
    let opt = std::env::var("HYA_FOLD_PROFILE").unwrap();
    let mut fields = opt.split_ascii_whitespace();
    let mode = fields.next().unwrap();
    let kind = fields.next().unwrap();
    let [size, repeat] = [(); 2].map(|()| fields.next().unwrap().parse::<usize>().unwrap());
    let rounds = if kind == "append" { 30 } else { 1 };
    let fold = kind == "fold";
    let f = Fixture::build_without_direct_load().await;
    let (catalog, id) = match mode {
        "process" => (process(&f, "pure"), PROCESS),
        "native" => (prepare("engine", "apis, services"), NATIVE),
        "builtin" => (prepare("engine", "apis, services"), "builtin"),
        _ => panic!("unrecognized provider"),
    };
    let (refresh, _) = install(&f, &catalog).await;
    let reference = Arc::new(reference(&f).await);
    if id != "builtin" {
        use std::io::Write;
        select(&f, id, "benchmark", "");
        let mut out = std::fs::OpenOptions::new()
            .append(true)
            .open(refresh.config_file())
            .unwrap();
        let prompts = [&reference.system, &reference.user];
        writeln!(out, "prefix = {}", serde_json::to_string(&prompts).unwrap()).unwrap();
    }
    let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
    for rep in 0..=repeat {
        let script = Arc::new(Script {
            reference: reference.clone(),
            size,
            rounds,
            fold,
            paid: AtomicUsize::new(0),
            first: Arc::default(),
        });
        let mut engine = test_engine(&f, script.clone()).with_compact_max_context(100_000_000);
        let s = session(&f, &engine, None).await;
        let table = refresh.bind(s, &Arc::default()).await.unwrap();
        let timed = table.compaction.as_ref().map(|module| {
            let CompactionModule::External(inner) = module else {
                panic!("expected a bound planner")
            };
            Arc::new(Timed {
                inner: inner.clone(),
                times: Mutex::default(),
            })
        });
        assert_eq!(timed.is_none(), mode == "builtin");
        if let Some(t) = &timed {
            engine = engine.with_module_source(Arc::new(Bound(Arc::new(EngineModules {
                compaction: Some(CompactionModule::External(t.clone())),
                ..Default::default()
            }))));
        }
        engine.admit_user_prompt(s, "first".into()).await.unwrap();
        assert_eq!(
            engine
                .run_turn(s, &agent, CancellationToken::new())
                .await
                .unwrap(),
            FinishReason::Stop
        );
        engine.admit_user_prompt(s, "x".repeat(size)).await.unwrap();
        if let Some(t) = &timed {
            *t.times.lock().unwrap() = Timings::default();
        }
        let start = Instant::now();
        let result = engine.run_turn(s, &agent, CancellationToken::new()).await;
        let elapsed = start.elapsed().as_nanos();
        assert_eq!(result.unwrap(), FinishReason::Stop);
        let log = engine.replay(s).await.unwrap();
        let mut tools = 0;
        let mut folds = 0;
        let mut bills = 0;
        for r in log {
            match r.event {
                Event::ToolResult { .. } => tools += 1,
                Event::ContextCompacted {
                    input_tokens_est,
                    threshold,
                    folded_count,
                    step_cut,
                    ..
                } => {
                    assert_eq!(
                        (input_tokens_est, threshold, folded_count, step_cut),
                        (85_000_000, 80_000_000, 2, None)
                    );
                    folds += 1;
                }
                Event::UsageRecorded {
                    purpose: UsagePurpose::Compaction,
                    tokens,
                    cost,
                    ..
                } => {
                    assert_eq!(tokens.input, 123);
                    assert_eq!(
                        cost,
                        ModelCost::checked(10., 20., None, None)
                            .unwrap()
                            .usd_for(tokens)
                    );
                    bills += 1;
                }
                _ => {}
            }
        }
        assert_eq!(
            (tools, folds, bills),
            (rounds - 1, usize::from(fold), usize::from(fold))
        );
        let first = script.first.lock().unwrap();
        assert_eq!(first.len(), rounds + 1);
        let first = first[1..]
            .iter()
            .map(|t| t.duration_since(start).as_nanos())
            .collect::<Vec<_>>();
        let times = timed.as_ref().map(|t| t.times.lock().unwrap());
        if let Some(t) = &times {
            assert_eq!(
                (t.decide.len(), t.plan.len()),
                (rounds, 2 * usize::from(fold))
            );
        }
        println!(
            "fold_profile {}",
            json!({
                "mode":mode, "kind":kind, "size":size, "rep":rep, "rounds":rounds, "paid":bills,
                "first_ns":first,"elapsed_ns":elapsed,"decide_ns":times.as_ref().map(|t|&t.decide),
                "plan_ns":times.as_ref().map(|t|&t.plan),
            })
        );
    }
}
