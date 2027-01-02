//! Real provider opens with independently selected unary routing operations.
use super::*;
use crate::provider::ModelCost;
use hya_domain::domain::{Projection, Role};
use hya_engine::engine::{CategoryEntry, CategoryRegistry, SessionInit};
use hya_engine::modules::NoRetry;
use std::sync::Mutex;

#[derive(Default)]
struct Routes(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl Provider for Routes {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self, m: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            max_context: 200_000,
            cost: (m.as_str() == "b").then_some(ModelCost {
                input: 1.25,
                output: 5.0,
                cache_read: Some(0.125),
                cache_write: None,
            }),
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let mut calls = self.0.lock().unwrap();
        calls.push(req.model.to_string());
        if calls.len() == 1 {
            return Err(ProviderError::HttpStatus {
                status: 503,
                message: "private diagnostic".into(),
                retry_after: None,
            });
        }
        let events = FakeProvider::materialize(&FakeStep::text_round("done"), session, message);
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

fn configure_routing(f: &Fixture, model: &str, fallback: &str) {
    std::fs::write(f._dir.path().join("config.toml"),format!(
        "schema_version = 3\n[engine.modules]\nmodel = {model:?}\nfallback = {fallback:?}\n[engine.module_policy.model]\non_failure = 'builtin'\n[engine.module_policy.fallback]\non_failure = 'builtin'\n"
    )).unwrap();
}

async fn cases(f: &Fixture, catalog: PreparedCatalog, id: &str) {
    let (refresh, registry) = install(f, &catalog).await;
    let provider = Arc::new(Routes::default());
    let roles = [
        "review",
        "errmodel",
        "errfallback",
        "invalidmodel",
        "invalidfallback",
        "stop",
    ]
    .into_iter()
    .map(|role| {
        (
            role.to_string(),
            CategoryEntry::from_candidates(&["a".into(), "b".into(), "a".into(), "c".into()])
                .unwrap(),
        )
    })
    .collect();
    let e = test_engine(f, provider.clone())
        .with_model_categories(Arc::new(CategoryRegistry::from_entries(roles)))
        .with_module_source(refresh.clone())
        .with_retry_policy(Arc::new(NoRetry));
    let agent = crate::fixtures::agent("build", "a", f._dir.path().into());
    let create = async |role: &str| {
        e.create_initialized(
            None,
            crate::fixtures::project(None, "build", "a", f._dir.path().to_string_lossy()),
            SessionInit {
                model_role: Some(role.into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    };
    let run = async |s, expected: &[&str], ok| {
        e.admit_user_prompt(s, "private input".into())
            .await
            .unwrap();
        let result = e.run_turn(s, &agent, CancellationToken::new()).await;
        assert_eq!(
            std::mem::take(&mut *provider.0.lock().unwrap()),
            expected,
            "{result:?}"
        );
        assert_eq!(result.is_ok(), ok, "{result:?}");
        if ok {
            assert_eq!(result.unwrap(), FinishReason::Stop);
        }
    };
    let pinned = create("review").await;
    configure_routing(f, id, id);
    run(pinned, &["b", "c"], true).await;
    for (role, model, fallback, expected, ok, notice) in [
        ("review", id, "builtin", &["b", "a"][..], true, None),
        ("review", "builtin", id, &["a", "c"], true, None),
        ("review", "builtin", "builtin", &["a", "b"], true, None),
        ("stop", id, id, &["b"], false, None),
        ("invalidmodel", id, id, &[], false, None),
        ("invalidfallback", id, id, &["b"], false, None),
        ("errmodel", id, id, &["a", "c"], true, Some("model")),
        ("errfallback", id, id, &["b", "a"], true, Some("fallback")),
    ] {
        configure_routing(f, model, fallback);
        let s = create(role).await;
        run(s, expected, ok).await;
        let log = e.replay(s).await.unwrap();
        let notices = log
            .iter()
            .filter_map(|env| match &env.event {
                Event::Extension {
                    bundle,
                    kind,
                    payload,
                    ..
                } if bundle == "hya/engine" && kind == "module_fallback" => Some(payload.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(notices,notice.map(|slot|json!({"slot":slot,"provider":id,"reason":"module execution failed","success":true})).into_iter().collect::<Vec<_>>());
        if ok {
            let proj = Projection::from_events(&log);
            let m = proj
                .session
                .messages
                .iter()
                .find(|m| m.role == Role::Assistant)
                .unwrap();
            assert_eq!(m.model.as_ref().unwrap().as_str(), expected[0]);
            assert_eq!(proj.session.model.unwrap().as_str(), "a");
        }
    }
    configure_routing(f, "builtin", "builtin");
    e.refresh_session_bundles(pinned).await.unwrap();
    run(pinned, &["b", "c"], true).await;
    registry
        .set_bundle_enabled("default", id, false)
        .await
        .unwrap();
    refresh
        .refresh_explicit(&e.runtime_registry())
        .await
        .unwrap();
    run(pinned, &[], false).await;
    run(create("review").await, &["a", "b"], true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_selection_and_failover() {
    let f = Fixture::build_without_direct_load().await;
    cases(&f, prepare("engine", "apis, services"), NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_selection_and_failover() {
    let f = Fixture::build_without_direct_load().await;
    cases(&f, process(&f, "pure"), PROCESS).await;
}
