//! Compare both pure transports at the actual stream, usage and replay boundaries.
use super::*;
use crate::provider::{ModelCost, ReasoningEffort as E};
use hya_domain::domain::{Projection, TokenUsage, UsagePurpose};
use std::sync::Mutex;

#[derive(Default)]
struct Recorder(Mutex<Vec<Option<E>>>);

#[async_trait::async_trait]
impl Provider for Recorder {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self, _: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            reasoning_request: true,
            max_context: 200_000,
            usage_reporting: true,
            cost: ModelCost::checked(5.0, 10.0, None, None),
            ..Default::default()
        })
    }
    fn reasoning_default(&self, _: &ModelRef) -> Option<E> {
        Some(E::Medium)
    }
    fn supports_reasoning_effort(&self, _: &ModelRef, e: E) -> Option<bool> {
        (e != E::Minimal).then_some(matches!(e, E::Off | E::Low | E::Medium))
    }
    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.0.lock().unwrap().push(req.reasoning);
        let events = FakeProvider::materialize(
            &[
                FakeStep::Text("done".into()),
                FakeStep::Usage(TokenUsage {
                    input: 10,
                    output: 5,
                    ..Default::default()
                }),
                FakeStep::Finish(FinishReason::Stop),
            ],
            session,
            message,
        );
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

async fn exercise(f: &Fixture, catalog: PreparedCatalog, id: &str) {
    let (refresh, registry) = install(f, &catalog).await;
    std::fs::write(f._dir.path().join("config.toml"),format!(
        "schema_version = 3\n[engine.modules]\nreasoning = {id:?}\n[engine.module_policy.reasoning]\non_failure = 'builtin'\n"
    )).unwrap();
    let recorder = Arc::new(Recorder::default());
    let engine = test_engine(f, recorder.clone()).with_module_source(refresh.clone());
    let run = async |s, model: &str, expected: &[Option<E>]| {
        engine
            .admit_user_prompt(s, "private payload".into())
            .await
            .unwrap();
        let agent = crate::fixtures::agent("build", model, f._dir.path().into());
        let result = engine.run_turn(s, &agent, CancellationToken::new()).await;
        assert_eq!(
            std::mem::take(&mut *recorder.0.lock().unwrap()),
            expected,
            "{model}: {result:?}"
        );
        if expected.is_empty() {
            assert!(result.is_err(), "{model}");
        } else {
            assert_eq!(result.unwrap(), FinishReason::Stop);
        }
    };
    let mut pinned = None;
    for (model, expected) in [
        ("levels", &[Some(E::Low)][..]),
        ("off", &[Some(E::Off)]),
        ("omit", &[None]),
        ("fail", &[Some(E::Medium)]),
        ("bad", &[]),
        ("empty", &[]),
        ("alias", &[]),
        ("default", &[]),
        ("bad#medium", &[Some(E::Medium)]),
    ] {
        let s = engine
            .create(crate::fixtures::project(
                None,
                "build",
                model,
                f._dir.path().to_string_lossy(),
            ))
            .await
            .unwrap();
        pinned.get_or_insert(s);
        run(s, model, expected).await;
        let log = engine.replay(s).await.unwrap();
        let notices = log
            .iter()
            .filter_map(|row| match &row.event {
                Event::Extension {
                    bundle,
                    kind,
                    payload,
                    ..
                } if bundle == "hya/engine" && kind == "module_fallback" => Some(payload.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            notices,
            if model == "fail" {
                vec![
                    json!({"slot":"reasoning","reason":"module execution failed","provider":id,"success":true}),
                ]
            } else {
                vec![]
            }
        );
        assert!(
            !log.iter().any(
                |row| matches!(&row.event,Event::Extension{kind,..} if kind=="effort_fallback")
            )
        );
        let billed = log
            .iter()
            .filter_map(|row| match &row.event {
                Event::UsageRecorded {
                    purpose: UsagePurpose::Turn,
                    cost,
                    tokens,
                    ..
                } => Some((*cost, *tokens)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(billed.len(), expected.len());
        if let Some((cost, tokens)) = billed.first() {
            assert_eq!((tokens.input, tokens.output), (10, 5));
            assert_eq!(
                *cost,
                ModelCost::checked(5.0, 10.0, None, None)
                    .unwrap()
                    .usd_for(*tokens)
            );
        }
        let replayed = Projection::from_events(&log);
        let live = engine.read_projection(s).await.unwrap();
        assert_eq!(replayed.session.cost, live.session.cost);
        assert_eq!(replayed.session.model.unwrap().as_str(), model);
    }
    registry
        .set_bundle_enabled("default", id, false)
        .await
        .unwrap();
    refresh
        .refresh_explicit(&engine.runtime_registry())
        .await
        .unwrap();
    run(pinned.unwrap(), "levels", &[]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_reasoning() {
    let f = Fixture::build_without_direct_load().await;
    exercise(&f, prepare("engine", "apis, services"), NATIVE).await;
}
#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_reasoning() {
    let f = Fixture::build_without_direct_load().await;
    exercise(&f, process(&f, "pure"), PROCESS).await;
}
