//! Provider View backend and remote model cache integration tests.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use futures::future::BoxFuture;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use hya_backend::engine::{AgentSpec, EventBus, SessionEngine};
use hya_backend::permission::{PermissionPlane, PermissionPolicy};
use hya_backend::store::SessionStore;
use hya_native_v3_wire::domain::{AgentName, ModelRef};
use serde_json::{Value, json};

use crate::app::support;
use crate::environment::{EnvVarGuard, env_lock};
use crate::server::support::http;

#[derive(Default)]
struct Seen {
    model_list_auth: Vec<Option<String>>,
    chat_bodies: Vec<Value>,
    chat_auth: Vec<Option<String>>,
}

#[derive(Clone, Default)]
struct Fake {
    seen: Arc<StdMutex<Seen>>,
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

async fn list_models(State(fake): State<Fake>, headers: HeaderMap) -> axum::response::Response {
    let auth = bearer(&headers);
    fake.seen.lock().unwrap().model_list_auth.push(auth.clone());
    if auth.as_deref() == Some("Bearer bad-key") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    axum::Json(json!({
        "data": [
            {"id": "alpha", "name": "Alpha", "context_length": 64000},
            {"id": "vendor/beta:free"}
        ]
    }))
    .into_response()
}

async fn chat(
    State(fake): State<Fake>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> axum::response::Response {
    {
        let mut seen = fake.seen.lock().unwrap();
        seen.chat_auth.push(bearer(&headers));
        seen.chat_bodies.push(body);
    }
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"h\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
}

async fn fake_provider() -> (String, Fake) {
    let fake = Fake::default();
    let app = axum::Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}/v1"), fake)
}

struct Env {
    root: PathBuf,
    config: PathBuf,
    auth: PathBuf,
    cache_home: PathBuf,
    _guard: EnvVarGuard,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn env(label: &str, config_yaml: Option<&str>) -> Env {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "hya-provider-control-{label}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    let config_home = root.join("config");
    let cache_home = root.join("cache");
    let data_home = root.join("data");
    let home = root.join("home");
    std::fs::create_dir_all(config_home.join("hya")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let config = config_home.join("hya/config.toml");
    if let Some(toml) = config_yaml {
        if let Some(i) = toml.find("[providers") {
            std::fs::write(&config, &toml[..i]).unwrap();
            std::fs::write(
                config.with_file_name("models.toml"),
                format!("schema_version = 1\n{}", &toml[i..]),
            )
            .unwrap();
        } else {
            std::fs::write(&config, toml).unwrap();
        }
    }
    let mut guard = EnvVarGuard::new();
    guard.set("XDG_CONFIG_HOME", &config_home);
    guard.set("XDG_CACHE_HOME", &cache_home);
    guard.set("XDG_DATA_HOME", &data_home);
    guard.set("HYA_HOME", "");
    guard.set("HOME", &home);
    guard.set("HYA_MODELS_CONFIG", "");
    guard.set("HYA_DISABLE_MODELS_FETCH", "1");
    guard.set("HYA_DISABLE_LOCAL_DISCOVERY", "1");
    Env {
        auth: data_home.join("hya"),
        root,
        config,
        cache_home,
        _guard: guard,
    }
}

fn full_kinds() -> Arc<hya_backend::app::provider_kinds::ProviderKinds> {
    let mut kinds = hya_backend::app::provider_kinds::ProviderKinds::core();
    kinds.register(
        "fixture/anthropic",
        hya_backend::provider::ProviderKindEntry {
            protocol: crate::provider_test_support::stub_protocol("anthropic"),
            auth_flow: None,
        },
    );
    Arc::new(kinds)
}

async fn app(
    engine_router: hya_backend::provider::ProviderRouter,
) -> (axum::Router, hya_backend::server::AppState) {
    app_with_kinds(engine_router, full_kinds()).await
}

async fn app_with_kinds(
    engine_router: hya_backend::provider::ProviderRouter,
    kinds: Arc<hya_backend::app::provider_kinds::ProviderKinds>,
) -> (axum::Router, hya_backend::server::AppState) {
    let (app, state, _) = app_with_manager(engine_router, kinds).await;
    (app, state)
}

async fn app_with_manager(
    engine_router: hya_backend::provider::ProviderRouter,
    kinds: Arc<hya_backend::app::provider_kinds::ProviderKinds>,
) -> (
    axum::Router,
    hya_backend::server::AppState,
    Arc<hya_backend::app::ProviderManager>,
) {
    let (permission, _rx) = PermissionPlane::new(PermissionPolicy::default());
    let store = SessionStore::connect_memory().await.unwrap();
    let engine = Arc::new(SessionEngine::new(
        store.clone(),
        Arc::new(engine_router),
        support::test_runtime(Arc::new(hya_backend::app::bare_tool_registry()), &[]),
        permission,
        EventBus::default(),
    ));
    let manager = Arc::new(hya_backend::app::ProviderManager::new(
        Arc::clone(&engine),
        kinds,
    ));
    let state = hya_backend::server::AppState::builder(
        store.clone(),
        engine,
        Arc::new(AgentSpec {
            name: AgentName::new("build"),
            model: ModelRef::new("hya/offline"),
            system_prompt: "x".to_string(),
            workdir: std::env::temp_dir(),
            reasoning: None,
        }),
    )
    .with_provider_control(Arc::clone(&manager))
    .build();
    (hya_backend::server::router(state.clone()), state, manager)
}

async fn send(app: &axum::Router, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    let (status, bytes) = http::request_bytes(app, method, uri, &[], body).await;
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, json)
}

async fn ok(app: &axum::Router, method: Method, uri: &str, body: Value) -> Value {
    http::expect_ok(send(app, method, uri, body).await)
}

fn model<'a>(provider: &'a Value, id: &str) -> Option<&'a Value> {
    provider["models"]
        .as_array()?
        .iter()
        .find(|model| model["modelId"] == id)
}

/// An OAuth flow that is never run: it only gives its kind an OAuth type.
struct NoLoginFlow;

impl hya_backend::provider::ProviderAuthFlow for NoLoginFlow {
    fn oauth_type(&self) -> &str {
        "acme-oauth"
    }
    fn default_base_url(&self) -> &str {
        "http://127.0.0.1:9/v1"
    }
    fn default_model(&self) -> &str {
        "m"
    }
    fn login<'a>(
        &'a self,
        _: hya_backend::provider::OAuthLoginRequest,
        _: Arc<dyn hya_backend::provider::OAuthHttpClient>,
    ) -> BoxFuture<
        'a,
        Result<hya_backend::provider::OAuthCredential, hya_backend::provider::OAuthError>,
    > {
        Box::pin(async move { unreachable!("the listing never logs in") })
    }
    fn refresh<'a>(
        &'a self,
        _: &'a hya_backend::provider::OAuthCredential,
        _: Arc<dyn hya_backend::provider::OAuthHttpClient>,
    ) -> BoxFuture<
        'a,
        Result<hya_backend::provider::OAuthCredential, hya_backend::provider::OAuthError>,
    > {
        Box::pin(async move { unreachable!("the listing never refreshes") })
    }
}

#[tokio::test]
async fn provider_list_carries_registered_kinds_without_aliases() {
    crate::common::isolate!(
        provider_list_carries_registered_kinds_without_aliases,
        Some("app_provider_control_list_kinds")
    );
    let _lock = env_lock().await;
    let _env = env("protocols", None);
    let mut kinds = hya_backend::app::provider_kinds::ProviderKinds::core();
    for (label, auth_flow) in [
        (
            "acme-wire",
            Some(Arc::new(NoLoginFlow) as Arc<dyn hya_backend::provider::ProviderAuthFlow>),
        ),
        ("anthropic", None),
    ] {
        kinds.register(
            "test/bundle",
            hya_backend::provider::ProviderKindEntry {
                protocol: crate::provider_test_support::stub_protocol(label),
                auth_flow,
            },
        );
    }
    let (offline, _) = hya_backend::app::offline_router(None);
    let (app, _) = app_with_kinds(offline, Arc::new(kinds)).await;

    let body = ok(&app, Method::GET, "/v2/providers", Value::Null).await;
    let stub = "stub protocol (OpenAI Chat wire)";
    assert_eq!(
        body["protocols"],
        json!([
            {"kind": "acme-wire", "description": stub, "supportsOauth": true},
            {"kind": "anthropic", "description": stub},
            {"kind": "openai", "description": "OpenAI Chat Completions (<base>/chat/completions)"},
        ])
    );
}

#[tokio::test]
async fn upsert_fetches_models_saves_keys_and_edits_models_live() {
    crate::common::isolate!(
        upsert_fetches_models_saves_keys_and_edits_models_live,
        Some("app_provider_control_upsert_live")
    );
    let _lock = env_lock().await;
    let env = env("upsert", None);
    let (base_url, fake) = fake_provider().await;
    let (new_url, new_endpoint) = fake_provider().await;
    let (offline, _) = hya_backend::app::offline_router(None);
    let (app, state) = app(offline).await;
    let mut updates = state.subscribe_catalog_updates();

    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw",
        json!({"kind": " openai ", "baseUrl": base_url, "apiKey": " sk-first "}),
    )
    .await;
    assert_eq!(body["discovery"]["ok"], true);
    assert_eq!(body["discovery"]["modelCount"], 2);
    let provider = &body["provider"];
    assert_eq!(provider["summary"]["kind"], "openai");
    assert_eq!(provider["summary"]["keySource"], "saved");
    assert_eq!(provider["summary"]["auth"], "AUTH_STATUS_CREDENTIALED");
    let alpha = model(provider, "alpha").expect("alpha fetched");
    assert_eq!(alpha["source"], "remote");
    assert_eq!(alpha["displayName"], "Alpha");
    assert_eq!(alpha["contextLimit"], "64000");
    assert!(model(provider, "vendor/beta:free").is_some());
    assert_eq!(updates.try_recv().unwrap()["type"], "catalog.updated");
    assert_eq!(
        fake.seen.lock().unwrap().model_list_auth,
        vec![Some("Bearer sk-first".to_string())]
    );

    let config = std::fs::read_to_string(env.config.with_file_name("models.toml")).unwrap();
    assert!(
        config.contains("[providers.gw]") && !config.contains("sk-first"),
        "{config}"
    );
    let key_file = env.auth.join("auth.json");
    assert!(!env.root.join("config/hya/auth").exists());
    assert!(!env.root.join("config/hya/auth.json").exists());
    assert!(
        std::fs::read_to_string(&key_file)
            .unwrap()
            .contains("sk-first")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Model probe runs through the live route with the saved key.
    let probe = ok(
        &app,
        Method::POST,
        "/v2/providers/gw/test",
        json!({"modelId": "alpha"}),
    )
    .await;
    assert_eq!(probe["ok"], true);
    assert_eq!(probe["text"], "h");
    assert_eq!(probe["finishReason"], "length");
    {
        let seen = fake.seen.lock().unwrap();
        let req = seen.chat_bodies.last().unwrap();
        assert_eq!(req["model"], "alpha");
        assert_eq!(req["max_tokens"], 1);
        assert!(req.get("tools").is_none());
        assert_eq!(
            seen.chat_auth.last().unwrap().as_deref(),
            Some("Bearer sk-first")
        );
    }

    // Endpoint change without apiKey preserves the saved credential.
    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw",
        json!({"kind": "openai", "baseUrl": new_url}),
    )
    .await;
    assert_eq!(body["provider"]["summary"]["keySource"], "saved");
    assert_eq!(
        new_endpoint.seen.lock().unwrap().model_list_auth,
        vec![Some("Bearer sk-first".to_string())]
    );

    // Replacing and removing keys applies live without restart.
    let body = ok(
        &app,
        Method::PUT,
        "/v2/auth/gw",
        json!({"apiKey": "sk-second"}),
    )
    .await;
    assert_eq!(body["discovery"]["modelCount"], 2);
    assert_eq!(
        new_endpoint
            .seen
            .lock()
            .unwrap()
            .model_list_auth
            .last()
            .unwrap()
            .as_deref(),
        Some("Bearer sk-second")
    );
    assert_eq!(
        send(
            &app,
            Method::POST,
            "/v2/providers/gw/test",
            json!({"modelId": "alpha"})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        new_endpoint
            .seen
            .lock()
            .unwrap()
            .chat_auth
            .last()
            .unwrap()
            .as_deref(),
        Some("Bearer sk-second")
    );

    let registrations = env.auth.join("auth-registrations.json");
    std::fs::write(
        &registrations,
        r#"{"gw":{"2":{"oauth_type":"chatgpt-plan","client_id":"saved-client"}}}"#,
    )
    .unwrap();
    let body = ok(&app, Method::DELETE, "/v2/auth/gw", Value::Null).await;
    assert_eq!(body["provider"]["summary"]["keySource"], "none");
    assert_eq!(
        body["provider"]["summary"]["auth"],
        "AUTH_STATUS_UNAUTHENTICATED"
    );
    assert_eq!(
        hya_backend::app::auth::load_token_in(&env.auth, "gw").unwrap(),
        None
    );
    assert!(
        hya_backend::app::auth::accounts_in(&env.auth, "gw")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(registrations).unwrap()).unwrap(),
        json!({})
    );
    assert!(model(&body["provider"], "alpha").is_none());
    let body = ok(&app, Method::POST, "/v2/providers/gw/refresh", Value::Null).await;
    assert_eq!(body["discovery"]["modelCount"], 2);
    assert_eq!(
        send(
            &app,
            Method::POST,
            "/v2/providers/gw/test",
            json!({"modelId": "alpha"})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        new_endpoint.seen.lock().unwrap().chat_auth.last().unwrap(),
        &None
    );

    // Model override, patch, clear, bare entry, delete, and refresh.
    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw/models",
        json!({"modelId": "alpha", "displayName": "Alpha (mine)", "outputLimit": 1024}),
    )
    .await;
    let alpha = model(&body["provider"], "alpha").unwrap();
    assert_eq!(alpha["source"], "override");
    assert_eq!(alpha["contextLimit"], "64000");
    assert_eq!(alpha["outputLimit"], "1024");

    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw/models",
        json!({"modelId": "alpha", "contextLimit": 32000}),
    )
    .await;
    let alpha = model(&body["provider"], "alpha").unwrap();
    assert_eq!(alpha["displayName"], "Alpha (mine)");
    assert_eq!(alpha["contextLimit"], "32000");
    assert_eq!(alpha["outputLimit"], "1024");

    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw/models",
        json!({"modelId": "alpha", "displayName": "", "outputLimit": 0}),
    )
    .await;
    assert_eq!(
        model(&body["provider"], "alpha").unwrap()["displayName"],
        "Alpha"
    );

    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw/models",
        json!({"modelId": "bare/m"}),
    )
    .await;
    assert_eq!(
        model(&body["provider"], "bare/m").unwrap()["source"],
        "config"
    );

    let body = ok(
        &app,
        Method::DELETE,
        "/v2/providers/gw/models?modelId=alpha",
        Value::Null,
    )
    .await;
    assert_eq!(
        model(&body["provider"], "alpha").unwrap()["source"],
        "remote"
    );
    assert_eq!(
        send(
            &app,
            Method::DELETE,
            "/v2/providers/gw/models?modelId=alpha",
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    let body = ok(&app, Method::POST, "/v2/providers/gw/refresh", Value::Null).await;
    assert_eq!(body["discovery"]["modelCount"], 2);
    let (status, list) = send(&app, Method::GET, "/v2/providers", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !list["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "hya")
    );
    let (status, listed) = send(&app, Method::GET, "/v2/auth", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        listed
            .get("providerIds")
            .is_none_or(|ids| ids == &json!([]))
    );
}

#[tokio::test]
async fn failed_fetches_do_not_fail_upsert_and_bad_input_is_rejected() {
    crate::common::isolate!(
        failed_fetches_do_not_fail_upsert_and_bad_input_is_rejected,
        Some("app_provider_control_failed_fetches")
    );
    let _lock = env_lock().await;
    let env = env(
        "failures",
        Some("schema_version = 3\ndefault_model = \"hya/offline\"\n\n[providers]\n"),
    );
    let (base_url, _fake) = fake_provider().await;
    let (offline, _) = hya_backend::app::offline_router(None);
    let (app, _state) = app(offline).await;

    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw",
        json!({"kind": "anthropic", "baseUrl": "http://127.0.0.1:9/v1"}),
    )
    .await;
    assert!(body["discovery"].get("ok").is_none());
    assert!(
        body["discovery"]["errorMessage"]
            .as_str()
            .is_some_and(|m| !m.is_empty())
    );

    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/rejected",
        json!({"kind": "openai", "baseUrl": base_url, "apiKey": "bad-key"}),
    )
    .await;
    assert_eq!(body["discovery"]["result"], "auth_rejected");
    assert_eq!(
        body["provider"]["summary"]["auth"],
        "AUTH_STATUS_AUTH_REJECTED"
    );

    for payload in [
        json!({"kind": "bogus", "baseUrl": "https://x.example"}),
        json!({"kind": "openai", "baseUrl": "ftp://x.example"}),
        json!({"kind": "openai", "baseUrl": "https://user:pw@x.example"}),
        json!({"kind": "openai", "baseUrl": "not a url"}),
        // Only a process provider that declared `endpoint: none` may omit it.
        json!({"kind": "openai", "baseUrl": ""}),
    ] {
        let (status, body) = send(&app, Method::PUT, "/v2/providers/other", payload.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}: {body}");
    }
    assert!(
        !std::fs::read_to_string(env.config.with_file_name("models.toml"))
            .unwrap()
            .contains("other")
    );
    assert_eq!(
        send(
            &app,
            Method::POST,
            "/v2/providers/nope/refresh",
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &app,
            Method::PUT,
            "/v2/providers/nope/models",
            json!({"modelId": "m"})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn deferred_discovery_publishes_one_global_catalog_notice() {
    crate::common::isolate!(
        deferred_discovery_publishes_one_global_catalog_notice,
        Some("app_provider_control_deferred_discovery")
    );
    let _lock = env_lock().await;
    let (base_url, endpoint) = fake_provider().await;
    let files = env(
        "deferred-notice",
        Some(&format!(
            "schema_version = 3\n\n[providers.gw]\nkind = \"openai\"\nbase_url = \"{base_url}\"\nmodels = [\"configured\"]\n\n[providers.retired]\nkind = \"openai\"\nbase_url = \"{base_url}\"\nmodels = [\"configured\"]\n"
        )),
    );
    let store = SessionStore::connect_memory().await.unwrap();
    let config = hya_backend::app::resolve_runtime(None, hya_backend::app::RuntimeFlags::default())
        .await
        .unwrap();
    let mut runtime = hya_backend::app::ServerEngine::build(store, config)
        .await
        .unwrap()
        .assemble(|state| state)
        .unwrap();
    let router = hya_backend::server::router(runtime.app_state().clone());
    // Both entries are pending. A startup job must not revive a deleted provider.
    let body = ok(
        &router,
        Method::DELETE,
        "/v2/providers/retired",
        Value::Null,
    )
    .await;
    assert_eq!(body["removed"], true);
    let mut notices = runtime.app_state().subscribe_catalog_updates();
    assert!(endpoint.seen.lock().unwrap().model_list_auth.is_empty());

    // The live permissions snapshot stays usable during a malformed disk edit.
    std::fs::write(files.config.with_file_name("permissions.toml"), "bad = [").unwrap();
    runtime.spawn_provider_catalog_refresh(|error| panic!("deferred discovery: {error:#}"));
    let notice = tokio::time::timeout(Duration::from_secs(10), notices.recv())
        .await
        .expect("catalog notice deadline")
        .unwrap();
    assert_eq!(notice["type"], "catalog.updated");
    assert!(notice["properties"].get("projectId").is_none());
    assert!(notice["properties"]["generation"].as_u64().is_some());
    assert_eq!(notice["properties"]["bundlesChanged"], json!(false));
    let body = ok(&router, Method::GET, "/v2/providers/gw", Value::Null).await;
    assert!(model(&body, "alpha").is_some(), "{body}");
    let (status, body) = send(&router, Method::GET, "/v2/providers/retired", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(endpoint.seen.lock().unwrap().model_list_auth.len(), 1);
    assert!(matches!(
        notices.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    runtime
        .drain(hya_backend::server::ShutdownReason::Stop, || {})
        .await;
    runtime.finish_shutdown().await.unwrap();
}

async fn seed_cache(provider: &str, rows: Vec<hya_backend::app::model_cache::CachedModel>) {
    use hya_backend::app::model_cache::{CatalogScope, store_provider_or_warn};

    let scope = CatalogScope::new("openai", "http://127.0.0.1:9/v1", &Default::default(), None);
    store_provider_or_warn(provider, &scope, &rows).await;
}

fn cached_row(id: &str) -> hya_backend::app::model_cache::CachedModel {
    hya_backend::app::model_cache::CachedModel {
        id: id.to_string(),
        tools: Some(true),
        fetched_at_ms: 1,
        ..hya_backend::app::model_cache::CachedModel::default()
    }
}

fn age_cache(env: &Env, provider: &str, hours: u64) {
    let path = env
        .cache_home
        .join(format!("hya/models-discovered/{provider}.json"));
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(hours * 3600))
        .unwrap();
}

/// An endpoint that answers `/models` only when the test lets it.
#[derive(Clone)]
struct Gate {
    asked: Arc<tokio::sync::Semaphore>,
    answer: Arc<tokio::sync::Semaphore>,
    reply: Arc<StdMutex<(StatusCode, Value)>>,
}

impl Gate {
    async fn serve() -> (String, Self) {
        let gate = Self {
            asked: Arc::new(tokio::sync::Semaphore::new(0)),
            answer: Arc::new(tokio::sync::Semaphore::new(0)),
            reply: Arc::new(StdMutex::new((StatusCode::OK, Value::Null))),
        };
        gate.set(StatusCode::OK, "new");
        let state = gate.clone();
        let app = axum::Router::new().route(
            "/v1/models",
            get(move || {
                let gate = state.clone();
                async move {
                    let (status, body) = gate.reply.lock().unwrap().clone();
                    gate.asked.add_permits(1);
                    gate.answer.acquire().await.unwrap().forget();
                    (status, axum::Json(body))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}/v1"), gate)
    }

    fn set(&self, status: StatusCode, id: &str) {
        *self.reply.lock().unwrap() = (status, json!({"data": [{"id": id}]}));
    }

    async fn wait_asked(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.asked.acquire())
            .await
            .expect("the endpoint was not asked")
            .unwrap()
            .forget();
    }
}

async fn seed_old_list(env: &Env, base_url: &str, providers: &[&str]) {
    use hya_backend::app::model_cache::{CatalogScope, store_provider_or_warn};

    let scope = CatalogScope::new("openai", base_url, &Default::default(), None);
    for provider in providers {
        store_provider_or_warn(provider, &scope, &[cached_row("old")]).await;
        age_cache(env, provider, 25);
    }
}

fn gateway_config(base_url: &str, providers: &[&str]) -> String {
    let mut config = "schema_version = 3\n\n".to_owned();
    for provider in providers {
        config.push_str(&format!(
            "[providers.{provider}]\nkind = \"openai\"\nbase_url = \"{base_url}\"\nmodels = [\"pinned\"]\n\n"
        ));
    }
    config
}

#[tokio::test]
async fn expired_list_is_renewed_without_blocking_catalog_requests() {
    crate::common::isolate!(
        expired_list_is_renewed_without_blocking_catalog_requests,
        Some("app_provider_control_expired_list")
    );
    let _lock = env_lock().await;
    let (base_url, gate) = Gate::serve().await;
    let ids = ["gw", "edited", "retired"];
    let files = env("expired-list", Some(&gateway_config(&base_url, &ids)));
    seed_old_list(&files, &base_url, &ids).await;
    let config = hya_backend::app::resolve_runtime(None, hya_backend::app::RuntimeFlags::default())
        .await
        .unwrap();
    let store = SessionStore::connect_memory().await.unwrap();
    let mut runtime = hya_backend::app::ServerEngine::build(store, config)
        .await
        .unwrap()
        .assemble(|state| state)
        .unwrap();
    let router = hya_backend::server::router(runtime.app_state().clone());
    let mut notices = runtime.app_state().subscribe_catalog_updates();
    runtime.spawn_provider_catalog_refresh(|error| panic!("renewal: {error:#}"));
    for _ in ids {
        gate.wait_asked().await;
    }

    // All requests hang. Listing, deleting and editing must not wait for them.
    tokio::time::timeout(Duration::from_secs(10), async {
        let body = ok(&router, Method::GET, "/v2/providers/gw", Value::Null).await;
        assert!(model(&body, "old").is_some(), "{body}");
        let body = ok(&router, Method::GET, "/v2/models", Value::Null).await;
        assert!(body.to_string().contains("gw/old"), "{body}");
        ok(&router, Method::GET, "/v2/providers", Value::Null).await;
        ok(
            &router,
            Method::DELETE,
            "/v2/providers/retired",
            Value::Null,
        )
        .await;
        // Nothing listens on port 9, so this edit finishes on its own.
        ok(
            &router,
            Method::PUT,
            "/v2/providers/edited",
            json!({"kind": "openai", "baseUrl": "http://127.0.0.1:9/v1"}),
        )
        .await;
    })
    .await
    .expect("a catalog request waited for the endpoint");

    while notices.try_recv().is_ok() {}
    gate.answer.add_permits(ids.len());
    tokio::time::timeout(Duration::from_secs(10), notices.recv())
        .await
        .expect("catalog notice deadline")
        .unwrap();
    let body = ok(&router, Method::GET, "/v2/providers/gw", Value::Null).await;
    assert!(model(&body, "new").is_some(), "{body}");
    assert!(model(&body, "pinned").is_some(), "{body}");
    assert!(model(&body, "old").is_none(), "{body}");
    // The old endpoint's answer must not reach a provider that moved away.
    let body = ok(&router, Method::GET, "/v2/providers/edited", Value::Null).await;
    assert!(model(&body, "new").is_none(), "{body}");
    let (status, _) = send(&router, Method::GET, "/v2/providers/retired", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    runtime
        .drain(hya_backend::server::ShutdownReason::Stop, || {})
        .await;
    runtime.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn background_answer_does_not_replace_a_newer_client_refresh() {
    crate::common::isolate!(
        background_answer_does_not_replace_a_newer_client_refresh,
        Some("app_provider_control_newer_refresh")
    );
    let _lock = env_lock().await;
    let (gw_url, gw) = Gate::serve().await;
    let (slow_url, slow) = Gate::serve().await;
    let config = format!(
        "{}[providers.slow]\nkind = \"openai\"\nbase_url = \"{slow_url}\"\nmodels = [\"pinned\"]\n",
        gateway_config(&gw_url, &["gw"])
    );
    let files = env("newer-refresh", Some(&config));
    seed_old_list(&files, &gw_url, &["gw"]).await;
    seed_old_list(&files, &slow_url, &["slow"]).await;
    let kinds = full_kinds();
    let loaded = hya_backend::app::config::resolve(
        hya_backend::app::config::parse().unwrap().unwrap(),
        &kinds,
    )
    .await
    .unwrap();
    let pending = loaded.pending_discovery;
    assert_eq!(pending.len(), 2);
    let (app, _, manager) = app_with_manager(loaded.router, kinds).await;
    // Queue a daemon reconcile behind the HTTP request. It must not queue a
    // write lock ahead of unrelated mutations, even while the HTTP gate is shut.
    let mut queued = manager.catalog_refresher(
        pending
            .iter()
            .filter(|p| p.provider_id == "gw")
            .cloned()
            .collect(),
    );
    let held = tokio::spawn(async move { queued.refresh_due().await.unwrap() });
    gw.wait_asked().await;
    {
        let mut reload = Box::pin(manager.reload_catalog());
        assert!(futures::poll!(&mut reload).is_pending());
        tokio::time::timeout(
            Duration::from_secs(2),
            manager.set_model("slow", "local", &Default::default()),
        )
        .await
        .expect("waiting daemon blocked edit")
        .unwrap();
    }
    gw.answer.add_permits(1);
    assert!(held.await.unwrap());

    // Client starts first but publishes while a background response is pending.
    // Another independent refresher consumes expired() notifications in between.
    gw.set(StatusCode::OK, "client-published");
    let client = manager.clone();
    let edit = tokio::spawn(async move { client.refresh_provider("gw").await.unwrap() });
    gw.wait_asked().await;
    gw.set(StatusCode::OK, "background");
    let mut lagging = manager.catalog_refresher(pending.clone());
    let lag = tokio::spawn(async move { lagging.refresh_due().await.unwrap() });
    gw.wait_asked().await;
    gw.answer.add_permits(2);
    slow.wait_asked().await;
    edit.await.unwrap();
    // No expired entries for this third refresher; it only observes timestamps.
    age_cache(&files, "slow", 0);
    let mut observer = manager.catalog_refresher(Vec::new());
    assert!(!observer.refresh_due().await.unwrap());
    slow.answer.add_permits(1);
    assert!(lag.await.unwrap());
    let body = ok(&app, Method::GET, "/v2/providers/gw", Value::Null).await;
    assert!(
        model(&body, "client-published").is_some(),
        "publication lost: {body}"
    );

    // Leave a full-file reload pending for an unrelated provider edit.
    manager
        .set_model("slow", "extra", &Default::default())
        .await
        .unwrap();
    let mut older = manager.catalog_refresher(pending.clone());
    let mut newer = manager.catalog_refresher(
        pending
            .iter()
            .filter(|p| p.provider_id == "gw")
            .cloned()
            .collect(),
    );
    let first = tokio::spawn(async move { older.refresh_due().await.unwrap() });
    gw.wait_asked().await;
    gw.answer.add_permits(1);
    slow.wait_asked().await;
    gw.set(StatusCode::OK, "second");
    gw.answer.add_permits(1);
    assert!(newer.refresh_due().await.unwrap());
    gw.wait_asked().await;
    slow.answer.add_permits(1);
    assert!(first.await.unwrap());
    let body = ok(&app, Method::GET, "/v2/providers/gw", Value::Null).await;
    assert!(
        model(&body, "second").is_some(),
        "older refresher won: {body}"
    );
    let mut refresher = manager.catalog_refresher(pending);
    let renewal = tokio::spawn(async move { refresher.refresh_due().await.unwrap() });
    gw.wait_asked().await;
    slow.wait_asked().await;

    // The background job has the answer of `gw` but still waits for `slow`.
    gw.answer.add_permits(1);
    gw.set(StatusCode::OK, "newest");
    let refresh = ok(&app, Method::POST, "/v2/providers/gw/refresh", Value::Null);
    let release = async {
        gw.wait_asked().await;
        // A catalog read must not invalidate the in-flight client refresh.
        ok(&app, Method::GET, "/v2/providers", Value::Null).await;
        gw.answer.add_permits(1);
    };
    let (body, ()) = tokio::join!(refresh, release);
    assert!(model(&body["provider"], "newest").is_some(), "{body}");
    let cache = files.cache_home.join("hya/models-discovered/gw.json");
    let cached: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    assert_eq!(cached["models"][0]["id"], "newest");
    slow.answer.add_permits(1);
    assert!(renewal.await.unwrap());

    let body = ok(&app, Method::GET, "/v2/providers/gw", Value::Null).await;
    assert!(model(&body, "newest").is_some(), "{body}");
    let body = ok(&app, Method::GET, "/v2/providers/slow", Value::Null).await;
    assert!(model(&body, "new").is_some(), "{body}");

    // A direct CLI edit bypasses the manager's revision counter. A response
    // captured for the old endpoint must not replace the current provider.
    let path = files.config.with_file_name("models.toml");
    let original = std::fs::read_to_string(&path).unwrap();
    let external_edit = async {
        gw.wait_asked().await;
        std::fs::write(&path, original.replace(&gw_url, &slow_url)).unwrap();
        gw.answer.add_permits(1);
    };
    let (result, ()) = tokio::join!(manager.refresh_provider("gw"), external_edit);
    assert!(result.is_err(), "external endpoint change was missed");
    std::fs::write(&path, original).unwrap();

    // A daemon file reload during an upsert must not lose its discovery.
    gw.set(StatusCode::OK, "upserted");
    let upsert = manager.upsert_provider("gw", "openai", &gw_url, None, None);
    let reconcile = async {
        gw.wait_asked().await;
        let reload = manager.reload_catalog();
        tokio::pin!(reload);
        tokio::select! {
            result = &mut reload => {
                result.unwrap();
                gw.answer.add_permits(1);
            }
            () = tokio::time::sleep(Duration::from_millis(100)) => {
                gw.answer.add_permits(1);
                reload.await.unwrap();
            }
        }
    };
    let (result, ()) = tokio::join!(upsert, reconcile);
    result.unwrap();
    let body = ok(&app, Method::GET, "/v2/providers/gw", Value::Null).await;
    assert!(
        model(&body, "upserted").is_some(),
        "reload lost upsert: {body}"
    );

    // A client refresh that completes after removal must not recreate the cache.
    assert!(cache.is_file());
    let remove = async {
        gw.wait_asked().await;
        assert!(manager.remove_provider("gw").await.unwrap().0);
        assert!(!cache.exists());
        gw.answer.add_permits(1);
    };
    let (result, ()) = tokio::join!(manager.refresh_provider("gw"), remove);
    assert!(result.is_err(), "discarded refresh reported success");
    assert!(!cache.exists());
}

#[tokio::test]
async fn running_server_renews_lists_by_the_age_of_its_own_copy() {
    crate::common::isolate!(
        running_server_renews_lists_by_the_age_of_its_own_copy,
        Some("app_provider_control_running_renewal")
    );
    let _lock = env_lock().await;
    let (base_url, gate) = Gate::serve().await;
    gate.answer.add_permits(100);
    let files = env("running-renewal", Some(&gateway_config(&base_url, &["gw"])));
    seed_old_list(&files, &base_url, &["gw"]).await;
    let kinds = full_kinds();
    let loaded = hya_backend::app::config::resolve(
        hya_backend::app::config::parse().unwrap().unwrap(),
        &kinds,
    )
    .await
    .unwrap();
    let (app, state, manager) = app_with_manager(loaded.router, kinds).await;
    let mut refresher = manager.catalog_refresher(Vec::new());

    // Servers of other profiles share the file. One renews it, another
    // deletes it. This server still holds the old list.
    age_cache(&files, "gw", 0);
    std::fs::remove_file(files.cache_home.join("hya/models-discovered/gw.json")).unwrap();
    // The credential is briefly unreadable.
    let models = files.config.with_file_name("models.toml");
    let config = std::fs::read_to_string(&models).unwrap();
    let broken = config.replace("models = ", "api_key = \"{file:/missing-key}\"\nmodels = ");
    std::fs::write(&models, broken).unwrap();
    assert!(!refresher.refresh_due().await.unwrap());
    let snapshot = state.engine.provider_snapshot();
    assert!(
        snapshot
            .catalog()
            .models()
            .iter()
            .any(|m| m.model_id == "old")
    );
    std::fs::write(&models, config).unwrap();
    // A failed or refused request keeps the list, and the provider stays due.
    for status in [StatusCode::INTERNAL_SERVER_ERROR, StatusCode::UNAUTHORIZED] {
        gate.set(status, "unused");
        assert!(!refresher.refresh_due().await.unwrap());
        gate.wait_asked().await;
        let snapshot = state.engine.provider_snapshot();
        assert!(
            snapshot
                .catalog()
                .models()
                .iter()
                .any(|m| m.model_id == "old"),
            "{status}"
        );
    }
    gate.set(StatusCode::OK, "new");
    assert!(refresher.refresh_due().await.unwrap());
    gate.wait_asked().await;
    let body = ok(&app, Method::GET, "/v2/providers/gw", Value::Null).await;
    assert!(model(&body, "new").is_some(), "{body}");

    // Fresh now: no request until the list expires again.
    assert!(!refresher.refresh_due().await.unwrap());
    assert_eq!(gate.asked.available_permits(), 0);
}

#[tokio::test]
async fn offline_account_switch_uses_the_active_accounts_catalog() {
    crate::common::isolate!(
        offline_account_switch_uses_the_active_accounts_catalog,
        Some("app_provider_control_offline_account_switch")
    );
    use hya_backend::app::{auth, config};

    let _lock = env_lock().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let endpoint = axum::Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            let id = match bearer(&headers).as_deref() {
                Some("Bearer key-a") => "a-only",
                Some("Bearer key-b") => "b-only",
                auth => panic!("unexpected discovery authorization: {auth:?}"),
            };
            axum::Json(json!({"data": [{"id": id}]}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let env = env(
        "cache-offline-switch",
        Some(&format!(
            "schema_version = 3\n[providers.gateway]\nkind = \"openai\"\nbase_url = \"http://{address}/v1\"\nmodels = [\"shared\"]\nheaders = {{ X-Tenant = 'work' }}\n"
        )),
    );
    let store = auth::JsonFileCredentialStore::new(env.auth.join("auth.json"));
    for (label, token) in [("work", "key-a"), ("personal", "key-b")] {
        store
            .save_account(
                "gateway",
                &auth::AuthCredential::Api {
                    token: token.into(),
                },
                auth::SaveAccountOptions {
                    label: Some(label.into()),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    store.activate_by_ref("gateway", "work").unwrap();
    let kinds = full_kinds();
    let refresh = |router, id| {
        let kinds = Arc::clone(&kinds);
        async move {
            let (app, _) = app_with_kinds(router, kinds).await;
            let body = ok(
                &app,
                Method::POST,
                "/v2/providers/gateway/refresh",
                Value::Null,
            )
            .await;
            assert!(model(&body["provider"], id).is_some(), "{body}");
        }
    };
    let (offline, _) = hya_backend::app::offline_router(None);
    refresh(offline, "a-only").await;
    let startup = || config::resolve(config::parse().unwrap().unwrap(), &kinds);
    let has_model = |loaded: &config::ResolvedConfig, id| {
        loaded.catalog.models().iter().any(|m| m.model_id == id)
    };
    let a = startup().await.unwrap();
    assert!(has_model(&a, "a-only"));
    assert!(a.pending_discovery.is_empty());

    store.activate_by_ref("gateway", "personal").unwrap();
    let b = startup().await.unwrap();
    assert!(has_model(&b, "shared"));
    assert!(
        !has_model(&b, "a-only"),
        "startup reused the previous account's catalog"
    );
    assert_eq!(b.pending_discovery.len(), 1);

    refresh(b.router, "b-only").await;
    assert!(has_model(&startup().await.unwrap(), "b-only"));
    store.activate_by_ref("gateway", "work").unwrap();
    let a = startup().await.unwrap();
    assert!(!has_model(&a, "b-only"));
    assert_eq!(a.pending_discovery.len(), 1);

    refresh(a.router, "a-only").await;
    server.abort();
    let _ = server.await;
    let before = startup().await.unwrap();
    assert!(has_model(&before, "a-only"));
    assert!(before.pending_discovery.is_empty());

    let path = env.config.with_file_name("models.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, config.replace("X-Tenant", "x-tenant")).unwrap();
    let after = startup().await.unwrap();
    assert!(
        has_model(&after, "a-only") && after.pending_discovery.is_empty(),
        "after changing only header case: a-only={}, pending={}",
        has_model(&after, "a-only"),
        after.pending_discovery.len()
    );
}

#[tokio::test]
async fn model_cache_restores_metadata_merges_pinned_and_queues_miss() {
    crate::common::isolate!(
        model_cache_restores_metadata_merges_pinned_and_queues_miss,
        Some("app_provider_control_model_cache")
    );
    use hya_backend::provider::ModelCatalogSource as S;

    let _lock = env_lock().await;

    // Warm cache hit restores rich metadata without waiting on unreachable discovery.
    let env_hit = env(
        "cache-rich",
        Some(
            "schema_version = 3\ndefault_model = \"gateway/rich-model\"\n\n[providers.gateway]\nkind = \"openai\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = []\n",
        ),
    );
    seed_cache(
        "gateway",
        vec![
            hya_backend::app::model_cache::CachedModel {
                display_name: Some("Rich Model".into()),
                context_limit: 128_000,
                output_limit: 16_384,
                reasoning_default: Some("medium".into()),
                reasoning_variants: vec![
                    "none".into(),
                    "low".into(),
                    "medium".into(),
                    "high".into(),
                ],
                ..cached_row("rich-model")
            },
            // A row listing only `none` marks a model without reasoning levels.
            hya_backend::app::model_cache::CachedModel {
                reasoning_variants: vec!["none".into()],
                ..cached_row("plain-model")
            },
            cached_row("other-model"),
        ],
    )
    .await;
    let started = Instant::now();
    let kinds = full_kinds();
    let loaded = hya_backend::app::config::resolve(
        hya_backend::app::config::parse().unwrap().unwrap(),
        &kinds,
    )
    .await
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    let rich = loaded
        .catalog
        .models()
        .iter()
        .find(|m| m.model_id == "rich-model")
        .unwrap();
    assert_eq!(rich.capabilities.max_context, 128_000);
    assert_eq!(rich.capabilities.max_output, 16_384);
    assert_eq!(rich.display_name.as_deref(), Some("Rich Model"));
    assert_eq!(rich.source, S::Discovered);
    assert_eq!(
        rich.reasoning_variants,
        vec!["none", "low", "medium", "high"]
    );
    assert_eq!(rich.reasoning_default, None);
    let plain = loaded
        .catalog
        .models()
        .iter()
        .find(|m| m.model_id == "plain-model")
        .unwrap();
    assert_eq!(plain.reasoning, Some(false));
    assert!(plain.reasoning_variants.is_empty());
    assert_eq!(loaded.pending_discovery.len(), 1);
    assert!(
        env_hit
            .cache_home
            .join("hya/models-discovered/gateway.json")
            .is_file()
    );
    drop(env_hit);

    // Pinned provider merges cached rows with config entries (config fields win, no refresh).
    let _env_merge = env(
        "cache-merge",
        Some(
            "schema_version = 3\ndefault_model = \"gateway/shared\"\n\n[providers.gateway]\nkind = \"openai\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [{ id = \"shared\", name = \"Shared (config)\", limit = { output = 2048 } }, { id = \"declared\", reasoning = true }, \"pinned\"]\n",
        ),
    );
    seed_cache(
        "gateway",
        vec![
            hya_backend::app::model_cache::CachedModel {
                display_name: Some("Shared (remote)".into()),
                context_limit: 64_000,
                output_limit: 8_192,
                ..cached_row("shared")
            },
            hya_backend::app::model_cache::CachedModel {
                reasoning_variants: vec!["none".into()],
                ..cached_row("declared")
            },
            cached_row("remote"),
        ],
    )
    .await;
    let kinds = full_kinds();
    let loaded = hya_backend::app::config::resolve(
        hya_backend::app::config::parse().unwrap().unwrap(),
        &kinds,
    )
    .await
    .unwrap();
    let find = |id: &str| {
        loaded
            .catalog
            .models()
            .iter()
            .find(|m| m.model_id == id)
            .unwrap()
            .clone()
    };
    let shared = find("shared");
    assert_eq!(shared.source, S::Overridden);
    assert_eq!(shared.display_name.as_deref(), Some("Shared (config)"));
    assert_eq!(shared.capabilities.max_context, 64_000);
    assert_eq!(shared.capabilities.max_output, 2_048);
    // A row without levels does not overrule a model declared to reason.
    let declared = find("declared");
    assert_eq!(declared.reasoning, Some(true));
    assert!(
        declared.reasoning_variants.contains(&"high".to_owned()),
        "{:?}",
        declared.reasoning_variants
    );
    assert_eq!(find("remote").source, S::Discovered);
    assert_eq!(find("pinned").source, S::Configured);
    assert!(loaded.pending_discovery.is_empty());

    // Once the cached list expires, it is still served at once but queued for
    // renewal, also when the config pins models.
    age_cache(&_env_merge, "gateway", 25);
    let loaded = hya_backend::app::config::resolve(
        hya_backend::app::config::parse().unwrap().unwrap(),
        &kinds,
    )
    .await
    .unwrap();
    assert!(
        loaded
            .catalog
            .models()
            .iter()
            .any(|m| m.model_id == "remote")
    );
    assert_eq!(loaded.pending_discovery.len(), 1);
    assert!(loaded.pending_discovery[0].expired);
    drop(_env_merge);

    // Pinned provider without cached rows starts immediately and queues discovery.
    let _env_miss = env(
        "cache-pinned-miss",
        Some(
            "schema_version = 3\ndefault_model = \"gateway/pinned\"\n\n[providers.gateway]\nkind = \"openai\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"pinned\"]\n",
        ),
    );
    let started = Instant::now();
    let kinds = full_kinds();
    let loaded = hya_backend::app::config::resolve(
        hya_backend::app::config::parse().unwrap().unwrap(),
        &kinds,
    )
    .await
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(loaded.pending_discovery.len(), 1);
    assert_eq!(loaded.catalog.default_model().as_str(), "gateway/pinned");
}

#[tokio::test]
async fn listing_models_reloads_standalone_declarations_and_removals() {
    crate::common::isolate!(
        listing_models_reloads_standalone_declarations_and_removals,
        Some("app_provider_control_listing_models")
    );
    let _lock = env_lock().await;
    let env = env("live-reload", None);
    let (offline, _) = hya_backend::app::offline_router(None);
    let (app, state) = app(offline).await;
    let path = env.config.with_file_name("models.toml");
    std::fs::write(
        &path,
        r#"
schema_version = 1
[providers.anthropic]
api_key = "test"
"#,
    )
    .unwrap();

    let body = ok(&app, Method::GET, "/v2/models", Value::Null).await;
    let row = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "anthropic/claude-sonnet-4-6")
        .unwrap();
    assert_eq!(row["contextLimit"], "1000000");
    assert_eq!(row["outputLimit"], "128000");
    assert_eq!(row["imageInput"], true);
    assert_eq!(row["reasoning"], true);
    let snapshot = state.engine.provider_snapshot();
    let model = hya_native_v3_wire::domain::ModelRef::new("anthropic/claude-sonnet-4-6");
    assert!(snapshot.router().resolve(&model).is_some());

    std::fs::remove_file(path).unwrap();
    let body = ok(&app, Method::GET, "/v2/models", Value::Null).await;
    assert_eq!(body["models"][0]["id"], "hya/offline");
    assert!(
        state
            .engine
            .provider_snapshot()
            .router()
            .resolve(&model)
            .is_none()
    );
}

#[tokio::test]
async fn provider_types_list_presets_protocols_and_sign_ins_and_providers_can_be_removed() {
    crate::common::isolate!(
        provider_types_list_presets_protocols_and_sign_ins_and_providers_can_be_removed,
        Some("app_provider_control_types_and_remove")
    );
    let _lock = env_lock().await;
    let env = env("types", None);
    let mut kinds = hya_backend::app::provider_kinds::ProviderKinds::core();
    kinds.register(
        "test/bundle",
        hya_backend::provider::ProviderKindEntry {
            protocol: crate::provider_test_support::stub_protocol("acme-wire"),
            auth_flow: Some(Arc::new(NoLoginFlow)),
        },
    );
    let (offline, _) = hya_backend::app::offline_router(None);
    let (app, _) = app_with_kinds(offline, Arc::new(kinds)).await;

    let body = ok(&app, Method::GET, "/v2/auth/provider-types", Value::Null).await;
    let types = body["types"].as_array().unwrap();
    let ids: Vec<&str> = types.iter().filter_map(|t| t["id"].as_str()).collect();
    // Presets whose protocol is registered (`openai` is core), not those
    // that need a missing bundle (`anthropic`, `google`).
    assert!(
        ids.contains(&"preset:openrouter") && ids.contains(&"preset:ollama"),
        "{ids:?}"
    );
    assert!(
        !ids.contains(&"preset:anthropic") && !ids.contains(&"preset:google"),
        "{ids:?}"
    );
    assert!(
        ids.contains(&"protocol:openai") && ids.contains(&"protocol:acme-wire"),
        "{ids:?}"
    );
    let sign_in = types
        .iter()
        .find(|t| t["id"] == "sign-in:acme-oauth")
        .unwrap();
    assert_eq!(sign_in["auth"], "PROVIDER_TYPE_AUTH_SIGN_IN");
    assert_eq!(sign_in["oauthType"], "acme-oauth");
    assert_eq!(sign_in["suggestedProviderId"], "acme");
    // Types name the bundle that registered their protocol or flow.
    assert_eq!(sign_in["bundleId"], "test/bundle");
    let wire = types
        .iter()
        .find(|t| t["id"] == "protocol:acme-wire")
        .unwrap();
    assert_eq!(wire["bundleId"], "test/bundle");
    let core = types.iter().find(|t| t["id"] == "protocol:openai").unwrap();
    assert_eq!(core.get("bundleId"), None, "{core}");
    assert_eq!(sign_in["fields"][0]["key"], "provider_id");
    let ollama = types.iter().find(|t| t["id"] == "preset:ollama").unwrap();
    assert_eq!(ollama["auth"], "PROVIDER_TYPE_AUTH_NONE");
    assert!(
        !ollama["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["key"] == "api_key"),
        "a local server asks for no key: {ollama}"
    );

    // Every "Add provider" form ends with the optional proxy field.
    for t in types {
        let last = t["fields"].as_array().unwrap().last().unwrap();
        assert_eq!(last["key"], "proxy", "{t}");
        assert_eq!(last["kind"], "FORM_FIELD_KIND_URL", "{t}");
        assert_eq!(last["label"], "HTTP proxy", "{t}");
        assert_ne!(last["required"], true, "{t}");
    }

    // Unknown sign-ins are refused before anything runs.
    let (status, body) = send(
        &app,
        Method::POST,
        "/v2/auth/logins",
        json!({"providerId": "acme", "oauthType": "missing"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, _) = send(&app, Method::GET, "/v2/auth/logins/nope", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    for id in ["logins", "provider-types"] {
        let path = format!("/v2/auth/{id}");
        let _body = ok(&app, Method::PUT, &path, json!({"apiKey":"fixture"})).await;
        assert_eq!(
            hya_backend::app::auth::load_token_in(&env.auth, id)
                .unwrap()
                .as_deref(),
            Some("fixture")
        );
        let _body = ok(&app, Method::DELETE, &path, Value::Null).await;
        assert!(
            hya_backend::app::auth::load_token_in(&env.auth, id)
                .unwrap()
                .is_none()
        );
    }

    // Add a provider with a key, then remove it with the key.
    let _body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw",
        json!({"kind": "openai", "baseUrl": "http://127.0.0.1:9/v1", "apiKey": "sk-test"}),
    )
    .await;
    assert!(
        std::fs::read_to_string(env.config.with_file_name("models.toml"))
            .unwrap()
            .contains("[providers.gw]")
    );
    let body = ok(&app, Method::DELETE, "/v2/providers/gw", Value::Null).await;
    assert_eq!(body["removed"], true);
    assert!(
        !std::fs::read_to_string(env.config.with_file_name("models.toml"))
            .unwrap()
            .contains("[providers.gw]")
    );
    assert_eq!(
        hya_backend::app::auth::load_token_in(&env.auth, "gw").unwrap(),
        None
    );
    let (_, body) = send(&app, Method::GET, "/v2/providers", Value::Null).await;
    assert!(
        !body["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "gw"),
        "{body}"
    );
}

#[tokio::test]
async fn upsert_proxy_routes_discovery_shows_redacted_and_is_removable() {
    crate::common::isolate!(
        upsert_proxy_routes_discovery_shows_redacted_and_is_removable,
        Some("app_provider_control_proxy")
    );
    let _lock = env_lock().await;
    let env = env("proxy", None);
    // The fake provider stands in for the proxy: it answers `GET /v1/models`
    // whatever host the absolute-form request line names, and `.invalid`
    // never resolves, so discovery can only succeed through the proxy.
    let (base_url, fake) = fake_provider().await;
    let host = base_url
        .trim_start_matches("http://")
        .trim_end_matches("/v1");
    let proxy = format!("http://user:s3cret@{host}");
    let models_toml = env.config.with_file_name("models.toml");
    let (offline, _) = hya_backend::app::offline_router(None);
    let (app, _) = app(offline).await;
    let url = "http://upstream.invalid:9/v1";

    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw",
        json!({"kind": "openai", "baseUrl": url, "proxy": proxy}),
    )
    .await;
    assert_eq!(body["discovery"]["ok"], true, "{body}");
    assert_eq!(body["discovery"]["modelCount"], 2);
    assert_eq!(fake.seen.lock().unwrap().model_list_auth.len(), 1);
    let shown = body["provider"]["summary"]["proxy"].as_str().unwrap();
    assert!(
        shown.contains("***") && !shown.contains("s3cret"),
        "{shown}"
    );
    assert!(
        std::fs::read_to_string(&models_toml)
            .unwrap()
            .contains(&format!("proxy = \"{proxy}\""))
    );

    // Absent keeps it.
    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw",
        json!({"kind": "openai", "baseUrl": url}),
    )
    .await;
    assert_eq!(body["discovery"]["ok"], true, "{body}");
    assert!(
        std::fs::read_to_string(&models_toml)
            .unwrap()
            .contains("proxy =")
    );

    // Anything but http(s) is refused and leaves the entry alone.
    let (status, body) = send(
        &app,
        Method::PUT,
        "/v2/providers/gw",
        json!({"kind": "openai", "baseUrl": url, "proxy": "socks5://127.0.0.1:1080"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "invalid_argument");
    assert!(
        std::fs::read_to_string(&models_toml)
            .unwrap()
            .contains("proxy =")
    );

    // Empty removes it, and the unreachable host is then unreachable.
    let body = ok(
        &app,
        Method::PUT,
        "/v2/providers/gw",
        json!({"kind": "openai", "baseUrl": url, "proxy": ""}),
    )
    .await;
    assert_eq!(body["discovery"]["result"], "unavailable", "{body}");
    assert_eq!(body["provider"]["summary"]["proxy"], Value::Null);
    assert!(
        !std::fs::read_to_string(&models_toml)
            .unwrap()
            .contains("proxy")
    );
}

#[tokio::test]
async fn a_session_waits_for_startup_discovery_only_if_its_model_is_unknown() {
    crate::common::isolate!(
        a_session_waits_for_startup_discovery_only_if_its_model_is_unknown,
        Some("app_provider_control_startup_models")
    );
    let _lock = env_lock().await;
    let (base_url, gate) = Gate::serve().await;
    let files = env("startup-models", Some(&gateway_config(&base_url, &["gw"])));
    let store = SessionStore::connect_memory().await.unwrap();
    let config = hya_backend::app::resolve_runtime(None, hya_backend::app::RuntimeFlags::default())
        .await
        .unwrap();
    let mut runtime = hya_backend::app::ServerEngine::build(store, config)
        .await
        .unwrap()
        .assemble(|state| state)
        .unwrap();
    let router = hya_backend::server::router(runtime.app_state().clone());
    let turn = |model: &'static str| {
        let (router, dir) = (router.clone(), files.config.parent().unwrap().to_owned());
        async move {
            let new = json!({"workdir": dir, "model": model});
            let session = ok(&router, Method::POST, "/v2/sessions", new).await;
            let id = session["session"]["id"].as_str().unwrap().to_owned();
            let prompt = json!({"prompt": {"text": "hi"}});
            let turns = format!("/v2/sessions/{id}/turns");
            let created = ok(&router, Method::POST, &turns, prompt).await;
            let turn = created["turn"]["id"].as_str().unwrap();
            let wait = format!("{turns}/{turn}/wait?timeoutMs=20000");
            ok(&router, Method::POST, &wait, Value::Null).await
        }
    };
    let unknown = "unknown provider for model";

    runtime.spawn_provider_catalog_refresh(|error| panic!("startup discovery: {error:#}"));
    gate.wait_asked().await;
    // A configured model is known, so nothing waits for the list.
    let known = tokio::time::timeout(Duration::from_secs(4), turn("gw/pinned"));
    let known = known.await.expect("a known model waited").to_string();
    assert!(!known.contains(unknown), "{known}");

    let waiting = tokio::spawn(turn("gw/new"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    gate.answer.add_permits(1);
    // The endpoint serves no completions. What matters is that the request got that far.
    let found = waiting.await.unwrap().to_string();
    assert!(!found.contains(unknown), "{found}");

    // Nothing is being discovered any more: an unknown model fails at once.
    let began = Instant::now();
    let missing = turn("gw/missing").await.to_string();
    assert!(missing.contains(unknown), "{missing}");
    assert!(began.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn read_endpoints_do_not_stall_during_slow_refresh_pending_and_refresh_provider() {
    crate::common::isolate!(
        read_endpoints_do_not_stall_during_slow_refresh_pending_and_refresh_provider,
        Some("app_provider_control_wait_free_reads")
    );
    let _lock = env_lock().await;
    let hit = Arc::new(tokio::sync::Notify::new());
    let hit_srv = Arc::clone(&hit);
    let slow_app = axum::Router::new().route(
        "/v1/models",
        get(move || {
            let hit_srv = Arc::clone(&hit_srv);
            async move {
                hit_srv.notify_one();
                tokio::time::sleep(Duration::from_secs(2)).await;
                axum::Json(json!({
                    "data": [
                        {"id": "slow-discovered", "name": "Slow Discovered", "context_length": 32000}
                    ]
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, slow_app).await;
    });

    let _files = env(
        "wait-free-reads",
        Some(&format!(
            "schema_version = 3\n\n[providers.slow]\nkind = \"openai\"\nbase_url = \"http://{address}/v1\"\nmodels = [\"seeded\"]\n"
        )),
    );
    let store = SessionStore::connect_memory().await.unwrap();
    let config = hya_backend::app::resolve_runtime(None, hya_backend::app::RuntimeFlags::default())
        .await
        .unwrap();
    let mut runtime = hya_backend::app::ServerEngine::build(store, config)
        .await
        .unwrap()
        .assemble(|state| state)
        .unwrap();
    let router = hya_backend::server::router(runtime.app_state().clone());
    let mut notices = runtime.app_state().subscribe_catalog_updates();

    // Start 2-second startup discovery via refresh_pending.
    runtime.spawn_provider_catalog_refresh(|error| panic!("deferred discovery: {error:#}"));
    tokio::time::timeout(Duration::from_secs(5), hit.notified())
        .await
        .expect("slow mock server should receive discovery request");

    // Issue GET /v2/models and GET /v2/providers concurrently during active 2s discovery.
    let (models_res, providers_res) = tokio::join!(
        async {
            let start = Instant::now();
            let body = ok(&router, Method::GET, "/v2/models", Value::Null).await;
            (start.elapsed(), body)
        },
        async {
            let start = Instant::now();
            let body = ok(&router, Method::GET, "/v2/providers", Value::Null).await;
            (start.elapsed(), body)
        }
    );
    let (models_elapsed, models_body) = models_res;
    let (providers_elapsed, providers_body) = providers_res;
    assert!(
        models_elapsed < Duration::from_millis(50),
        "GET /v2/models stalled during refresh_pending: {models_elapsed:?}"
    );
    assert!(
        providers_elapsed < Duration::from_millis(50),
        "GET /v2/providers stalled during refresh_pending: {providers_elapsed:?}"
    );
    assert!(
        models_body["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "slow/seeded"),
        "expected current snapshot model slow/seeded: {models_body}"
    );
    assert!(
        providers_body["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "slow"),
        "expected current snapshot provider slow: {providers_body}"
    );

    // Wait for background discovery to finish and verify updated model is published.
    let notice = tokio::time::timeout(Duration::from_secs(10), notices.recv())
        .await
        .expect("catalog notice after refresh_pending")
        .unwrap();
    assert_eq!(notice["type"], "catalog.updated");
    let after_body = ok(&router, Method::GET, "/v2/models", Value::Null).await;
    assert!(
        after_body["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "slow/slow-discovered"),
        "expected discovered model after refresh_pending: {after_body}"
    );

    // Also verify concurrent reads do not stall during an explicit slow refresh_provider call.
    let router_for_refresh = router.clone();
    let refresh_task = tokio::spawn(async move {
        ok(
            &router_for_refresh,
            Method::POST,
            "/v2/providers/slow/refresh",
            Value::Null,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), hit.notified())
        .await
        .expect("slow mock server should receive refresh_provider request");

    let (models_res2, providers_res2) = tokio::join!(
        async {
            let start = Instant::now();
            let body = ok(&router, Method::GET, "/v2/models", Value::Null).await;
            (start.elapsed(), body)
        },
        async {
            let start = Instant::now();
            let body = ok(&router, Method::GET, "/v2/providers", Value::Null).await;
            (start.elapsed(), body)
        }
    );
    assert!(
        models_res2.0 < Duration::from_millis(50),
        "GET /v2/models stalled during refresh_provider: {:?}",
        models_res2.0
    );
    assert!(
        providers_res2.0 < Duration::from_millis(50),
        "GET /v2/providers stalled during refresh_provider: {:?}",
        providers_res2.0
    );
    let _ = refresh_task.await.unwrap();

    server.abort();
    runtime
        .drain(hya_backend::server::ShutdownReason::Stop, || {})
        .await;
    runtime.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_refresh_pending_does_not_overwrite_concurrent_mutation_or_removal() {
    crate::common::isolate!(
        stale_refresh_pending_does_not_overwrite_concurrent_mutation_or_removal,
        Some("app_provider_control_stale_discovery_race")
    );
    let _lock = env_lock().await;
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hit_notify = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let hits_srv = Arc::clone(&hits);
    let hit_notify_srv = Arc::clone(&hit_notify);
    let release_srv = Arc::clone(&release);

    let gated_app = axum::Router::new().route(
        "/v1/models",
        get(move || {
            let hits_srv = Arc::clone(&hits_srv);
            let hit_notify_srv = Arc::clone(&hit_notify_srv);
            let release_srv = Arc::clone(&release_srv);
            async move {
                let notified = release_srv.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                hit_notify_srv.notify_waiters();
                notified.await;
                axum::Json(json!({
                    "data": [
                        {"id": "stale-alpha", "name": "Stale Alpha"}
                    ]
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, gated_app).await;
    });

    let _files = env(
        "stale-discovery-race",
        Some(&format!(
            "schema_version = 3\n\n\
            [providers.keep]\nkind = \"openai\"\nbase_url = \"http://{address}/v1\"\nmodels = [\"seeded\"]\n\n\
            [providers.edited]\nkind = \"openai\"\nbase_url = \"http://{address}/v1\"\nmodels = [\"seeded\"]\n\n\
            [providers.victim]\nkind = \"openai\"\nbase_url = \"http://{address}/v1\"\nmodels = [\"seeded\"]\n"
        )),
    );
    let store = SessionStore::connect_memory().await.unwrap();
    let config = hya_backend::app::resolve_runtime(None, hya_backend::app::RuntimeFlags::default())
        .await
        .unwrap();
    let mut runtime = hya_backend::app::ServerEngine::build(store, config)
        .await
        .unwrap()
        .assemble(|state| state)
        .unwrap();
    let router = hya_backend::server::router(runtime.app_state().clone());

    runtime.spawn_provider_catalog_refresh(|error| panic!("deferred discovery: {error:#}"));

    // Wait until all 3 providers are actively awaiting the gated HTTP discovery.
    tokio::time::timeout(Duration::from_secs(5), async {
        while hits.load(std::sync::atomic::Ordering::SeqCst) < 3 {
            hit_notify.notified().await;
        }
    })
    .await
    .expect("all 3 pending providers should enter HTTP discovery");

    // Mutate `edited` and delete `victim` while `refresh_pending` is in flight.
    let edited_res = ok(
        &router,
        Method::PUT,
        "/v2/providers/edited/models",
        json!({"modelId": "edited-live"}),
    )
    .await;
    assert!(
        model(&edited_res["provider"], "edited-live").is_some(),
        "{edited_res}"
    );

    let deleted_res = ok(&router, Method::DELETE, "/v2/providers/victim", Value::Null).await;
    assert_eq!(deleted_res["removed"], true);

    // A GET after a partial edit must not discard the uncached startup answer for keep.
    ok(&router, Method::GET, "/v2/providers", Value::Null).await;
    // Subscribe right before releasing so we catch the refresh_pending publication notice.
    let mut notices = runtime.app_state().subscribe_catalog_updates();
    release.notify_waiters();

    let notice = tokio::time::timeout(Duration::from_secs(10), notices.recv())
        .await
        .expect("catalog notice after gated refresh_pending")
        .unwrap();
    assert_eq!(notice["type"], "catalog.updated");

    // Untouched provider `keep` received its fresh discovery.
    let keep_body = ok(&router, Method::GET, "/v2/providers/keep", Value::Null).await;
    assert!(model(&keep_body, "stale-alpha").is_some(), "{keep_body}");

    // Deleted provider `victim` was NOT revived by the stale discovery.
    let (status, victim_body) =
        send(&router, Method::GET, "/v2/providers/victim", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{victim_body}");

    // Mutated provider `edited` kept its newer model and was NOT overwritten by stale discovery.
    let edited_after = ok(&router, Method::GET, "/v2/providers/edited", Value::Null).await;
    assert!(
        model(&edited_after, "edited-live").is_some(),
        "newer model edit was lost: {edited_after}"
    );
    assert!(
        model(&edited_after, "stale-alpha").is_none(),
        "stale discovery overwrote newer mutation: {edited_after}"
    );
    // A later local rebuild reads the disk cache; it must not resurrect stale results.
    let rebuilt = ok(
        &router,
        Method::PUT,
        "/v2/providers/edited/models",
        json!({"modelId": "edited-again"}),
    )
    .await;
    assert!(
        model(&rebuilt["provider"], "stale-alpha").is_none(),
        "{rebuilt}"
    );

    server.abort();
    runtime
        .drain(hya_backend::server::ShutdownReason::Stop, || {})
        .await;
    runtime.finish_shutdown().await.unwrap();
}

/// Run one prompt turn and return the models the endpoint saw for it.
async fn turn_models(app: &axum::Router, fake: &Fake, session: &str, text: &str) -> Vec<Value> {
    fake.seen.lock().unwrap().chat_bodies.clear();
    let turns = format!("/v2/sessions/{session}/turns");
    let turn = ok(app, Method::POST, &turns, json!({"prompt": {"text": text}})).await;
    let turn = turn["turn"]["id"].as_str().unwrap();
    ok(
        app,
        Method::POST,
        &format!("{turns}/{turn}/wait"),
        json!({}),
    )
    .await;
    let seen = fake.seen.lock().unwrap();
    seen.chat_bodies
        .iter()
        .map(|body| body["model"].clone())
        .collect()
}

#[tokio::test]
async fn a_provider_added_at_run_time_serves_open_and_new_sessions() {
    crate::common::isolate!(
        a_provider_added_at_run_time_serves_open_and_new_sessions,
        Some("app_provider_control_open_session")
    );
    let _lock = env_lock().await;
    let env = env("open-session", None);
    let (base_url, fake) = fake_provider().await;
    let (offline, _) = hya_backend::app::offline_router(None);
    let (app, state) = app(offline).await;
    let engine = state.engine.clone();
    let new = json!({"workdir": env.root});
    let body = ok(&app, Method::POST, "/v2/sessions", new.clone()).await;
    assert_eq!(body["session"]["model"]["modelId"], "offline", "{body}");
    let open = body["session"]["id"].as_str().unwrap().to_string();
    assert!(turn_models(&app, &fake, &open, "hello").await.is_empty());

    ok(
        &app,
        Method::PUT,
        "/v2/providers/gw",
        json!({"kind": "openai", "baseUrl": base_url, "apiKey": "sk-first"}),
    )
    .await;

    // The open session answers with the picked model, without a reload.
    let uri = format!("/v2/sessions/{open}");
    ok(&app, Method::PATCH, &uri, json!({"model": "gw/alpha"})).await;
    let seen = turn_models(&app, &fake, &open, "again").await;
    assert!(seen.contains(&json!("alpha")), "{seen:?}");

    // The offline model stays if the user chose it at startup.
    let body = ok(&app, Method::POST, "/v2/sessions", new.clone()).await;
    assert_eq!(body["session"]["model"]["modelId"], "offline", "{body}");
    // Otherwise a session without a chosen model starts on a real one.
    engine.publish_config_update(hya_backend::engine::RuntimeConfigUpdate {
        default_model: Some(None),
        ..Default::default()
    });
    let body = ok(&app, Method::POST, "/v2/sessions", new).await;
    assert_eq!(body["session"]["model"]["modelId"], "alpha", "{body}");
}
