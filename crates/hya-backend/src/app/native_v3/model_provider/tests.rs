#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::BTreeMap,
    path::Path,
    sync::OnceLock,
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::Response,
    routing::{get, post},
};
use futures::StreamExt;
use hya_bundle::{BundleSource, PreparedCatalog, SourceFile};
use hya_native_v3_wire::domain::{
    FinishReason, Message, ModelRef, Part, PartId, Projection, Role, ToolCallId, ToolPartState,
};
use hya_provider::{
    MaxTokensField, OAuthCredential, OAuthError, OAuthHttpClient, OAuthLoginRequest,
    OpenAiChatProtocol, RetryConfig, RouteCredential,
    http::{HttpProvider, host_codec},
    oauth::OAuthHttpResponse,
};
use hya_tool::{
    Action, Mode, PermissionPlane, PermissionRules, PostWritePlane, Rule, ToolCtx, ToolError,
    rewrite::{RewriteCtx, SessionLog, Transcript},
};
use serde_json::{Value, json};

use super::*;
use crate::app::provider_kinds::ProviderKinds;
use futures::future::BoxFuture;

fn peer_library() -> Vec<u8> {
    let path = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|path| {
            path.join(format!(
                "examples/{}test_v3_provider_peer{}",
                std::env::consts::DLL_PREFIX,
                std::env::consts::DLL_SUFFIX
            ))
        })
        .find(|path| path.is_file())
        .expect("Cargo must build the test peer example");
    std::fs::read(path).unwrap()
}

fn prepare_peer(publisher: &str, version: &str) -> PreparedCatalog {
    let manifest = format!(
        r#"kind: Bundle
schema_version: 2
identity: {{ id: test/provider-peer, version: {version}, publisher: {publisher} }}
runtime:
  kind: native
  abi_version: 3
  required_interfaces:
    - {{ interface_id: 2, min_revision: 1 }}
    - {{ interface_id: 203, min_revision: 2 }}
  optional_interfaces:
    - {{ interface_id: 12, min_revision: 2 }}
  library: native/libprovider-peer.so
  capabilities: [providers, rewriters, tools, services]
"#
    );
    hya_bundle::prepare::prepare_package(BundleSource::new(
        "test-provider-peer",
        vec![
            SourceFile::new("bundle.yaml", manifest.into_bytes()),
            SourceFile::new("native/libprovider-peer.so", peer_library()),
        ],
    ))
    .unwrap()
}

fn catalog() -> &'static PreparedCatalog {
    static CATALOG: OnceLock<PreparedCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| prepare_peer("test", "1.0.0"))
}

fn bundle() -> &'static Bundle {
    &catalog().bundles()[0]
}

fn kinds() -> ProviderKinds {
    ProviderKinds::from_bundles(BTreeMap::from([(
        bundle().identity().id.clone(),
        Arc::new(crate::app::provider_kinds::BundleKinds::load(bundle(), false).unwrap()),
    )]))
    .unwrap()
}

/// An installed-bundle refresh wired to provider kinds, over a temporary registry.
struct ProviderReload {
    dir: tempfile::TempDir,
    _env: crate::app::test_env::EnvGuard,
    registry: crate::app::bundle_registry::BundleRegistry,
    runtime: Arc<crate::engine::RuntimeRegistry>,
    refresh: Arc<crate::app::ProjectScopeRefresh>,
    engine: Arc<crate::engine::SessionEngine>,
    providers: Arc<crate::app::ProviderManager>,
}

impl ProviderReload {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut env = crate::app::test_env::EnvGuard::with_home(dir.path(), dir.path());
        env.set("XDG_CACHE_HOME", dir.path());
        env.set("HYA_DISABLE_MODELS_FETCH", "1");
        let config = dir.path().join("config.toml");
        let models = dir.path().join("models.toml");
        env.set("HYA_CONFIG", &config);
        env.set("HYA_MODELS_CONFIG", &models);
        std::fs::write(&config, "schema_version = 3\n").unwrap();
        std::fs::write(
            models,
            r#"schema_version = 1
[providers.demo]
kind = "fixture-alias"
base_url = "https://example.invalid/v1"
api_key = "test-token"
models = ["fixture"]
"#,
        )
        .unwrap();

        let path = dir.path().join("registry.sqlite3");
        let registry = crate::app::bundle_registry::BundleRegistry::connect(path.to_str().unwrap())
            .await
            .unwrap();
        let runtime = Arc::new(crate::engine::RuntimeRegistry::new(
            hya_tool::ToolRegistry::default(),
            crate::app::runtime::builtin_agent_catalog().unwrap(),
        ));
        let store = hya_store::SessionStore::connect_memory().await.unwrap();
        let host = Arc::new(crate::app::host_runtime::AppHostRuntime::new(
            store.clone(),
            hya_native_v3_wire::domain::OwnerRunId::new(),
            config.clone(),
            Arc::new(hya_provider::ProviderRouter::new()),
            crate::engine::AgentSpec {
                name: "build".into(),
                model: ModelRef::new("demo/fixture"),
                workdir: dir.path().into(),
                system_prompt: String::new(),
                reasoning: None,
            },
            Arc::new(crate::engine::CategoryRegistry::default()),
        ));
        let refresh = Arc::new(
            crate::app::ProjectScopeRefresh::new(Arc::new(
                crate::app::InstalledBundleRefresh::new(path)
                    .with_config_file(config)
                    .with_host_runtime(host.clone()),
            ))
            .with_config_plugins(
                Arc::new(crate::app::runtime_reconcile::RuntimeReconciler::new(
                    runtime.clone(),
                )),
                false,
            )
            .unwrap(),
        );
        let engine = Arc::new(
            crate::engine::SessionEngine::new(
                store,
                Arc::new(hya_provider::ProviderRouter::new()),
                runtime.clone(),
                PermissionPlane::new(PermissionRules::default()).0,
                crate::engine::EventBus::default(),
            )
            .with_catalog_refresh(refresh.clone()),
        );
        host.attach_engine(&engine);
        let providers = Arc::new(crate::app::ProviderManager::new(
            engine.clone(),
            Arc::new(ProviderKinds::core()),
        ));
        refresh.installed().attach_providers(&providers);
        let harness = Self {
            dir,
            _env: env,
            registry,
            runtime,
            refresh,
            engine,
            providers,
        };
        harness.bind().await;
        assert!(!harness.oauth_available());
        assert!(!harness.resolves());
        harness
    }

    async fn install(&self, prepared: &PreparedCatalog, revision: u8) {
        use crate::app::bundle_registry::{BundleInstallCandidate, NamespaceInstallPolicy};
        self.registry
            .install(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                BundleInstallCandidate {
                    source_digest: [revision; 32],
                    prepared_digest: prepared.digest().to_owned(),
                    prepared_bytes: prepared.bytes().to_vec(),
                    installed_at: i64::from(revision),
                },
            )
            .await
            .unwrap();
    }

    async fn bind(&self) {
        self.engine
            .bind_scope_runtime(&crate::engine::CatalogScope::Global, self.dir.path())
            .await
            .unwrap();
    }

    async fn refresh_now(&self) -> crate::engine::BundleRefresh {
        self.engine
            .refresh_bundles(&crate::engine::CatalogScope::Global, self.dir.path())
            .await
            .unwrap()
    }

    fn router(&self) -> Arc<hya_provider::ProviderRouter> {
        self.engine.provider_router()
    }

    fn resolves(&self) -> bool {
        self.router()
            .resolve(&ModelRef::new("demo/fixture"))
            .is_some()
    }

    fn oauth_available(&self) -> bool {
        self.providers
            .list_protocols()
            .iter()
            .any(|protocol| protocol.kind == "fixture" && protocol.supports_oauth)
    }

    fn published(&self) -> Option<String> {
        self.runtime
            .base_catalog()
            .bundles()
            .bundles()
            .iter()
            .find(|entry| entry.identity().id == bundle().identity().id)
            .map(|entry| entry.digest().to_owned())
    }
}

/// This peer describes itself as 1.0.0, so Describe fails identity validation.
fn mismatched_peer() -> PreparedCatalog {
    prepare_peer("test", "2.0.0")
}

fn assert_handshake_failure(result: &crate::engine::BundleRefresh) {
    assert!(
        result.errors.iter().any(|error| matches!(
            error,
            crate::core::CoreError::BundleRefresh(errors) if errors.iter().any(|(id, error)| {
                id == &bundle().identity().id && error.contains("1.0.0") && error.contains("2.0.0")
            })
        )),
        "{:?}",
        result.errors
    );
}

#[tokio::test]
async fn provider_bundle_refresh_rebuilds_routes_with_unchanged_models_file() {
    let harness = ProviderReload::new().await;
    harness.install(catalog(), 1).await;
    harness.bind().await;
    let first = harness.router();
    assert!(harness.oauth_available());
    assert_eq!(
        first.reasoning_replay_policy(&ModelRef::new("demo/fixture")),
        ReasoningReplayPolicy::SignedCurrentTurn
    );
    assert!(!harness.providers.reload_catalog().await.unwrap());

    let native = harness
        .refresh
        .installed()
        .native_generation(&bundle().identity().id)
        .unwrap();
    let generation = &native.providers.as_ref().unwrap().generation;
    assert!(Arc::ptr_eq(&native.loaded, &generation.loaded));
    assert!(
        native
            .loaded
            .granted(hya_native_v3_wire::dispatch::host::bundle_storage::ID)
    );
    assert_eq!(native.services.len(), 1);

    let replacement = prepare_peer("test-alternate", "1.0.0");
    harness
        .registry
        .uninstall("test/provider-peer")
        .await
        .unwrap();
    harness.install(&replacement, 2).await;
    assert!(harness.refresh_now().await.errors.is_empty());
    assert_eq!(
        harness.published().as_deref(),
        Some(replacement.bundles()[0].digest())
    );
    assert!(!Arc::ptr_eq(&first, &harness.router()));
    assert!(harness.resolves());
    assert!(first.resolve(&ModelRef::new("demo/fixture")).is_some());

    harness
        .registry
        .set_bundle_enabled("test/provider-peer", false)
        .await
        .unwrap();
    harness.refresh_now().await;
    assert!(!harness.oauth_available());
    assert!(!harness.resolves());
    assert!(first.resolve(&ModelRef::new("demo/fixture")).is_some());

    harness
        .registry
        .set_bundle_enabled("test/provider-peer", true)
        .await
        .unwrap();
    harness.refresh_now().await;
    assert!(harness.oauth_available());
    assert!(harness.resolves());

    harness
        .registry
        .uninstall("test/provider-peer")
        .await
        .unwrap();
    harness.bind().await;
    assert!(!harness.oauth_available());
    assert!(!harness.resolves());
}

#[tokio::test]
async fn provider_bundle_failed_handshake_keeps_the_previous_publication() {
    let harness = ProviderReload::new().await;
    let broken = mismatched_peer();
    harness.install(&broken, 1).await;
    assert_handshake_failure(&harness.refresh_now().await);
    assert_eq!(harness.published(), None);
    assert!(!harness.oauth_available());
    assert!(!harness.resolves());

    harness
        .registry
        .uninstall("test/provider-peer")
        .await
        .unwrap();
    harness.install(catalog(), 2).await;
    harness.bind().await;
    let latest = harness.router();
    assert!(harness.resolves());

    harness.install(&broken, 3).await;
    assert_handshake_failure(&harness.refresh_now().await);
    assert_eq!(harness.published().as_deref(), Some(bundle().digest()));
    assert!(Arc::ptr_eq(&latest, &harness.router()));
    assert!(harness.resolves());
    assert!(harness.oauth_available());
}

fn user(text: &str) -> Message {
    Message::User {
        id: MessageId::new(),
        parts: vec![Part::Text {
            id: PartId::new(),
            text: text.into(),
        }],
    }
}

fn assistant(model: &str, parts: Vec<Part>) -> Message {
    Message::Assistant {
        id: MessageId::new(),
        agent: "build".into(),
        model: model.into(),
        parts,
        last_step_start: Some(0),
        last_round: None,
        finish: Some(FinishReason::Stop),
        tokens: None,
    }
}

fn tool(output: Value) -> Part {
    Part::Tool {
        id: PartId::new(),
        call_id: ToolCallId::new(),
        name: "read".into(),
        state: ToolPartState::Completed {
            input: json!({"path":"path"}),
            output,
            time_ms: 3,
        },
        provider_data: Some(json!({"id":"call_fixture"})),
    }
}

fn request(model: &str, messages: Vec<Message>) -> CompletionRequest {
    CompletionRequest {
        model: model.into(),
        system: None,
        messages,
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
        reasoning: None,
        headers: BTreeMap::new(),
    }
}

fn input<'a>(
    req: &'a CompletionRequest,
    compat: &'a ModelCompat,
    unchanged_messages: usize,
) -> EncodeInput<'a> {
    EncodeInput {
        base_url: "https://example.invalid/v1",
        model: &req.model,
        session: None,
        authority: Authority {
            purpose: Purpose::Completion,
            has_bearer: false,
            account_id: None,
            gateway_partition: false,
        },
        messages: &req.messages,
        system: req.system.as_deref(),
        tools: &req.tools,
        output_limit: None,
        max_output_tokens: req.max_output_tokens,
        temperature: req.temperature,
        reasoning: req.reasoning,
        images: true,
        prompt_cache: true,
        compat,
        unchanged_messages,
        tool_revision: Some(1),
    }
}

fn body(encoded: Encoded) -> Vec<u8> {
    encoded.slices.concat()
}

fn chat_golden(req: &CompletionRequest, compat: &ModelCompat) -> Vec<u8> {
    serde_json::to_vec(
        &OpenAiChatProtocol
            .encode_with_compat(req, None, true, compat)
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn invalidation_golden_anthropic_signed_thinking_and_cache_breakpoint() {
    let kinds = kinds();
    let mut encoder = kinds.host_codec("fixture-alias").unwrap().encoder();
    let compat = ModelCompat::default();
    let mut req = request(
        "claude-fixture",
        vec![
            user("question"),
            assistant(
                "claude-fixture",
                vec![
                    Part::Reasoning {
                        id: PartId::new(),
                        text: "thinking".into(),
                        provider_data: Some(json!({"type": "thinking", "signature":"signature"})),
                    },
                    Part::Text {
                        id: PartId::new(),
                        text: "answer".into(),
                    },
                ],
            ),
        ],
    );
    let cold = body(encoder.encode(input(&req, &compat, 0)).await.unwrap());
    assert_eq!(cold, br#"{"model":"claude-fixture","messages":[{"role":"user","content":"question"},{"role":"assistant","content":[{"type":"thinking","thinking":"thinking","signature":"signature"},{"type":"text","text":"answer","cache_control":{"type":"ephemeral"}}]}],"stream":true,"max_tokens":4096}"#);
    req.messages.push(user("next question"));
    let warm = body(encoder.encode(input(&req, &compat, 2)).await.unwrap());
    assert_eq!(warm, br#"{"model":"claude-fixture","messages":[{"role":"user","content":"question"},{"role":"assistant","content":[{"type":"text","text":"answer"}]},{"role":"user","content":[{"type":"text","text":"next question","cache_control":{"type":"ephemeral"}}]}],"stream":true,"max_tokens":4096}"#);
}

#[tokio::test]
async fn invalidation_golden_prior_turn_tool_image() {
    let kinds = kinds();
    let mut encoder = kinds.host_codec("fixture").unwrap().encoder();
    let compat = ModelCompat::default();
    let mut req = request(
        "vision",
        vec![
            user("look"),
            assistant(
                "vision",
                vec![tool(json!({
                    "output": "Image file (image/png, 5 bytes).",
                    "attachments": [{"type":"file","mime":"image/png","url":"data:image/png;base64,aGVsbG8="}],
                }))],
            ),
        ],
    );
    let cold = body(encoder.encode(input(&req, &compat, 0)).await.unwrap());
    assert_eq!(cold, chat_golden(&req, &compat));
    assert!(String::from_utf8(cold).unwrap().contains("aGVsbG8="));
    req.messages.push(user("next turn"));
    req.messages.push(assistant(
        "vision",
        vec![Part::Text {
            id: PartId::new(),
            text: "new turn".into(),
        }],
    ));
    let warm = body(encoder.encode(input(&req, &compat, 2)).await.unwrap());
    assert_eq!(warm, chat_golden(&req, &compat));
    let warm = String::from_utf8(warm).unwrap();
    assert!(
        warm.contains("later requests, like this one, carry this note"),
        "{warm}"
    );
    assert!(!warm.contains("aGVsbG8="));
}

#[tokio::test]
async fn invalidation_golden_model_and_compat_switch() {
    let kinds = kinds();
    let mut encoder = kinds.host_codec("fixture").unwrap().encoder();
    let mut req = request("first", vec![user("one"), user("two")]);
    req.max_output_tokens = Some(55);
    let compat = ModelCompat::default();
    assert_eq!(
        body(encoder.encode(input(&req, &compat, 0)).await.unwrap()),
        chat_golden(&req, &compat)
    );
    req.model = "second".into();
    let compat = ModelCompat {
        max_tokens_field: Some(MaxTokensField::MaxCompletionTokens),
        supports_developer_role: Some(true),
        ..Default::default()
    };
    let warm = encoder.encode(input(&req, &compat, 2)).await.unwrap();
    assert!(
        warm.headers
            .contains(&("x-fixture-changed".into(), b"0".to_vec()))
    );
    assert_eq!(body(warm), chat_golden(&req, &compat));
}

#[tokio::test]
async fn invalidation_golden_compaction_rewind() {
    let kinds = kinds();
    let mut encoder = kinds.host_codec("fixture").unwrap().encoder();
    let compat = ModelCompat::default();
    let mut req = request(
        "model",
        vec![user("retained"), user("fold me"), user("fold me too")],
    );
    assert_eq!(
        body(encoder.encode(input(&req, &compat, 0)).await.unwrap()),
        chat_golden(&req, &compat)
    );
    req.messages.truncate(1);
    req.messages.push(Message::System {
        id: MessageId::new(),
        content: "HYA_COMPACTED_CONTEXT\nsummary\n\nTODOs\n- [ ] preserved".into(),
    });
    let warm = encoder.encode(input(&req, &compat, 1)).await.unwrap();
    assert!(
        warm.headers
            .contains(&("x-fixture-changed".into(), b"1".to_vec()))
    );
    assert_eq!(body(warm), chat_golden(&req, &compat));
}

async fn listen(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (uri, task)
}

#[tokio::test]
async fn http_route_flushes_pre_error_events_and_eof_reasoning() {
    let kinds = kinds();
    assert_eq!(
        kinds.protocol("fixture-alias").unwrap().min_output_tokens(),
        9
    );
    assert_eq!(
        kinds.protocol("fixture").unwrap().reasoning_replay_policy(),
        ReasoningReplayPolicy::SignedCurrentTurn
    );
    let app = Router::new().route("/chat", post(|req: Request| async {
        assert_eq!(req.headers()["authorization"], "Bearer fixture-token");
        assert!(!req.headers().contains_key("chatgpt-account-id"));
        assert!(!req.headers().contains_key("x-grok-client-version"));
        let input = axum::body::to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
        let input: Value = serde_json::from_slice(&input).unwrap();
        let prefix = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"a\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"b\"}\n\n",
        );
        let suffix = if input["model"] == "error" {
            "data: {\"error\":{\"message\":\"oops\"}}\n\ndata: ignored\n\n"
        } else {
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\"},{\"type\":\"reasoning\",\"encrypted_content\":\"ciphertext\"}]}}\n\n"
        };
        let frames = [prefix, suffix].concat();
        Response::builder().header("content-type", "text/event-stream").body(Body::from(frames)).unwrap()
    }));
    let (base, server) = listen(app).await;
    let route = HttpProvider::new(
        "fixture",
        kinds.protocol("fixture").unwrap().clone(),
        &base,
        Some(RouteCredential::new(
            "fixture-token",
            Some("fixture-account".into()),
        )),
        ["error".into(), "eof".into()],
    )
    .unwrap()
    .with_host_codec(kinds.host_codec("fixture").unwrap().clone())
    .with_session_headers(false)
    .with_retry(RetryConfig {
        max_attempts: 1,
        ..Default::default()
    });
    for model in ["error", "eof"] {
        let mut stream = route
            .stream_batches(
                request(model, vec![user("hello")]),
                SessionId::new(),
                MessageId::new(),
            )
            .await
            .unwrap();
        let events = stream.next().await.unwrap().unwrap();
        let [
            Event::TextStart { part: text, .. },
            Event::TextDelta { part, delta, .. },
        ] = events.as_slice()
        else {
            panic!("unexpected text events {events:?}");
        };
        assert_eq!(text, part);
        assert_eq!(delta, "ab");
        let next = stream.next().await.unwrap();
        if model == "error" {
            assert!(next.unwrap_err().to_string().contains("oops"));
        } else {
            let events = next.unwrap();
            let [
                Event::TextEnd { part, .. },
                Event::ReasoningStart { part: reason, .. },
                Event::ReasoningEnd {
                    part: end,
                    provider_data: Some(value),
                    ..
                },
                Event::MessageFinished {
                    finish: FinishReason::Stop,
                    ..
                },
            ] = events.as_slice()
            else {
                panic!("unexpected EOF events {events:?}");
            };
            assert_eq!(text, part);
            assert_eq!(reason, end);
            assert_eq!(
                value,
                &json!({"type":"reasoning", "encrypted_content":"ciphertext"})
            );
        }
        assert!(stream.next().await.is_none());
    }
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn http_catalog_and_compaction_use_rpc_controls() {
    use hya_provider::Provider as _;
    let kinds = kinds();
    let codec = kinds.host_codec("fixture").unwrap();
    let app = Router::new()
        .route(
            "/models",
            get(|req: Request| async move {
                assert_eq!(req.headers()["authorization"], "Bearer fixture-token");
                if req.uri().query() == Some("cursor=second") {
                    r#"{"model":"second"}"#
                } else {
                    r#"{"model":"first","cursor":"second"}"#
                }
            }),
        )
        .route(
            "/compact",
            post(|| async { r#"[{"type":"compaction","encrypted_content":"fixture"}]"# }),
        );
    let (base, server) = listen(app).await;
    let credential = Some(RouteCredential::new("fixture-token", None));
    let outcome =
        host_codec::discover(codec.as_ref(), &base, credential.clone(), &BTreeMap::new()).await;
    let hya_provider::ProviderDiscoveryOutcome::Discovered { models, .. } = outcome else {
        panic!("expected catalog pages");
    };
    assert_eq!(
        models.into_iter().map(|row| row.id).collect::<Vec<_>>(),
        ["first", "second"]
    );
    let route = HttpProvider::new(
        "fixture",
        kinds.protocol("fixture").unwrap().clone(),
        &base,
        credential,
        ["first".into()],
    )
    .unwrap()
    .with_host_codec(codec.clone());
    let marker = route
        .compact_responses(&"first".into(), &[user("prompt")], None)
        .await
        .unwrap()
        .unwrap();
    drop(route);
    drop(kinds);
    let mut persisted = hya_provider::format_responses_compact_system(&marker.items);
    persisted.push_str("\n\n");
    persisted.push_str(hya_native_v3_wire::domain::context::TODO_LIST_HEADER);
    persisted.push_str("\n- [ ] carried");
    let items = hya_provider::parse_responses_compact_items(&persisted)
        .unwrap()
        .unwrap();
    assert_eq!(items[0]["encrypted_content"], "fixture");
    assert!(items[1]["content"].as_str().unwrap().contains("carried"));
    server.abort();
    let _ = server.await;
}

#[derive(Default)]
struct OAuthHttp {
    host_id: std::path::PathBuf,
    expected_probe: Vec<(String, String)>,
    invalid_hint: bool,
    revoke_status: std::sync::Mutex<std::collections::VecDeque<u16>>,
}

const ACCESS_JWT: &str = "e30.eyJzdWIiOiJhY2Nlc3MifQ.sig";
const ID_JWT: &str = "e30.eyJzdWIiOiJmaXh0dXJlIiwiZW1haWwiOiJmaXh0dXJlQGV4YW1wbGUuaW52YWxpZCJ9.sig";

#[async_trait]
impl OAuthHttpClient for OAuthHttp {
    async fn post_form(
        &self,
        url: &str,
        form: &[(String, String)],
    ) -> Result<OAuthHttpResponse, OAuthError> {
        use tokio::io::AsyncWriteExt as _;
        let body = match url {
            "https://example.invalid/probe" => {
                let host_id = std::fs::read_to_string(&self.host_id).unwrap();
                let mut expected = self.expected_probe.clone();
                expected.insert(1, ("host_id".into(), host_id));
                assert_eq!(form, expected);
                if self.invalid_hint {
                    return Ok(OAuthHttpResponse {
                        status: 200,
                        body: json!({"refresh_token": "never-in-a-url"}).to_string(),
                    });
                }
                let mut callback =
                    tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, 1455))
                        .await
                        .unwrap();
                callback.write_all(b"GET /auth/callback?state=fixture-state&code=fixture-code&client_id=issued-client&scope=openid+email HTTP/1.1\r\n\r\n").await.unwrap();
                json!({})
            }
            "https://example.invalid/token" if form == [("code".into(), "fixture-code".into())] => {
                json!({
                    "access_token": ACCESS_JWT,
                    "refresh_token": "refresh",
                    "id_token": ID_JWT
                })
            }
            "https://example.invalid/token" => {
                assert_eq!(
                    form,
                    &[
                        ("client_id".into(), "issued-client".into()),
                        ("refresh_token".into(), "refresh".into()),
                    ]
                );
                json!({"access_token": ACCESS_JWT})
            }
            "https://example.invalid/revoke" => {
                assert_eq!(
                    form,
                    &[
                        ("token".into(), "refresh".into()),
                        ("token_type_hint".into(), "refresh_token".into()),
                        ("client_id".into(), "issued-client".into()),
                    ]
                );
                return Ok(OAuthHttpResponse {
                    status: self.revoke_status.lock().unwrap().pop_front().unwrap(),
                    body: String::new(),
                });
            }
            _ => panic!("unexpected OAuth request to {url}"),
        };
        Ok(OAuthHttpResponse {
            status: 200,
            body: body.to_string(),
        })
    }
    async fn post_json(&self, _: &str, _: &Value) -> Result<OAuthHttpResponse, OAuthError> {
        panic!("fixture OAuth uses form requests")
    }
}

#[tokio::test]
async fn oauth_control_resolves_scoped_tokens_and_returns_host_credential() {
    let root = tempfile::tempdir().unwrap();
    let mut env = crate::app::test_env::EnvGuard::new();
    env.set("HYA_HOME", root.path());
    let kinds = kinds();
    let flow = kinds.auth_flow("fixture-oauth").unwrap();
    assert!(flow.supports_loopback());
    let host_id_path = root.path().join("data/oauth-host-id");
    let http = Arc::new(OAuthHttp {
        host_id: host_id_path.clone(),
        expected_probe: vec![("client_id".into(), "previous-client".into())],
        ..Default::default()
    });
    let request = OAuthLoginRequest {
        client_id: Some("previous-client".into()),
        login_hint: None,
        id_token_hint: None,
        loopback: false,
        browser: Some(false),
        timeout: Duration::from_secs(5),
    };
    let credential: OAuthCredential = flow.login(request, http.clone()).await.unwrap();
    assert_eq!(credential.access_token, ACCESS_JWT);
    assert_eq!(credential.refresh_token, "refresh");
    assert_eq!(credential.client_id.as_deref(), Some("issued-client"));
    std::fs::remove_file(&host_id_path).unwrap();
    assert_eq!(flow.refresh(&credential, http).await.unwrap(), credential);
    assert!(
        !host_id_path.exists(),
        "refresh must not create the host id"
    );
}

#[tokio::test]
async fn oauth_revision_three_revoke_confirms_retries_and_allows_local_signout_on_failure() {
    use crate::app::auth::{AuthCredential, JsonFileCredentialStore};

    let dir = tempfile::tempdir().unwrap();
    let store = JsonFileCredentialStore::new(dir.path().join("auth.json"));
    let kinds = kinds();
    let flow = kinds.auth_flow("fixture-oauth").unwrap();
    assert!(flow.supports_revoke());
    for (statuses, confirmed) in [
        (vec![200], true),
        (vec![503, 200], true),
        (vec![400], false),
    ] {
        let credential = OAuthCredential {
            oauth_type: "fixture-oauth".into(),
            client_id: Some("issued-client".into()),
            access_token: ACCESS_JWT.into(),
            refresh_token: "refresh".into(),
            id_token: Some(ID_JWT.into()),
            account_id: Some("fixture".into()),
            expires_at: "2033-05-18T03:33:20Z".into(),
        };
        let id = store
            .save("test", &AuthCredential::OAuth(credential))
            .unwrap();
        let logout = store.begin_logout("test", id).unwrap().unwrap();
        let http = Arc::new(OAuthHttp {
            revoke_status: std::sync::Mutex::new(statuses.into()),
            ..Default::default()
        });
        let warning =
            crate::app::oauth::logout_with_http(logout, false, Some(&kinds), || Ok(http.clone()))
                .await
                .unwrap();
        assert_eq!(warning.is_none(), confirmed);
        if let Some(warning) = warning {
            assert!(warning.contains("remote revocation was not confirmed"));
            assert!(warning.contains("ChatGPT Settings"));
            assert!(!warning.contains(ACCESS_JWT) && !warning.contains(ID_JWT));
        }
        assert!(http.revoke_status.lock().unwrap().is_empty());
        let stored = store.load("test").unwrap().unwrap();
        let AuthCredential::SignedOut(account) = stored else {
            panic!("expected signed-out record")
        };
        assert_eq!(account.email.as_deref(), Some("fixture@example.invalid"));
        assert_eq!(account.client_id, "issued-client");
    }
}

#[tokio::test]
async fn oauth_revision_three_scopes_browser_hint_and_rejects_other_tokens() {
    let root = tempfile::tempdir().unwrap();
    let mut env = crate::app::test_env::EnvGuard::new();
    env.set("HYA_HOME", root.path());
    use std::os::unix::fs::PermissionsExt as _;
    let opener = root.path().join(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    let captured_url = root.path().join("browser-url");
    std::fs::write(
        &opener,
        r#"#!/bin/sh
printf '%s' "$1" > "$HYA_TEST_BROWSER_URL"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut paths = vec![root.path().to_owned()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    env.set("PATH", std::env::join_paths(paths).unwrap());
    env.set("HYA_TEST_BROWSER_URL", &captured_url);
    let hint = format!("{ID_JWT}+ /?&=");
    let kinds = kinds();
    let flow = kinds.auth_flow("fixture-oauth").unwrap();
    for (saved, signed_in, invalid_hint) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        let client_id = saved.then(|| "issued-client".to_owned());
        let login_hint = saved.then(|| "fixture@example.invalid".to_owned());
        let id_token_hint = signed_in.then(|| hya_provider::SecretString::new(hint.clone()));
        let mut expected_probe = vec![("client_id".into(), client_id.clone().unwrap_or_default())];
        if let Some(email) = &login_hint {
            expected_probe.push(("login_hint".into(), email.clone()));
        }
        if signed_in {
            expected_probe.push(("has_id_token_hint".into(), "yes".into()));
        }
        let result = flow
            .login(
                OAuthLoginRequest {
                    client_id,
                    login_hint,
                    id_token_hint,
                    loopback: false,
                    browser: Some(signed_in && !invalid_hint),
                    timeout: Duration::from_secs(5),
                },
                Arc::new(OAuthHttp {
                    host_id: root.path().join("data/oauth-host-id"),
                    expected_probe,
                    invalid_hint,
                    ..Default::default()
                }),
            )
            .await;
        if invalid_hint {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("invalid OAuth browser query token"));
            assert!(!error.contains("never-in-a-url"));
            assert!(!error.contains(ID_JWT));
        } else {
            assert_eq!(result.unwrap().id_token.as_deref(), Some(ID_JWT));
        }
        if signed_in && !invalid_hint {
            let url = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Ok(body) = std::fs::read_to_string(&captured_url)
                        && let Ok(url) = reqwest::Url::parse(&body)
                        && url.query().is_some()
                    {
                        break url;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(url.path(), "/authorize");
            assert_eq!(
                url.query_pairs().collect::<Vec<_>>(),
                [
                    ("response_type".into(), "code".into()),
                    ("client_id".into(), "issued-client".into()),
                    ("id_token_hint".into(), hint.as_str().into()),
                ]
            );
            assert!(url.query().unwrap().ends_with("%2B+%2F%3F%26%3D"));
        }
    }
}

struct StoreTranscript {
    store: hya_store::SessionStore,
    messages: Vec<Message>,
}

#[async_trait]
impl Transcript for StoreTranscript {
    async fn messages(&self, _: &Projection) -> Result<Vec<Message>, ToolError> {
        Ok(self.messages.clone())
    }
}

// Boxed by inherent fns outside async_trait's where-clauses (see host_runtime.rs).
impl SessionLog for StoreTranscript {
    fn projection<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
    ) -> BoxFuture<'async_trait, Result<Arc<Projection>, ToolError>>
    where
        'life0: 'async_trait,
    {
        self.projection_body(session)
    }
    fn append<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'async_trait, Result<(), ToolError>>
    where
        'life0: 'async_trait,
    {
        self.append_body(session, events)
    }
}

impl StoreTranscript {
    fn projection_body<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>> {
        Box::pin(async move {
            self.store
                .read_projection_shared(session)
                .await
                .map_err(|error| ToolError::Other(error.to_string()))
        })
    }

    fn append_body<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), ToolError>> {
        Box::pin(async move {
            self.store
                .append_events(session, events)
                .await
                .map(|_| ())
                .map_err(|error| ToolError::Other(error.to_string()))
        })
    }
}

// Boxed by inherent fns outside async_trait's where-clauses (see host_runtime.rs).
impl hya_tool::rewrite::ModelHost for StoreTranscript {
    fn compact_window<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        model: &'life1 ModelRef,
        messages: &'life2 [Message],
    ) -> BoxFuture<'async_trait, Result<Option<String>, ToolError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.compact_window_body(model, messages)
    }
}

impl StoreTranscript {
    fn compact_window_body<'a>(
        &'a self,
        model: &'a ModelRef,
        messages: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(async move {
            assert_eq!(model.as_str(), "fixture");
            assert_eq!(messages, self.messages);
            Ok(Some(hya_provider::format_responses_compact_system(&[
                json!({"type":"compaction","encrypted_content":"summary"}),
            ])))
        })
    }
}

#[tokio::test]
async fn rewriter_spills_and_commits_summary_through_scoped_callbacks() {
    rewrite_through_peer(1).await;
}

/// A 2,560-call step lists 2,560 parts in `Measure`, past the 64 KiB
/// control-message cap that still bounds bundle requests.
#[tokio::test]
async fn rewriter_measures_a_2560_tool_step() {
    rewrite_through_peer(2560).await;
}

async fn rewrite_through_peer(tools: usize) {
    let workdir = tempfile::tempdir().unwrap();
    let store = hya_store::SessionStore::connect_memory().await.unwrap();
    let session = SessionId::new();
    let model = ModelRef::new("fixture");
    let log = StoreTranscript {
        store,
        messages: vec![
            user("prompt"),
            assistant(
                "fixture",
                (0..tools).map(|_| tool(json!("tool body"))).collect(),
            ),
        ],
    };
    log.append(
        session,
        vec![
            Event::SessionCreated {
                session,
                parent: None,
                agent: "build".into(),
                model: model.clone(),
                workdir: workdir.path().to_str().unwrap().to_owned(),
                project: None,
                kind: hya_native_v3_wire::domain::SessionKind::Temporary,
            },
            Event::TodosUpdated {
                session,
                todos: vec![hya_native_v3_wire::domain::TodoItem {
                    id: "1".into(),
                    content: "carried criterion".into(),
                    status: hya_native_v3_wire::domain::TodoStatus::Pending,
                }],
            },
            Event::MessageStarted {
                session,
                message: log.messages[0].id(),
                role: Role::User,
                agent: None,
                model: None,
            },
            Event::MessageStarted {
                session,
                message: log.messages[1].id(),
                role: Role::Assistant,
                agent: Some("build".into()),
                model: Some(model.clone()),
            },
        ],
    )
    .await
    .unwrap();
    let projection = log.projection(session).await.unwrap();
    let host = Arc::new(crate::app::host_runtime::AppHostRuntime::new(
        log.store.clone(),
        hya_native_v3_wire::domain::OwnerRunId::new(),
        workdir.path().join("config.toml"),
        Arc::new(hya_provider::ProviderRouter::new()),
        crate::engine::AgentSpec {
            name: "build".into(),
            model: model.clone(),
            workdir: workdir.path().into(),
            system_prompt: String::new(),
            reasoning: None,
        },
        Arc::new(crate::engine::CategoryRegistry::default()),
    ));
    let (_loaded, regs, _) = super::super::load(bundle(), &host).unwrap();
    assert!(
        regs.rewriters[0]
            .rewrite_now(RewriteCtx {
                session,
                message: log.messages[1].id(),
                model: &model,
                projection: &projection,
                window: None,
                overhead_tokens: 0,
                pressure: None,
                workdir: workdir.path(),
                token_accounting: Default::default(),
                log: &log,
                transcript: &log,
                models: Some(&log),
                hooks: None,
            })
            .await
            .unwrap()
    );
    let events = log.store.replay(session).await.unwrap();
    let spilled = events
        .iter()
        .find_map(|env| match &env.event {
            Event::Extension { kind, payload, .. } if kind == "context_evicted" => {
                payload["uri"].as_str()
            }
            _ => None,
        })
        .unwrap();
    let artifact = hya_tool::handle::ArtifactPlane.store(workdir.path());
    let id =
        hya_tool::handle::ArtifactId::parse(spilled.strip_prefix("artifact://").unwrap()).unwrap();
    assert_eq!(artifact.load(&id).unwrap().1, "tool body");
    assert!(events.iter().any(
        |env| matches!(&env.event, Event::TextDelta { delta, .. } if delta.contains("summary") && delta.contains("carried criterion"))
    ));
    assert!(matches!(
        events.last().unwrap().event,
        Event::ContextCompacted { .. }
    ));
}

#[tokio::test]
async fn post_write_keeps_reservation_until_peer_acknowledges_cancellation() {
    let scopes = Arc::new(super::super::rewrite::Scopes::default());
    let generation = super::super::Negotiated::load(bundle(), false).unwrap();
    assert!(
        generation
            .runtime
            .set(scopes.offer(Default::default()))
            .is_ok()
    );
    let normalizer = Arc::new(super::super::rewrite::Normalizer {
        peer: Peer::new(&generation.loaded),
        handle: 4,
    });
    let dir = tempfile::tempdir().unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let permission = PermissionPlane::new(PermissionRules::new(vec![Rule::new(
        Action::Edit,
        "*",
        Mode::Allow,
    )]))
    .0;
    let mut ctx = ToolCtx::new(dir.path().into(), permission, cancel.clone());
    ctx.post_write = Some(PostWritePlane::new(vec![normalizer]));
    let registry = crate::core::kernel::tools::standard_registry();
    let tool = registry.resolve("write").unwrap().tool;
    let output = tool
        .execute(&ctx, json!({"path":"normal.txt","content":"initial"}))
        .await
        .unwrap();
    assert_eq!(output["bytes"], 10);
    assert_eq!(
        tokio::fs::read_to_string(dir.path().join("normal.txt"))
            .await
            .unwrap(),
        "normalized"
    );
    let path = dir.path().join("cancel.txt");
    let held = Arc::new(());
    let weak = Arc::downgrade(&held);
    let tasks = tokio_util::task::TaskTracker::new();
    let reservation = weak.clone();
    let metadata = hya_tool::tool_host::Metadata {
        raw_input: None,
        notices: Arc::new(std::sync::OnceLock::new()),
        message: MessageId::new(),
        depth: 0,
        stager: None,
        tasks: tasks.clone(),
        reserve: Arc::new(move |_: &Path| {
            reservation
                .upgrade()
                .map(|held| held as Arc<dyn Send + Sync>)
        }),
        extend: Arc::new(|_, _| Box::pin(async { Ok(()) })),
        bundle_slot: std::sync::Mutex::new(None),
    };
    let cancel_tool = cancel.clone();
    let worker = tokio::spawn(hya_tool::tool_host::CONTEXT.scope(metadata, async move {
        tokio::select! {
            biased;
            () = cancel_tool.cancelled() => {}
            _ = tool.execute(&ctx, json!({"path":"cancel.txt","content":"initial"})) => panic!("fixture must wait for cancellation"),
        }
    }));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !tokio::fs::read_to_string(&path)
            .await
            .is_ok_and(|text| text == "entered")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(held);
    assert!(weak.upgrade().is_some());
    // Simulate the engine abandoning the tool future and awaiting tracked mutation work.
    cancel.cancel();
    worker.await.unwrap();
    tasks.close();
    tokio::time::timeout(Duration::from_secs(5), tasks.wait())
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read_to_string(path).await.unwrap(),
        "acknowledged"
    );
    assert!(weak.upgrade().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "boundary timing sample"]
async fn warm_encode_and_decode_measurements() {
    let kinds = kinds();
    let codec = kinds.host_codec("fixture").unwrap();
    let compat = ModelCompat::default();
    let delta_attachment_bytes = 10_000 + serde_json::to_vec(&compat).unwrap().len();
    for size in [640_000, 1_310_000, 2_410_000] {
        let mut req = request(
            "bench",
            (0..size / 10_000)
                .map(|_| user(&"x".repeat(10_000)))
                .collect(),
        );
        let mut encode_ns = Vec::new();
        let mut decode_ns = Vec::new();
        let mut cpu_ns = Vec::new();
        for _ in 0..5 {
            let mut encoder = codec.encoder();
            let cold = encoder.encode(input(&req, &compat, 0)).await.unwrap();
            let prefix = cold.slices.len() - 1;
            // Replace one 10,000-byte final segment at the same context size.
            let tail = req.messages.pop().unwrap();
            req.messages.push(user(&"y".repeat(10_000)));
            let before = Instant::now();
            let warm = encoder
                .encode(input(&req, &compat, prefix - 1))
                .await
                .unwrap();
            encode_ns.push(before.elapsed().as_nanos());
            assert!(warm.headers.contains(&(
                "x-fixture-input-bytes".into(),
                delta_attachment_bytes.to_string().into_bytes()
            )));
            assert_eq!(warm.slices[0].as_ptr(), cold.slices[0].as_ptr());
            req.messages.pop();
            req.messages.push(tail);

            let mut decoder = codec
                .decoder(SessionId::new(), MessageId::new(), None)
                .await
                .unwrap();
            let data = vec![b'x'; 10_000];
            let frames: Vec<_> = (0..data.len()).map(|start| start..start + 1).collect();
            let mut events = Vec::new();
            let before_cpu = process_cpu_ns();
            let before = Instant::now();
            decoder
                .read(SseRead { data, frames }, false, &mut events)
                .await
                .unwrap();
            decode_ns.push(before.elapsed().as_nanos());
            cpu_ns.push(process_cpu_ns() - before_cpu);
            assert!(
                matches!(events.as_slice(), [Event::TextDelta { delta, .. }] if delta.len() == 10_000)
            );
            events.clear();
            decoder
                .read(SseRead::default(), true, &mut events)
                .await
                .unwrap();
            assert!(
                matches!(events.as_slice(), [Event::ReasoningEnd { provider_data: Some(value), .. }] if value["reads"] == 1)
            );
        }
        println!(
            "{size} bytes, 10000-byte delta, {delta_attachment_bytes} attached bytes, 1 read / 10000 synthetic token frames: encode ns {encode_ns:?}, decode wall ns {decode_ns:?}, decode CPU ns {cpu_ns:?}"
        );
    }
    // Replay the HT-12.4 read shapes with no idle waits so process CPU
    // measures the hosts and peer while the decoder calls are in flight.
    for (streams, frames_per_read) in [(100, 50), (1000, 1)] {
        let mut samples = Vec::new();
        for _ in 0..5 {
            let mut decoders = futures::future::join_all((0..streams).map(|_| async {
                codec
                    .decoder(SessionId::new(), MessageId::new(), None)
                    .await
                    .unwrap()
            }))
            .await;
            let before = process_cpu_ns();
            for _ in 0..100 {
                futures::future::join_all(decoders.iter_mut().map(|decoder| async {
                    let mut events = Vec::new();
                    decoder
                        .read(
                            SseRead {
                                data: vec![b'x'; frames_per_read],
                                frames: (0..frames_per_read)
                                    .map(|start| start..start + 1)
                                    .collect(),
                            },
                            false,
                            &mut events,
                        )
                        .await
                        .unwrap();
                    assert!(matches!(events.as_slice(), [Event::TextDelta { delta, .. }]
                        if delta.len() == frames_per_read));
                }))
                .await;
            }
            samples.push(process_cpu_ns() - before);
            futures::future::join_all(decoders.iter_mut().map(|decoder| async {
                let mut events = Vec::new();
                decoder.read(SseRead::default(), true, &mut events).await.unwrap();
                assert!(matches!(events.as_slice(), [Event::ReasoningEnd { provider_data: Some(value), .. }]
                    if value["reads"] == 100));
            })).await;
        }
        println!(
            "{streams} streams, 100 reads each, {frames_per_read} frames/read, total CPU ns {samples:?}"
        );
    }
}

fn process_cpu_ns() -> u128 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) },
        0
    );
    time.tv_sec as u128 * 1_000_000_000 + time.tv_nsec as u128
}
