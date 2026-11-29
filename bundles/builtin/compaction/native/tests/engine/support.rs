//! Engine fixtures for the `hya/compaction` turn tests: an in-memory store,
//! the standard tools over the first-party agent rosters, and this bundle's
//! rewriters and reducers loaded from its library.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hya_bundle::BundleCatalog;
use hya_engine::{
    AgentCatalog, AgentSpec, CreateSession, EventBus, RuntimeRegistry, SessionEngine,
};
use hya_proto::{AgentName, ModelRef, SessionId, SessionKind};
use hya_provider::{Provider, ProviderRouter};
use hya_store::SessionStore;
use hya_tool::{PermissionPlane, PermissionRules};
use hya_tool_loader::MinimalHostRuntime;
use serde_json::{Value, json};

static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

/// Zero-delay retry schedule, so retries never sleep.
const ZERO_RETRY_WAITS: [Duration; 8] = [Duration::ZERO; 8];

/// This bundle's registrations, loaded with `config` as its bundle config.
fn compaction(config: Value) -> hya_runtime_abi::NativeRegistrations {
    hya_tool_loader::load_v2(
        "hya/compaction",
        Arc::new(MinimalHostRuntime::with_bundle_config(move |id| {
            if id == "hya/compaction" {
                config.clone()
            } else {
                Value::Null
            }
        })),
    )
    .expect("load the hya/compaction library")
}

/// The `hya/compaction` rewriters with `keep_recent` set through the bundle's
/// own config (each load binds its own runtime, so tests do not share it).
pub fn compaction_rewriters(keep_recent: usize) -> Vec<Arc<dyn hya_context::rewrite::Rewriter>> {
    compaction(json!({ "keep_recent": keep_recent })).rewriters
}

/// The engine with the `hya/compaction` rewriters and reducers.
pub async fn fixture_engine(
    store: SessionStore,
    router: Arc<ProviderRouter>,
    runtime: Arc<RuntimeRegistry>,
    permission: PermissionPlane,
    bus: EventBus,
) -> SessionEngine {
    let regs = compaction(Value::Null);
    let engine =
        SessionEngine::new(store, router, runtime, permission, bus).with_rewriters(regs.rewriters);
    engine
        .register_native_projection_reducers(regs.projection_reducers)
        .expect("register compaction reducers");
    engine
}

/// The standard tools over the first-party `hya/core-agents` and
/// `hya/multi-agent` rosters.
pub fn builtin_test_runtime() -> Arc<RuntimeRegistry> {
    hya_bundle_prepare::install_source_preparer();
    let catalogs = ["hya/core-agents", "hya/multi-agent"]
        .map(|id| hya_bundle::first_party_bundle(id).expect("first-party roster"));
    let bundles = BundleCatalog::from_verified_catalogs(&catalogs).expect("roster catalog");
    let catalog = AgentCatalog::new(Arc::new(bundles)).expect("roster agent catalog");
    Arc::new(RuntimeRegistry::new(
        hya_engine::kernel::tools::standard_registry(),
        Arc::new(catalog),
    ))
}

/// [`fixture_engine`] on an in-memory store over [`builtin_test_runtime`].
pub async fn engine_with_provider(
    provider: Arc<dyn Provider>,
    rules: PermissionRules,
) -> SessionEngine {
    engine_with_router_and_runtime(
        Arc::new(ProviderRouter::new().with(provider)),
        builtin_test_runtime(),
        rules,
    )
    .await
}

/// [`fixture_engine`] on an in-memory store with zero retry backoff.
pub async fn engine_with_router_and_runtime(
    router: Arc<ProviderRouter>,
    runtime: Arc<RuntimeRegistry>,
    rules: PermissionRules,
) -> SessionEngine {
    let store = SessionStore::connect_memory().await.expect("memory store");
    let (permission, _rx) = PermissionPlane::new(rules);
    fixture_engine(store, router, runtime, permission, EventBus::default())
        .await
        .with_round_retry_waits(&ZERO_RETRY_WAITS)
}

/// Create a root project session on `engine`.
pub async fn create_root_session(
    engine: &SessionEngine,
    agent: &str,
    model: &str,
    workdir: &Path,
) -> SessionId {
    engine
        .create(CreateSession {
            parent: None,
            agent: AgentName::new(agent),
            model: ModelRef::new(model),
            workdir: workdir.to_string_lossy().into_owned(),
            project: None,
            kind: SessionKind::Project,
        })
        .await
        .expect("create root session")
}

pub fn agent_spec(name: &str, model: &str, workdir: impl Into<PathBuf>) -> AgentSpec {
    AgentSpec {
        name: AgentName::new(name),
        model: ModelRef::new(model),
        system_prompt: String::new(),
        workdir: workdir.into(),
        reasoning: None,
    }
}

/// A temporary working directory removed on drop.
pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(label: &str) -> Self {
        let sequence = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hya-compaction-{label}-{}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create test workdir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
