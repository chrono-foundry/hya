//! Integration tests for Native ABI v2 cdylib loading, runtime bridging, and
//! non-panicking selective loading in `hya-tool-loader`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hya_bundle::{Bundle, BundleIdentity, PreparedAgent};
use hya_proto::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishReason, Message, MessageId, ModelRef,
    Projection, SessionId, ToolCallId, ToolSchema,
};
use hya_provider::{OAuthError, OAuthLoginRequest};
use hya_runtime_abi::{
    AbiError, BundleApiInvocation, BundleApiResult, BundleCatalogSummary, BundleClaimLease,
    BundleClaimRequest, BundleStateEntry, DriverRequest, ExtensionEntry, ExtensionEventContext,
    ExtensionKind, HostBundleStorage, HostCatalogReader, HostError, HostEventBus,
    HostExtensionRegistry, HostModelCaller, HostRuntime, HostSessionStore, HostTurnRunner,
    ModelCallRequest, ModelCallResponse, ModelStreamChunk, ModelWindowInfo, NativeBundleApiRequest,
    NativeCompactionBeforeInput, NativeCompactionDecision, NativeCompactionTrigger,
    NativeToolBeforeInput, NativeToolBeforeOutcome, SessionListFilter, SessionSummaryMeta,
    ToolVisibilityInput, ToolVisibilityOutcome, TurnOutcome, TurnSpawnRequest, TurnStartRequest,
    TurnStatus, UriResolveCtx,
};
use hya_tool::rewrite::{CompactionHooks, ModelHost, RewriteCtx, SessionLog, Transcript};
use hya_tool::{
    AgentDef, PermissionPlane, PermissionRules, SkillCatalogEntry, ToolCtx, ToolRegistry,
};
use hya_tool_loader::{LoadError, load_v2, load_v2_from_path};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct MockHostRuntime {
    states: Mutex<HashMap<(String, String, String), BundleStateEntry>>,
    bus: MockBus,
}

struct MockBus {
    tx: broadcast::Sender<Envelope>,
}

impl Default for MockBus {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(16);
        Self { tx }
    }
}

#[async_trait]
impl HostSessionStore for MockHostRuntime {
    async fn session_exists(&self, _session: SessionId) -> Result<bool, HostError> {
        Ok(true)
    }

    async fn read_events(
        &self,
        _session: SessionId,
        _after_seq: Option<EventSeq>,
        _limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        Ok(Vec::new())
    }

    async fn append_events(
        &self,
        _session: SessionId,
        _claim: Option<ActorClaim>,
        _events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        Ok(Vec::new())
    }

    async fn append_extension_event(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        _claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        Ok(Envelope {
            seq: EventSeq(1),
            ts_millis: 1,
            event: Event::SessionMetadataSet {
                session,
                metadata: json!({ "bundle": bundle, "kind": kind, "payload": payload }),
            },
        })
    }

    async fn read_projection(&self, _session: SessionId) -> Result<Arc<Projection>, HostError> {
        Ok(Arc::new(Projection::default()))
    }

    async fn read_extension_state(
        &self,
        _session: SessionId,
        _bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        Ok(None)
    }

    async fn session_metadata(
        &self,
        _session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        Ok(None)
    }

    async fn list_sessions(
        &self,
        _filter: SessionListFilter,
    ) -> Result<Vec<SessionSummaryMeta>, HostError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl HostBundleStorage for MockHostRuntime {
    async fn get_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        let map = self
            .states
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        Ok(map
            .get(&(bundle.to_string(), scope.to_string(), key.to_string()))
            .cloned())
    }

    async fn put_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: Value,
        _expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        let mut map = self
            .states
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        let map_key = (bundle.to_string(), scope.to_string(), key.to_string());
        let next_ver = map.get(&map_key).map_or(1, |e| e.version + 1);
        let entry = BundleStateEntry {
            bundle: bundle.to_string(),
            scope: scope.to_string(),
            key: key.to_string(),
            value,
            version: next_ver,
            updated_at_millis: 1_700_000_000_000,
        };
        map.insert(map_key, entry.clone());
        Ok(entry)
    }

    async fn delete_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
    ) -> Result<bool, HostError> {
        Ok(false)
    }

    async fn list_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _prefix: Option<&str>,
    ) -> Result<Vec<BundleStateEntry>, HostError> {
        Ok(Vec::new())
    }

    async fn acquire_claim(
        &self,
        request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        Ok(BundleClaimLease {
            bundle: request.bundle,
            resource_key: request.resource_key,
            owner_id: request.owner_id,
            epoch: 1,
            expires_at_millis: 1000,
            metadata: request.metadata,
        })
    }

    async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        _ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        Ok(lease.clone())
    }

    async fn release_claim(&self, _lease: &BundleClaimLease) -> Result<(), HostError> {
        Ok(())
    }

    async fn read_claim(
        &self,
        _bundle: &str,
        _resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        Ok(None)
    }
}

#[async_trait]
impl HostTurnRunner for MockHostRuntime {
    async fn spawn_session(&self, _request: TurnSpawnRequest) -> Result<SessionId, HostError> {
        Ok(SessionId::new())
    }

    async fn run_turn(
        &self,
        request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        Ok(TurnOutcome {
            session: request.session,
            message_id: None,
            finish_reason: Some(FinishReason::Stop),
            output_text: format!("goal-turn: {}", request.prompt.unwrap_or_default()),
            error: None,
            route_outcomes: Vec::new(),
        })
    }

    async fn spawn_session_and_run(
        &self,
        request: TurnSpawnRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        Ok(TurnOutcome {
            session: SessionId::new(),
            message_id: None,
            finish_reason: Some(FinishReason::Stop),
            output_text: request.prompt,
            error: None,
            route_outcomes: Vec::new(),
        })
    }

    async fn steer_turn(&self, _session: SessionId, _message: String) -> Result<(), HostError> {
        Ok(())
    }

    async fn cancel_turn(
        &self,
        _session: SessionId,
        _reason: Option<String>,
    ) -> Result<bool, HostError> {
        Ok(false)
    }

    async fn turn_status(&self, _session: SessionId) -> Result<TurnStatus, HostError> {
        Ok(TurnStatus::Idle)
    }
}

#[async_trait]
impl HostModelCaller for MockHostRuntime {
    async fn complete(
        &self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError> {
        Ok(ModelCallResponse {
            model: ModelRef::new("dev/echo"),
            text: "ok".to_string(),
            reasoning: None,
            tool_calls: Vec::new(),
            finish_reason: FinishReason::Stop,
            usage: None,
        })
    }

    async fn stream(
        &self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
        let (_tx, rx) = mpsc::channel(1);
        Ok(rx)
    }

    async fn compact_window(
        &self,
        _model: &ModelRef,
        _messages: &[Message],
    ) -> Result<Option<String>, HostError> {
        Ok(None)
    }

    async fn model_window(&self, _model: &ModelRef) -> Result<Option<ModelWindowInfo>, HostError> {
        Ok(None)
    }
}

#[async_trait]
impl HostEventBus for MockHostRuntime {
    fn publish(&self, envelope: Envelope) -> Result<(), HostError> {
        let _ = self.bus.tx.send(envelope);
        Ok(())
    }

    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.bus.tx.subscribe())
    }

    async fn publish_extension(
        &self,
        _session: SessionId,
        _bundle: &str,
        _kind: &str,
        _payload: Value,
    ) -> Result<(), HostError> {
        Ok(())
    }
}

#[async_trait]
impl HostCatalogReader for MockHostRuntime {
    async fn list_agents(&self, _session: Option<SessionId>) -> Result<Vec<AgentDef>, HostError> {
        Ok(Vec::new())
    }

    async fn get_agent(
        &self,
        _name: &AgentName,
        _session: Option<SessionId>,
    ) -> Result<Option<PreparedAgent>, HostError> {
        Ok(None)
    }

    async fn list_skills(
        &self,
        _session: Option<SessionId>,
    ) -> Result<Vec<SkillCatalogEntry>, HostError> {
        Ok(Vec::new())
    }

    async fn list_bundles(&self) -> Result<Vec<BundleCatalogSummary>, HostError> {
        Ok(vec![BundleCatalogSummary {
            identity: BundleIdentity {
                id: "hya/probe".to_string(),
                version: "0.51.0".to_string(),
                publisher: "hya".to_string(),
            },
            enabled: true,
            description: None,
        }])
    }

    async fn get_bundle(&self, _id: &str) -> Result<Option<Bundle>, HostError> {
        Ok(None)
    }

    async fn bundle_config(&self, _bundle_id: &str) -> Result<Value, HostError> {
        Ok(json!({}))
    }

    async fn global_config(&self) -> Result<Value, HostError> {
        Ok(json!({ "schema_version": 2 }))
    }
}

#[async_trait]
impl HostExtensionRegistry for MockHostRuntime {
    async fn list_extensions(
        &self,
        _kind: Option<ExtensionKind>,
    ) -> Result<Vec<ExtensionEntry>, HostError> {
        Ok(Vec::new())
    }

    async fn has_bundle(&self, _bundle_id: &str) -> Result<bool, HostError> {
        Ok(true)
    }

    async fn invoke_bundle_api(
        &self,
        _call: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        Ok(BundleApiResult {
            status: 200,
            body: Value::Null,
        })
    }

    async fn invoke_tool(
        &self,
        _session: Option<SessionId>,
        _tool_name: &str,
        input: Value,
        _cancel: CancellationToken,
    ) -> Result<Value, HostError> {
        Ok(input)
    }
}

impl HostRuntime for MockHostRuntime {
    fn session_store(&self) -> &dyn HostSessionStore {
        self
    }

    fn bundle_storage(&self) -> &dyn HostBundleStorage {
        self
    }

    fn turn_runner(&self) -> &dyn HostTurnRunner {
        self
    }

    fn model_caller(&self) -> &dyn HostModelCaller {
        self
    }

    fn event_bus(&self) -> &dyn HostEventBus {
        self
    }

    fn catalog_reader(&self) -> &dyn HostCatalogReader {
        self
    }

    fn extension_registry(&self) -> &dyn HostExtensionRegistry {
        self
    }
}

struct DummySessionLog;
#[async_trait]
impl SessionLog for DummySessionLog {
    async fn projection(
        &self,
        _session: SessionId,
    ) -> Result<Arc<Projection>, hya_proto::tool_error::ToolError> {
        Ok(Arc::new(Projection::default()))
    }

    async fn append(
        &self,
        _session: SessionId,
        _events: Vec<Event>,
    ) -> Result<(), hya_proto::tool_error::ToolError> {
        Ok(())
    }
}

struct DummyTranscript;
#[async_trait]
impl Transcript for DummyTranscript {
    async fn messages(
        &self,
        _projection: &Projection,
    ) -> Result<Vec<Message>, hya_proto::tool_error::ToolError> {
        Ok(Vec::new())
    }
}

struct DummyModelHost;
#[async_trait]
impl ModelHost for DummyModelHost {
    async fn compact_window(
        &self,
        _model: &ModelRef,
        _messages: &[Message],
    ) -> Result<Option<String>, hya_proto::tool_error::ToolError> {
        Ok(None)
    }
}

struct DummyCompactionHooks;
#[async_trait]
impl CompactionHooks for DummyCompactionHooks {
    async fn before(&self, _session: SessionId, _tokens: usize) {}
    async fn after(&self, _session: SessionId, _summary_tokens: usize) {}
}

fn find_example_cdylib(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    let examples = exe
        .ancestors()
        .map(|dir| dir.join("examples"))
        .find(|dir| dir.is_dir())
        .ok_or("cargo test did not build cdylib examples directory")?;
    let filename = format!(
        "{}{}{}",
        std::env::consts::DLL_PREFIX,
        name,
        std::env::consts::DLL_SUFFIX
    );
    let path = examples.join(filename);
    if !path.is_file() {
        return Err(format!("missing cdylib fixture at {}", path.display()).into());
    }
    Ok(path)
}

fn test_tool_ctx(session: SessionId) -> ToolCtx {
    let workdir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (permission, _prx) = PermissionPlane::new(PermissionRules::new(Vec::new()));
    let mut ctx = ToolCtx::new(workdir, permission, CancellationToken::new());
    ctx.session = Some(session);
    ctx
}

#[cfg(unix)]
#[tokio::test]
async fn cdylib_v2_registration_runtime_bridge_and_host_dispatch()
-> Result<(), Box<dyn std::error::Error>> {
    let lib_path = find_example_cdylib("test_v2_bundle")?;
    let runtime: Arc<dyn HostRuntime> = Arc::new(MockHostRuntime::default());

    let regs = load_v2_from_path("hya/probe", &lib_path, Arc::clone(&runtime))?;
    assert_eq!(regs.tools.len(), 1);
    assert_eq!(regs.rewriters.len(), 1);
    assert_eq!(regs.services.len(), 1);
    assert_eq!(regs.hooks.len(), 1);
    assert_eq!(regs.api_handlers.len(), 1);
    assert_eq!(regs.projection_reducers.len(), 1);
    assert_eq!(regs.uri_schema_handlers.len(), 1);
    assert_eq!(regs.drivers.len(), 1);

    let session = SessionId::new();
    let parent = SessionId::new();
    let ctx = test_tool_ctx(session).with_extension(hya_tool::ParentSession(parent));

    // Tool execution + scoped deadline cell + Tokio sleep inside cdylib + HostRuntime KV write + ExtensionPlanes across cdylib boundary
    let _deadline = hya_tool::deadline::install_scoped(std::time::Duration::from_secs(42));
    let tool_out = regs.tools[0].execute(&ctx, json!({"hello": "v2"})).await?;
    assert_eq!(tool_out["bundle_id"], "hya/probe");
    assert_eq!(tool_out["written_version"], 1);
    assert_eq!(tool_out["read_value"], json!({"hello": "v2"}));
    assert_eq!(tool_out["budget_secs"], 42);
    assert_eq!(tool_out["parent_session"], parent.to_string());

    // Rewriter execution across runtime bridge
    let projection = Projection::default();
    let model = ModelRef::new("dev/echo");
    let rewrite_ctx = RewriteCtx {
        session,
        message: MessageId::new(),
        model: &model,
        projection: &projection,
        window: None,
        overhead_tokens: 0,
        pressure: None,
        workdir: &ctx.workdir,
        token_accounting: hya_proto::context_tokens::TokenAccountingMode::Auto,
        log: &DummySessionLog,
        transcript: &DummyTranscript,
        models: Some(&DummyModelHost),
        hooks: Some(&DummyCompactionHooks),
    };
    assert!(!regs.rewriters[0].before_round(rewrite_ctx).await?);
    assert!(regs.rewriters[0].rewrite_now(rewrite_ctx).await?);

    // NativeService lifecycle
    assert!(!regs.services[0].health().await.healthy);
    regs.services[0].start(Arc::clone(&runtime)).await?;
    assert!(regs.services[0].health().await.healthy);
    regs.services[0].stop().await?;
    assert!(!regs.services[0].health().await.healthy);

    // NativeHook dispatch
    let veto = regs.hooks[0]
        .tool_execute_before(NativeToolBeforeInput {
            session,
            message: MessageId::new(),
            call: ToolCallId::new(),
            tool: "blocked_tool".to_string(),
            input: json!({}),
        })
        .await?;
    assert!(matches!(veto, NativeToolBeforeOutcome::Veto { .. }));

    let vis = regs.hooks[0]
        .tool_visibility(ToolVisibilityInput {
            session,
            agent: None,
            candidate_tools: vec!["read".to_string(), "edit".to_string()],
            interactive: true,
            depth: 0,
        })
        .await?;
    assert_eq!(
        vis,
        ToolVisibilityOutcome::Hide {
            tools: vec!["edit".to_string()]
        }
    );

    let comp = regs.hooks[0]
        .compaction_before(NativeCompactionBeforeInput {
            session,
            trigger: NativeCompactionTrigger::Proactive,
            messages_token_estimate: 1000,
        })
        .await?;
    assert!(matches!(comp, NativeCompactionDecision::Replace { .. }));

    // Every CHR-43 lifecycle point crosses the cdylib boundary to the bundle's
    // implementation, not the trait default.
    let hook = &regs.hooks[0];
    let permit = hook
        .model_stream_permit(hya_runtime_abi::NativeStreamPermitInput {
            session,
            root: parent,
            depth: 2,
        })
        .await?;
    assert!(permit.is_some());
    assert!(
        hook.turn_stop(hya_runtime_abi::NativeTurnStopInput {
            session,
            cause: hya_proto::FinishCause::UserCancel,
        })
        .await?
    );
    assert!(
        hook.turn_stop(hya_runtime_abi::NativeTurnStopInput {
            session,
            cause: hya_proto::FinishCause::Archived,
        })
        .await
        .is_err()
    );
    assert!(matches!(
        hook.session_close(hya_runtime_abi::NativeSessionCloseInput { session })
        .await,
        Err(HostError::PermissionDenied(message)) if message == format!("probe refuses {session}")
    ));
    assert_eq!(
        hook.headless_run(hya_runtime_abi::NativeHeadlessRunInput {
            session,
            phase: hya_runtime_abi::HeadlessRunPhase::Start,
        })
        .await?
        .as_deref(),
        Some("probe Start")
    );
    assert_eq!(
        hook.session_restore(hya_runtime_abi::NativeSessionRestoreInput { session })
            .await?,
        Some(format!("restore {session}"))
    );
    assert_eq!(
        hook.runtime_restored().await,
        Err(HostError::Unavailable("probe restored".into()))
    );
    // A synchronous observer runs inside the bundle's runtime bridge too.
    hook.on_event(&Envelope {
        seq: EventSeq(1),
        ts_millis: 1,
        event: Event::SessionMetadataSet {
            session,
            metadata: json!({}),
        },
    });
    assert_eq!(
        regs.projection_reducers[0].observed_bundles(),
        ["hya/observed"]
    );
    assert!(regs.tools[0].ends_turn());
    assert_eq!(
        regs.tools[0].notices(&json!({"more": true})),
        hya_tool::Notices::NotInRound
    );
    assert_eq!(
        regs.tools[0].notices(&json!({})),
        hya_tool::Notices::NotInResult
    );

    // NativeBundleApiHandler
    let api_reply = regs.api_handlers[0]
        .handle(NativeBundleApiRequest {
            api: "ping".to_string(),
            method: hya_bundle::ApiMethod::Post,
            scope: hya_bundle::ApiScope::Global,
            path: "/ping".to_string(),
            path_params: BTreeMap::new(),
            query: BTreeMap::new(),
            body: json!({"n": 7}),
            session: None,
        })
        .await?;
    assert_eq!(api_reply.status, 200);
    assert_eq!(api_reply.body["echo"], json!({"n": 7}));

    // ProjectionReducer
    let mut ext_state = regs.projection_reducers[0].initial_state();
    regs.projection_reducers[0].apply(
        &mut ext_state,
        &ExtensionEventContext {
            session,
            seq: EventSeq(1),
            ts_millis: 10,
            bundle: "hya/probe".to_string(),
            kind: "started".to_string(),
            payload: Value::Null,
        },
    )?;
    assert_eq!(ext_state, json!({"count": 1, "kinds": ["started"]}));

    // UriSchemaHandler
    assert_eq!(
        regs.uri_schema_handlers[0].description(),
        "fixture channels"
    );
    let uri_ctx = UriResolveCtx {
        session: Some(session),
        actor_claim: None,
        workdir: &ctx.workdir,
        runtime: Some(runtime.as_ref()),
    };
    let read_res = regs.uri_schema_handlers[0]
        .read(uri_ctx, "channel://main")
        .await?;
    assert_eq!(read_res.body, "resolved:channel://main:runtime=true");

    let write_res = regs.uri_schema_handlers[0]
        .write(
            UriResolveCtx {
                session: Some(session),
                actor_claim: None,
                workdir: &ctx.workdir,
                runtime: Some(runtime.as_ref()),
            },
            "channel://main",
            "hello",
        )
        .await?;
    assert_eq!(write_res["bytes"], 5);

    // NativeDriver
    let report = regs.drivers[0]
        .run(
            Arc::clone(&runtime),
            DriverRequest {
                session,
                agent: None,
                model: None,
                workdir: std::env::temp_dir(),
                args: serde_json::json!({ "prompt": "ship v2" }),
            },
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(report.stdout, "goal-turn: ship v2");
    assert_eq!(report.exit_code, 0);

    // Verify registration error propagation from cdylib without panicking.
    let err = load_v2_from_path("hya/fail-register", &lib_path, runtime)
        .err()
        .ok_or("expected RegistrationFailed error")?;
    assert!(matches!(err, AbiError::RegistrationFailed { .. }));

    // Ensure ToolSchema is valid
    let _schema: ToolSchema = regs.tools[0].schema();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn loads_provider_kind_and_bridges_auth_flow_login() -> Result<(), Box<dyn std::error::Error>>
{
    let lib_path = find_example_cdylib("test_v2_bundle")?;
    let runtime: Arc<dyn HostRuntime> = Arc::new(MockHostRuntime::default());
    let regs = load_v2_from_path("hya/probe-provider", &lib_path, runtime)?;
    let [entry] = regs.providers.as_slice() else {
        return Err(format!("expected one provider kind, got {}", regs.providers.len()).into());
    };
    assert_eq!(entry.protocol.kind(), "probe-kind");
    let flow = entry.auth_flow.as_ref().ok_or("expected an auth flow")?;
    assert_eq!(flow.oauth_type(), "probe-oauth");
    assert_eq!(flow.default_base_url(), "https://probe.invalid/v1");
    assert!(!flow.supports_loopback());

    // Both async calls sleep on the bundle's Tokio timer, so they only
    // complete when the adapter enters the bundle runtime on every poll.
    let http: Arc<dyn hya_provider::OAuthHttpClient> =
        Arc::new(hya_provider::ReqwestOAuthHttpClient::new()?);
    let credential = flow
        .login(
            OAuthLoginRequest {
                loopback: true,
                browser: None,
                timeout: std::time::Duration::from_secs(5),
            },
            Arc::clone(&http),
        )
        .await?;
    assert_eq!(credential.oauth_type, "probe-oauth");
    assert_eq!(credential.access_token, "access-loopback-true");
    let refresh = flow
        .refresh(&credential, http)
        .await
        .err()
        .ok_or("expected refresh to need a login")?;
    assert!(
        matches!(&refresh, OAuthError::NeedsLogin { oauth_type, .. } if oauth_type == "probe-oauth"),
        "{refresh}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn cdylib_v2_digest_mismatch_is_rejected_without_calling_register()
-> Result<(), Box<dyn std::error::Error>> {
    let wrong_path = find_example_cdylib("wrong_abi_v2_bundle")?;
    let runtime: Arc<dyn HostRuntime> = Arc::new(MockHostRuntime::default());
    let err = load_v2_from_path("hya/wrong", &wrong_path, runtime)
        .err()
        .ok_or("expected DigestMismatch error")?;
    assert_eq!(
        err,
        AbiError::DigestMismatch {
            bundle: "hya/wrong".to_string()
        }
    );
    Ok(())
}

#[test]
fn a_missing_or_unknown_bundle_fails_to_load_cleanly() -> Result<(), Box<dyn std::error::Error>> {
    let runtime: Arc<dyn HostRuntime> = Arc::new(MockHostRuntime::default());
    let missing_err = load_v2("hya/missing-bundle", Arc::clone(&runtime))
        .err()
        .ok_or("expected DisabledOrMissing error for absent bundle")?;
    assert!(matches!(missing_err, AbiError::DisabledOrMissing { .. }));

    Ok(())
}

#[cfg(unix)]
#[test]
fn missing_native_bundle_library_fails_startup_load() -> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "HYA_TEST_MISSING_NATIVE_LIBRARY_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let bundle = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
            "missing-library",
            vec![hya_bundle::SourceFile::new(
                "bundle.yaml",
                "kind: Bundle\nschema_version: 2\nidentity: { id: hya/fixture-missing, version: 1.0.0, publisher: fixture }\n",
            )],
        ))?;
        let Err(error) = hya_tool_loader::load_native_bundle(
            &ToolRegistry::default(),
            &bundle.bundles()[0],
            Arc::new(hya_tool_loader::MinimalHostRuntime::empty()),
        ) else {
            panic!("startup must return a bundle load error");
        };
        // A missing library is told apart from a library that fails to load.
        assert!(
            matches!(
                &error,
                LoadError::Library { bundle, error: AbiError::DisabledOrMissing { .. } }
                    if bundle == "hya/fixture-missing"
            ),
            "{error}"
        );
        return Ok(());
    }

    // A fresh process with no adjacent libraries cannot reuse the loader cache.
    let exe = std::env::current_exe()?;
    let dir = exe.with_file_name(format!("missing-native-library-{}", SessionId::new()));
    std::fs::create_dir(&dir)?;
    let child = dir.join("fixture");
    let result = std::fs::hard_link(exe, &child).and_then(|()| {
        std::process::Command::new(child)
            .args([
                "--exact",
                "missing_native_bundle_library_fails_startup_load",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
    });
    std::fs::remove_dir_all(dir)?;
    let output = result?;
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    Ok(())
}

/// A packaged bundle around the `test_v2_bundle` library (which exports
/// `v2_probe`), declaring one tool `id` with `descriptor`.
fn probe_package(
    id: &str,
    descriptor: &str,
) -> Result<hya_bundle::PreparedCatalog, Box<dyn std::error::Error>> {
    use hya_bundle::{BundleSource, SourceFile};
    let library = std::fs::read(find_example_cdylib("test_v2_bundle")?)?;
    let manifest = format!(
        "kind: Bundle
schema_version: 2
identity: {{ id: acme/probe, version: 1.0.0, publisher: acme }}
runtime:
  kind: native
  abi_version: 2
  library: native/libprobe.so
  # The fixture library also registers a provider kind.
  capabilities: [tools, providers]
resources:
  tools:
    - {{ id: {id}, path: tools/{id}.json }}
"
    );
    Ok(hya_bundle_prepare::prepare_package(BundleSource::new(
        "acme-probe",
        vec![
            SourceFile::new("bundle.yaml", manifest.as_bytes().to_vec()),
            SourceFile::new(format!("tools/{id}.json"), descriptor.as_bytes().to_vec()),
            SourceFile::new("native/libprobe.so", library),
        ],
    ))?)
}

#[cfg(unix)]
#[test]
fn installed_bundle_registers_its_descriptor_metadata_through_the_one_path()
-> Result<(), Box<dyn std::error::Error>> {
    let catalog = probe_package(
        "v2_probe",
        r#"{ "schema_version": 2, "name": "v2_probe", "description": "Probe.",
             "permission": "read_only", "prompt_hint": "probe the host", "protected": true,
             "aliases": [{ "name": "probe", "visibility": "hidden" }],
             "view": { "inject": "always" }, "entrypoint": { "native": "v2_probe" } }"#,
    )?;
    let [bundle] = catalog.bundles() else {
        return Err("one bundle".into());
    };
    let runtime: Arc<dyn HostRuntime> = Arc::new(MockHostRuntime::default());
    let registry = hya_tool::ToolRegistry::default();
    let regs =
        hya_tool_loader::load_installed_native_bundle(&registry, bundle, Arc::clone(&runtime))?;
    assert!(regs.tools.is_empty(), "tools go to the registry");
    assert!(!regs.drivers.is_empty());

    let snapshot = registry.snapshot();
    assert_eq!(
        registry.builtin_bundle_origin("v2_probe"),
        Some("acme/probe")
    );
    assert_eq!(
        registry
            .resolve("probe")
            .map(|resolved| resolved.permission),
        Some(hya_tool::ToolPermission::ReadOnly)
    );
    assert_eq!(snapshot.prompt_line("v2_probe"), Some("probe the host"));
    assert!(snapshot.is_protected("v2_probe"));
    assert!(snapshot.view_flags("v2_probe").inject.is_some());
    assert!(
        registry
            .schemas()
            .iter()
            .all(|schema| schema.name.as_str() != "probe"),
        "a hidden alias is not advertised"
    );

    // The same bundle again: the name is taken and neither side overrides.
    let error = hya_tool_loader::load_installed_native_bundle(&registry, bundle, runtime)
        .err()
        .ok_or("a second load must fail")?;
    assert!(
        error.to_string().contains("exactly one must declare"),
        "{error}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn library_tools_must_equal_the_declared_tools() -> Result<(), Box<dyn std::error::Error>> {
    let catalog = probe_package(
        "other_tool",
        r#"{ "name": "other_tool", "description": "Not exported.", "entrypoint": { "native": "other_tool" } }"#,
    )?;
    let [bundle] = catalog.bundles() else {
        return Err("one bundle".into());
    };
    let error = hya_tool_loader::load_installed_native_bundle(
        &hya_tool::ToolRegistry::default(),
        bundle,
        Arc::new(MockHostRuntime::default()),
    )
    .err()
    .ok_or("a mismatched declaration must fail")?
    .to_string();
    assert!(
        error.contains("other_tool") && error.contains("v2_probe"),
        "{error}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn dlopen_cache_reloads_when_library_is_replaced_in_place() -> Result<(), Box<dyn std::error::Error>>
{
    let good = std::fs::read(find_example_cdylib("test_v2_bundle")?)?;
    let bad = std::fs::read(find_example_cdylib("wrong_abi_v2_bundle")?)?;
    let dir = std::env::temp_dir().join(format!("hya-dlopen-cache-{}", SessionId::new()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("libreplaceable.so");

    let write_atomic = |bytes: &[u8]| -> std::io::Result<()> {
        let tmp = dir.join(format!("tmp-{}", SessionId::new()));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &path)
    };

    // 1. Load valid library at `path`.
    write_atomic(&good)?;
    let regs = load_v2_from_path(
        "acme/replaceable",
        &path,
        Arc::new(MockHostRuntime::default()),
    )?;
    assert!(!regs.tools.is_empty());

    // 2. Replace the file at the exact same canonical path with a wrong-ABI library:
    // the `(canonical_path, content_digest)` cache must NOT serve the stale handle.
    write_atomic(&bad)?;
    let err = load_v2_from_path(
        "acme/replaceable",
        &path,
        Arc::new(MockHostRuntime::default()),
    )
    .err()
    .ok_or("replacing library with mismatched ABI must fail")?;
    assert!(
        matches!(err, AbiError::DigestMismatch { .. }),
        "expected DigestMismatch after in-place replacement, got {err:?}"
    );

    // 3. Replace back with valid bytes: loads cleanly again.
    write_atomic(&good)?;
    let regs2 = load_v2_from_path(
        "acme/replaceable",
        &path,
        Arc::new(MockHostRuntime::default()),
    )?;
    assert!(!regs2.tools.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(unix)]
#[allow(clippy::unwrap_used)]
mod v3_coexistence {
    use super::*;

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/build_v3.rs"
    ));

    #[test]
    fn loads_v2_and_v3_in_the_same_process() {
        use hya_bundle::{BundleSource, SourceFile};

        let v2 = find_example_cdylib("test_v2_bundle").unwrap();
        let v2 = load_v2_from_path("hya/probe", &v2, hya_tool_loader::noop_host_runtime()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let v3 = hya_bundle_prepare::prepare_package(BundleSource::new(
            "coexistence",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    "kind: Bundle\nschema_version: 2\nidentity: { id: acme/v3-demo, version: 1.0.0, publisher: acme }\nruntime: { kind: native, abi_version: 3, library: libfixture.so, optional_interfaces: [{ interface_id: 6, min_revision: 2 }] }\n",
                ),
                SourceFile::new("libfixture.so", compile_v3_fixture(dir.path(), 0)),
            ],
        )).unwrap();
        let loaded = hya_tool_loader::load_bundle_v3(&v3.bundles()[0]).unwrap();
        assert_eq!(loaded.registrations.len(), 2);
        assert_eq!(v2.tools.len(), 1);
    }
}
