//! Exercise engine decisions against real native and process providers.
use super::*;
use crate::app::config::user_profile_config;
use crate::provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
};
use hya_domain::domain::{FinishReason, MessageId, ModelRef};
use hya_engine::modules::{
    ModuleError, ModuleSource, RetryDecision, RetryFailure, RetryFailureClass, RetryInput,
    RetryPhase,
};
use std::sync::atomic::AtomicUsize;

const NATIVE: &str = "test/bus-engine";
#[cfg(feature = "builtins")]
const PROCESS: &str = "test/js-engine";

#[cfg(feature = "builtins")]
fn process(f: &Fixture, mode: &str) -> PreparedCatalog {
    process_with_window(f, mode, 2 << 20)
}

#[cfg(feature = "builtins")]
fn process_with_window(f: &Fixture, mode: &str, window: usize) -> PreparedCatalog {
    process_variant(f, mode, window, "")
}

#[cfg(feature = "builtins")]
fn process_variant(f: &Fixture, mode: &str, window: usize, fault: &str) -> PreparedCatalog {
    use crate::app::engine_modules::wire;
    use std::fmt::Write;
    let mut manifest = String::from("mounts:\n  exports:\n");
    let mut export = |namespace: &str, operation: &str, streams: bool, digest: String| {
        writeln!(
            manifest,
            r#"    - point: {namespace}/{operation}
      topology: exclusive
      mode: {mode}
      streams: {streams}
      contract:
        namespace: {namespace}
        operation: {operation}
        major: 1
        revision: 1
        schema_sha256: "{digest}""#,
        )
        .unwrap();
    };
    for (spec, streams) in [
        (wire::retry_decide(), false),
        (wire::model_select(), false),
        (wire::fallback_select(), false),
        (wire::reasoning_resolve(), false),
        (wire::continuation_after_round(), false),
        (wire::continuation_after_turn(), false),
        (wire::tools_select(), fault != "unary tools"),
        (wire::context_build(), true),
        (wire::compaction_decide(), false),
        (wire::compaction_plan(), true),
    ] {
        if (spec.operation == "plan" && fault == "missing plan")
            || (spec.operation == "after_turn" && fault == "missing turn")
        {
            continue;
        }
        let digest = if (spec.operation == "plan" && fault == "wrong plan")
            || (spec.operation == "after_round" && fault == "wrong round")
        {
            hex::encode([0xaa; 32])
        } else {
            hex::encode(spec.schema_sha256)
        };
        export(&spec.namespace, &spec.operation, streams, digest);
    }
    export("engine.test", "records", true, hex::encode([7; 32]));
    let script = format!(
        "const WINDOW = {window}, MODE = {mode:?}, fault = {fault:?}, MARKER = {:?};\n{}",
        f._dir.path().join("started"),
        include_str!("engine.ts")
    );
    process_v2::js_bundle_with_assets(
        PROCESS,
        "js-engine",
        &manifest,
        &script,
        &[
            (
                "engine.gen.ts",
                include_str!("../../../../../bundle/shared/hya-bus-process/engine.gen.ts"),
            ),
            (
                "engine.ts",
                include_str!("../../../../../bundle/shared/hya-bus-process/engine.ts"),
            ),
            (
                "tools.ts",
                include_str!("../../../../../bundle/shared/hya-bus-process/tools.ts"),
            ),
            (
                "compaction.ts",
                include_str!("../../../../../bundle/shared/hya-bus-process/compaction.ts"),
            ),
            (
                "context.ts",
                include_str!("../../../../../bundle/shared/hya-bus-process/context.ts"),
            ),
        ],
    )
}

async fn install(
    f: &Fixture,
    catalog: &PreparedCatalog,
) -> (Arc<InstalledBundleRefresh>, BundleRegistry) {
    let path = f._dir.path().join("registry.sqlite3");
    let registry = test_registry::connect(path.to_str().unwrap())
        .await
        .unwrap();
    let refresh = Arc::new(
        InstalledBundleRefresh::new(test_registry::source(path))
            .with_config_file(f._dir.path().join("config.toml"))
            .with_host_runtime(f.host.clone()),
    );
    install_host_peer(&registry, &agent_only_catalog(), 1).await;
    install_host_peer(&registry, catalog, 2).await;
    refresh
        .refresh_explicit(&f.engine.runtime_registry())
        .await
        .unwrap();
    (refresh, registry)
}

fn configure(f: &Fixture, id: &str, policy: &str) {
    std::fs::write(f._dir.path().join("config.toml"), format!(
        "schema_version = 3\n[engine.modules]\nretry = {id:?}\n[engine.module_policy.retry]\n{policy}\n"
    )).unwrap();
}

fn request(status: u16) -> RetryInput {
    RetryInput {
        failure: RetryFailure {
            class: RetryFailureClass::Transient,
            phase: RetryPhase::BeforeStream,
            http_status: Some(status),
            retry_after: (status == 429).then_some(Duration::from_secs(15)),
        },
        retries_used: 0,
        max_retries: 8,
        suggested_delay: Duration::from_secs(5),
        max_delay: Duration::from_secs(60),
        remaining_budget: None,
    }
}

async fn contract_cases(f: &Fixture, refresh: &InstalledBundleRefresh, id: &str) {
    configure(f, id, "");
    let cfg = user_profile_config(refresh.config_file(), "default").unwrap();
    refresh
        .validate_modules(&f.engine.runtime_registry(), &cfg)
        .await
        .unwrap();
    let table = refresh.bind(f.root, &Arc::default()).await.unwrap();
    let retry = table.retry.as_ref().unwrap();
    assert!(!retry.binding().unwrap().fallback);
    assert_eq!(
        retry.binding().unwrap().timeout,
        Duration::from_millis(1500)
    );
    assert_eq!(retry.binding().unwrap().max_output_bytes, 1024);
    assert_eq!(
        retry.decide(&request(429)).await,
        Ok(RetryDecision::RetryAfter {
            delay: Duration::ZERO
        })
    );
    let mut explicit = request(429);
    explicit.failure.http_status = None;
    explicit.failure.retry_after = Some(Duration::ZERO);
    explicit.remaining_budget = Some(Duration::from_secs(2));
    assert_eq!(
        retry.decide(&explicit).await,
        Ok(RetryDecision::RetryAfter {
            delay: Duration::from_millis(1)
        })
    );
    assert_eq!(retry.decide(&request(599)).await, Ok(RetryDecision::Stop));
    for status in [500, 501, 504] {
        assert_eq!(
            retry.decide(&request(status)).await,
            Err(ModuleError::InvalidDecision),
            "{status}"
        );
    }
    assert_eq!(
        retry.decide(&request(503)).await,
        Err(ModuleError::ExecutionFailed)
    );
    assert_ne!(
        retry.decide(&request(502)).await,
        Err(ModuleError::ExecutionFailed)
    );
    configure(f, id, "max_output_bytes = 1\non_failure = 'builtin'");
    let limited = refresh.bind(f.root, &Arc::default()).await.unwrap();
    let limited = limited.retry.as_ref().unwrap();
    assert!(limited.binding().unwrap().fallback);
    assert_eq!(
        limited.decide(&request(429)).await,
        Err(ModuleError::InvalidDecision)
    );
    assert_eq!(
        retry.decide(&request(429)).await,
        Ok(RetryDecision::RetryAfter {
            delay: Duration::ZERO
        })
    );
    configure(f, "builtin", "");
    assert!(
        refresh
            .bind(f.root, &Arc::default())
            .await
            .unwrap()
            .retry
            .is_none()
    );
    configure(f, "test/missing", "on_failure = 'builtin'");
    let cfg = user_profile_config(refresh.config_file(), "default").unwrap();
    let error = refresh
        .validate_modules(&f.engine.runtime_registry(), &cfg)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("retry") && error.contains("test/missing"),
        "{error}"
    );
    assert!(refresh.bind(f.root, &Arc::default()).await.is_err());
    let bare =
        InstalledBundleRefresh::new(test_registry::source(f._dir.path().join("missing.sqlite3")))
            .with_builtin_selection(crate::bundle::BuiltinBundleSelection::bare());
    bare.validate_modules(&f.engine.runtime_registry(), &cfg)
        .await
        .unwrap();
    assert!(
        bare.bind(f.root, &Arc::default())
            .await
            .unwrap()
            .retry
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_retry_uses_only_the_exact_pure_contract() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &prepare("engine", "apis, services")).await;
    contract_cases(&f, &refresh, NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn js_retry_rejects_scoped_and_cancels_on_revocation() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, registry) = install(&f, &process(&f, "scoped")).await;
    configure(&f, PROCESS, "on_failure = 'builtin'");
    let error = refresh.bind(f.root, &Arc::default()).await.err().unwrap();
    assert!(error.contains("incompatible"), "{error}");
    registry.uninstall(PROCESS).await.unwrap();
    install_host_peer(&registry, &process(&f, "pure"), 3).await;
    refresh
        .refresh_explicit(&f.engine.runtime_registry())
        .await
        .unwrap();
    contract_cases(&f, &refresh, PROCESS).await;
    configure(&f, PROCESS, "timeout_ms = 25\non_failure = 'builtin'");
    let short = refresh.bind(f.root, &Arc::default()).await.unwrap();
    assert_eq!(
        short.retry.as_ref().unwrap().decide(&request(506)).await,
        Err(ModuleError::Timeout)
    );
    configure(&f, PROCESS, "on_failure = 'builtin'");
    let table = refresh.bind(f.root, &Arc::default()).await.unwrap();
    let policy = table.retry.as_ref().unwrap();
    let delayed = request(505);
    let (result, ()) = tokio::join!(policy.decide(&delayed), async {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !f._dir.path().join("started").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        registry
            .set_bundle_enabled("default", PROCESS, false)
            .await
            .unwrap();
        refresh
            .refresh_explicit(&f.engine.runtime_registry())
            .await
            .unwrap();
    });
    assert_eq!(result, Err(ModuleError::Cancelled));
    assert_eq!(
        policy.decide(&request(429)).await,
        Err(ModuleError::Cancelled)
    );
}

struct FailFirst {
    status: u16,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for FailFirst {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self, _: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            max_context: 200_000,
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        _: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(ProviderError::HttpStatus {
                status: self.status,
                message: "original error".into(),
                retry_after: (self.status == 429).then_some(Duration::from_secs(15)),
            });
        }
        let events = FakeProvider::materialize(&FakeStep::text_round("done"), session, message);
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

async fn session(f: &Fixture, engine: &SessionEngine, parent: Option<SessionId>) -> SessionId {
    engine
        .create(crate::fixtures::project(
            parent,
            "build",
            "fake",
            f._dir.path().to_string_lossy(),
        ))
        .await
        .unwrap()
}

fn test_engine(f: &Fixture, provider: Arc<dyn Provider>) -> SessionEngine {
    SessionEngine::new(
        f.store.clone(),
        Arc::new(ProviderRouter::new().with(provider)),
        f.engine.runtime_registry(),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    )
}

fn retry_engine(
    f: &Fixture,
    refresh: &Arc<InstalledBundleRefresh>,
    provider: &Arc<FailFirst>,
) -> SessionEngine {
    test_engine(f, provider.clone())
        .with_module_source(refresh.clone())
        .with_round_retry_waits(&[Duration::ZERO])
}

async fn exercise_retry(f: &Fixture, refresh: &Arc<InstalledBundleRefresh>, id: &str) {
    for (status, on_failure, retries, fallbacks) in [
        (503, "error", 0, 0),
        (503, "builtin", 1, 1),
        (502, "builtin", 0, 0),
        (501, "builtin", 0, 0),
        (504, "builtin", 0, 0),
        (429, "error", 1, 0),
    ] {
        let provider = Arc::new(FailFirst {
            status,
            calls: AtomicUsize::new(0),
        });
        let engine = retry_engine(f, refresh, &provider);
        let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
        let s = engine
            .create(crate::fixtures::project(
                None,
                "build",
                "fake",
                f._dir.path().to_string_lossy(),
            ))
            .await
            .unwrap();
        configure(f, id, &format!("on_failure = {on_failure:?}"));
        engine.admit_user_prompt(s, "test".into()).await.unwrap();
        let result = engine.run_turn(s, &agent, CancellationToken::new()).await;
        assert_eq!(
            provider.calls.load(Ordering::Relaxed),
            1 + retries,
            "{status} {on_failure} {result:?}"
        );
        if retries > 0 {
            assert_eq!(result.unwrap(), FinishReason::Stop);
        } else {
            assert!(result.unwrap_err().to_string().contains("original error"));
        }
        let log = engine.replay(s).await.unwrap();
        let count = |name: &str| {
            log.iter()
                .filter(|env| {
                    matches!(&env.event,
            Event::Extension { bundle, kind, .. } if bundle == "hya/engine" && kind == name)
                })
                .count()
        };
        assert_eq!(count("round_retry"), retries);
        assert_eq!(count("module_fallback"), fallbacks);
        for env in &log {
            if let Event::Extension { kind, payload, .. } = &env.event
                && kind == "module_fallback"
            {
                assert_eq!(
                    *payload,
                    json!({"slot":"retry","provider":id,"reason":"module execution failed","success":true})
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_retry_notices_and_request_count_are_exact() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &prepare("engine", "apis, services")).await;
    exercise_retry(&f, &refresh, NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn js_retry_notices_and_request_count_are_exact() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, _) = install(&f, &process(&f, "pure")).await;
    exercise_retry(&f, &refresh, PROCESS).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_roots_follow_edits_and_existing_trees_keep_their_policy() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, registry) = install(&f, &prepare("engine", "apis, services")).await;
    let provider = Arc::new(FailFirst {
        status: 503,
        calls: AtomicUsize::new(0),
    });
    let engine = retry_engine(&f, &refresh, &provider);
    let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
    let create = |parent| {
        engine.create(crate::fixtures::project(
            parent,
            "build",
            "fake",
            f._dir.path().to_string_lossy(),
        ))
    };
    let run = async |session, attempts| {
        provider.calls.store(0, Ordering::Relaxed);
        engine
            .admit_user_prompt(session, "go".into())
            .await
            .unwrap();
        let result = engine
            .run_turn(session, &agent, CancellationToken::new())
            .await;
        assert_eq!(
            provider.calls.load(Ordering::Relaxed),
            attempts,
            "{result:?}"
        );
        assert_eq!(result.is_ok(), attempts == 2, "{result:?}");
    };
    configure(&f, "builtin", "");
    let first = create(None).await.unwrap();
    let next = create(None).await.unwrap();
    configure(&f, NATIVE, "on_failure = 'error'");
    run(first, 1).await;
    configure(&f, NATIVE, "on_failure = 'builtin'");
    let child = create(Some(first)).await.unwrap();
    run(child, 1).await;
    run(next, 2).await;
    engine.refresh_session_bundles(first).await.unwrap();
    run(first, 1).await;
    engine.archive_session(first).await.unwrap();
    engine.unarchive_session(first).await.unwrap();
    run(first, 2).await;
    configure(&f, "builtin", "");
    registry
        .set_bundle_enabled("default", NATIVE, false)
        .await
        .unwrap();
    refresh
        .refresh_explicit(&engine.runtime_registry())
        .await
        .unwrap();
    run(first, 1).await;
    run(create(None).await.unwrap(), 2).await;
    registry
        .set_bundle_enabled("default", NATIVE, true)
        .await
        .unwrap();
    refresh
        .refresh_explicit(&engine.runtime_registry())
        .await
        .unwrap();
    run(first, 1).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn explicit_provider_wins_even_with_competing_contracts_and_after_upgrade() {
    let f = Fixture::build_without_direct_load().await;
    let (refresh, registry) = install(&f, &prepare("engine", "apis, services")).await;
    install_host_peer(&registry, &process(&f, "pure"), 3).await;
    refresh
        .refresh_explicit(&f.engine.runtime_registry())
        .await
        .unwrap();
    configure(&f, NATIVE, "");
    let old = refresh.bind(f.root, &Arc::default()).await.unwrap();
    let policy = old.retry.as_ref().unwrap();
    assert_eq!(policy.binding().unwrap().provider, NATIVE);
    configure(&f, PROCESS, "");
    let other = refresh.bind(f.root, &Arc::default()).await.unwrap();
    let selected = other.retry.as_ref().unwrap();
    assert_eq!(selected.binding().unwrap().provider, PROCESS);
    let status = request(429);
    assert_eq!(
        selected.decide(&status).await,
        Ok(RetryDecision::RetryAfter {
            delay: Duration::ZERO
        })
    );
    registry.uninstall(NATIVE).await.unwrap();
    install_host_peer(
        &registry,
        &prepare_revision("engine", "apis, services", "_new"),
        4,
    )
    .await;
    refresh
        .refresh_explicit(&f.engine.runtime_registry())
        .await
        .unwrap();
    assert_eq!(
        policy.decide(&status).await,
        Ok(RetryDecision::RetryAfter {
            delay: Duration::ZERO
        })
    );
}

#[cfg(feature = "builtins")]
#[path = "composition/mod.rs"]
mod composition;

#[path = "record_streams.rs"]
mod record_streams;

#[path = "continuation.rs"]
mod continuation;
#[path = "reasoning.rs"]
mod reasoning;
#[path = "routing.rs"]
mod routing;
#[path = "tools.rs"]
mod tools;

#[path = "context.rs"]
mod context;

#[path = "compaction.rs"]
mod compaction;
