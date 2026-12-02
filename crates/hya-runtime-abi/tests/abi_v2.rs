//! Unit and FFI tests for `hya-runtime-abi`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hya_proto::bundle::{Bundle, BundleIdentity, PreparedAgent};
use hya_proto::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishReason, Message, ModelRef, ProjectId,
    Projection, SessionId, ToolName, ToolSchema,
};
use hya_runtime_abi::{
    ABI_VERSION_V2, AbiError, BundleApiInvocation, BundleApiResult, BundleCatalogSummary,
    BundleClaimLease, BundleClaimRequest, BundleStateEntry, DriverReport, DriverRequest,
    ExtensionEntry, ExtensionEventContext, ExtensionKind, HookPoint, HostBundleStorage,
    HostCatalogReader, HostError, HostEventBus, HostExtensionRegistry, HostModelCaller,
    HostRuntime, HostSessionStore, HostTurnRunner, ModelCallRequest, ModelCallResponse,
    ModelStreamChunk, ModelWindowInfo, NativeAbiV2, NativeApiEndpoint, NativeBundleApiHandler,
    NativeBundleApiReply, NativeBundleApiRequest, NativeDriver, NativeHook, NativePluginContext,
    NativeRegistrations, NativeService, NativeToolBeforeInput, NativeToolBeforeOutcome,
    ProjectionReducer, ServiceHealth, SessionListFilter, SessionSummaryMeta, TurnOutcome,
    TurnSpawnRequest, TurnStart, TurnStartRequest, TurnStatus, UriContent, UriResolveCtx,
    UriSchemaHandler, abi_digest_v2, export_native_bundle_v2,
};
use hya_tool::{AgentDef, SkillCatalogEntry, Tool, ToolCtx, ToolError};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct InMemoryHostRuntime {
    states: Mutex<HashMap<(String, String, String), BundleStateEntry>>,
    claims: Mutex<HashMap<(String, String), BundleClaimLease>>,
    events: Mutex<Vec<Envelope>>,
    turns_run: Mutex<Vec<String>>,
    bus: InMemoryBus,
}

struct InMemoryBus {
    tx: broadcast::Sender<Envelope>,
}

impl Default for InMemoryBus {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(64);
        Self { tx }
    }
}

#[async_trait]
impl HostSessionStore for InMemoryHostRuntime {
    async fn session_exists(&self, _session: SessionId) -> Result<bool, HostError> {
        Ok(true)
    }

    async fn read_events(
        &self,
        session: SessionId,
        _after_seq: Option<EventSeq>,
        _limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        let events = self
            .events
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        Ok(events
            .iter()
            .filter(|env| env.event.session() == Some(session))
            .cloned()
            .collect())
    }

    async fn append_events(
        &self,
        _session: SessionId,
        _claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        let mut stored = self
            .events
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        let mut out = Vec::new();
        for event in events {
            let seq = EventSeq(u64::try_from(stored.len()).unwrap_or(u64::MAX) + 1);
            let env = Envelope {
                seq,
                ts_millis: 1_700_000_000_000,
                event,
            };
            stored.push(env.clone());
            out.push(env);
        }
        Ok(out)
    }

    async fn append_extension_event(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        _claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        let mut stored = self
            .events
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        let seq = EventSeq(u64::try_from(stored.len()).unwrap_or(u64::MAX) + 1);
        let env = Envelope {
            seq,
            ts_millis: 1_700_000_000_000,
            event: Event::SessionMetadataSet {
                session,
                metadata: json!({ "bundle": bundle, "kind": kind, "payload": payload }),
            },
        };
        stored.push(env.clone());
        Ok(env)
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
        session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        Ok(Some(SessionSummaryMeta {
            session,
            parent: None,
            agent: Some(AgentName::new("build")),
            model: Some(ModelRef::new("dev/echo")),
            workdir: Some("/tmp".to_string()),
            title: Some("test".to_string()),
            project: None::<ProjectId>,
            archived: false,
            metadata: Value::Null,
            event_count: 0,
        }))
    }

    async fn list_sessions(
        &self,
        _filter: SessionListFilter,
    ) -> Result<Vec<SessionSummaryMeta>, HostError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl HostBundleStorage for InMemoryHostRuntime {
    async fn get_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        let states = self
            .states
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        Ok(states
            .get(&(bundle.to_string(), scope.to_string(), key.to_string()))
            .cloned())
    }

    async fn put_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: Value,
        expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        let mut states = self
            .states
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        let map_key = (bundle.to_string(), scope.to_string(), key.to_string());
        let current_version = states.get(&map_key).map_or(0, |entry| entry.version);
        if let Some(expected) = expected_version
            && expected != current_version
        {
            return Err(HostError::Conflict(format!(
                "expected version {expected}, found {current_version}"
            )));
        }
        let entry = BundleStateEntry {
            bundle: bundle.to_string(),
            scope: scope.to_string(),
            key: key.to_string(),
            value,
            version: current_version + 1,
            updated_at_millis: 1_700_000_000_000,
        };
        states.insert(map_key, entry.clone());
        Ok(entry)
    }

    async fn delete_state(&self, bundle: &str, scope: &str, key: &str) -> Result<bool, HostError> {
        let mut states = self
            .states
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        Ok(states
            .remove(&(bundle.to_string(), scope.to_string(), key.to_string()))
            .is_some())
    }

    async fn list_state(
        &self,
        bundle: &str,
        scope: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<BundleStateEntry>, HostError> {
        let states = self
            .states
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        Ok(states
            .iter()
            .filter(|((b, s, k), _)| {
                b == bundle && s == scope && prefix.is_none_or(|p| k.starts_with(p))
            })
            .map(|(_, entry)| entry.clone())
            .collect())
    }

    async fn acquire_claim(
        &self,
        request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        let mut claims = self
            .claims
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        let key = (request.bundle.clone(), request.resource_key.clone());
        let next_epoch = claims.get(&key).map_or(1, |c| c.epoch + 1);
        let lease = BundleClaimLease {
            bundle: request.bundle,
            resource_key: request.resource_key,
            owner_id: request.owner_id,
            epoch: next_epoch,
            expires_at_millis: 1_700_000_000_000 + i64::try_from(request.ttl_millis).unwrap_or(0),
            metadata: request.metadata,
        };
        claims.insert(key, lease.clone());
        Ok(lease)
    }

    async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        let mut claims = self
            .claims
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        let key = (lease.bundle.clone(), lease.resource_key.clone());
        let Some(existing) = claims.get_mut(&key) else {
            return Err(HostError::StaleClaim("claim does not exist".to_string()));
        };
        if existing.epoch != lease.epoch || existing.owner_id != lease.owner_id {
            return Err(HostError::StaleClaim("claim epoch mismatch".to_string()));
        }
        existing.expires_at_millis += i64::try_from(ttl_millis).unwrap_or(0);
        Ok(existing.clone())
    }

    async fn release_claim(&self, lease: &BundleClaimLease) -> Result<(), HostError> {
        let mut claims = self
            .claims
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        let key = (lease.bundle.clone(), lease.resource_key.clone());
        let Some(existing) = claims.get(&key) else {
            return Err(HostError::StaleClaim("claim does not exist".to_string()));
        };
        if existing.epoch != lease.epoch || existing.owner_id != lease.owner_id {
            return Err(HostError::StaleClaim("claim epoch mismatch".to_string()));
        }
        claims.remove(&key);
        Ok(())
    }

    async fn read_claim(
        &self,
        bundle: &str,
        resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        let claims = self
            .claims
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?;
        Ok(claims
            .get(&(bundle.to_string(), resource_key.to_string()))
            .cloned())
    }
}

#[async_trait]
impl HostTurnRunner for InMemoryHostRuntime {
    async fn spawn_session(&self, _request: TurnSpawnRequest) -> Result<SessionId, HostError> {
        Ok(SessionId::new())
    }

    async fn run_turn(
        &self,
        request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        self.turns_run
            .lock()
            .map_err(|e| HostError::Internal(e.to_string()))?
            .push(request.prompt.clone().unwrap_or_default());
        Ok(TurnOutcome {
            session: request.session,
            message_id: None,
            finish_reason: Some(FinishReason::Stop),
            output_text: format!("ran: {}", request.prompt.unwrap_or_default()),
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
            output_text: format!("spawned: {}", request.prompt),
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
        Ok(true)
    }

    async fn turn_status(&self, _session: SessionId) -> Result<TurnStatus, HostError> {
        Ok(TurnStatus::Idle)
    }
}

#[async_trait]
impl HostModelCaller for InMemoryHostRuntime {
    async fn complete(
        &self,
        request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError> {
        Ok(ModelCallResponse {
            model: request.model.unwrap_or_else(|| ModelRef::new("dev/echo")),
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
        let (tx, rx) = mpsc::channel(4);
        let _ = tx
            .send(Ok(ModelStreamChunk::TextDelta("hi".to_string())))
            .await;
        let _ = tx
            .send(Ok(ModelStreamChunk::Finished(FinishReason::Stop)))
            .await;
        Ok(rx)
    }

    async fn compact_window(
        &self,
        _model: &ModelRef,
        _messages: &[Message],
    ) -> Result<Option<String>, HostError> {
        Ok(Some("compacted".to_string()))
    }

    async fn model_window(&self, _model: &ModelRef) -> Result<Option<ModelWindowInfo>, HostError> {
        Ok(Some(ModelWindowInfo {
            max_context: 128_000,
            usage_reporting: true,
            sends_tool_images: false,
        }))
    }
}

#[async_trait]
impl HostEventBus for InMemoryHostRuntime {
    fn publish(&self, envelope: Envelope) -> Result<(), HostError> {
        let _ = self.bus.tx.send(envelope);
        Ok(())
    }

    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.bus.tx.subscribe())
    }

    async fn publish_extension(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
    ) -> Result<(), HostError> {
        let env = Envelope {
            seq: EventSeq(0),
            ts_millis: 1_700_000_000_000,
            event: Event::SessionMetadataSet {
                session,
                metadata: json!({ "bundle": bundle, "kind": kind, "payload": payload }),
            },
        };
        let _ = self.bus.tx.send(env);
        Ok(())
    }
}

#[async_trait]
impl HostCatalogReader for InMemoryHostRuntime {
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
                id: "hya/test".to_string(),
                version: "0.51.0".to_string(),
                publisher: "hya".to_string(),
            },
            enabled: true,
            description: Some("test bundle".to_string()),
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
impl HostExtensionRegistry for InMemoryHostRuntime {
    async fn list_extensions(
        &self,
        _kind: Option<ExtensionKind>,
    ) -> Result<Vec<ExtensionEntry>, HostError> {
        Ok(Vec::new())
    }

    async fn has_bundle(&self, bundle_id: &str) -> Result<bool, HostError> {
        Ok(bundle_id == "hya/test")
    }

    async fn invoke_bundle_api(
        &self,
        _call: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        Ok(BundleApiResult {
            status: 200,
            body: json!({ "ok": true }),
        })
    }

    async fn invoke_tool(
        &self,
        _session: Option<SessionId>,
        tool_name: &str,
        input: Value,
        _cancel: CancellationToken,
    ) -> Result<Value, HostError> {
        Ok(json!({ "tool": tool_name, "input": input }))
    }
}

impl HostRuntime for InMemoryHostRuntime {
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

struct MacroTool;

#[async_trait]
impl Tool for MacroTool {
    fn name(&self) -> &str {
        "macro_tool"
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new("macro_tool"),
            description: "macro test tool".to_string(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }
    }

    async fn execute(&self, _ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
        Ok(input)
    }
}

struct MacroHook;

#[async_trait]
impl NativeHook for MacroHook {
    fn id(&self) -> &str {
        "macro-hook"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteBefore]
    }

    async fn tool_execute_before(
        &self,
        input: NativeToolBeforeInput,
    ) -> Result<NativeToolBeforeOutcome, HostError> {
        Ok(NativeToolBeforeOutcome::Continue { input: input.input })
    }
}

struct MacroService;

#[async_trait]
impl NativeService for MacroService {
    fn id(&self) -> &str {
        "macro-svc"
    }

    async fn start(&self, _runtime: Arc<dyn HostRuntime>) -> Result<(), HostError> {
        Ok(())
    }

    async fn stop(&self) -> Result<(), HostError> {
        Ok(())
    }

    async fn health(&self) -> ServiceHealth {
        ServiceHealth::healthy("ok")
    }
}

struct MacroApi;

#[async_trait]
impl NativeBundleApiHandler for MacroApi {
    fn id(&self) -> &str {
        "macro-api"
    }

    fn endpoints(&self) -> &[NativeApiEndpoint] {
        &[]
    }

    async fn handle(
        &self,
        _request: NativeBundleApiRequest,
    ) -> Result<NativeBundleApiReply, HostError> {
        Ok(NativeBundleApiReply {
            status: 204,
            body: Value::Null,
        })
    }
}

struct MacroReducer;

impl ProjectionReducer for MacroReducer {
    fn bundle_id(&self) -> &str {
        "hya/macro"
    }

    fn apply(&self, state: &mut Value, event: &ExtensionEventContext) -> Result<(), HostError> {
        *state = json!({ "last_kind": event.kind });
        Ok(())
    }
}

struct MacroUri;

#[async_trait]
impl UriSchemaHandler for MacroUri {
    fn scheme(&self) -> &str {
        "macro"
    }

    fn description(&self) -> &str {
        "macro test resources"
    }

    async fn read(&self, _ctx: UriResolveCtx<'_>, uri: &str) -> Result<UriContent, HostError> {
        Ok(UriContent {
            body: uri.to_string(),
            media_type: "text/plain".to_string(),
            metadata: None,
        })
    }
}

struct MacroDriver;

#[async_trait]
impl NativeDriver for MacroDriver {
    fn name(&self) -> &str {
        "macro-driver"
    }

    async fn run(
        &self,
        _runtime: Arc<dyn HostRuntime>,
        request: DriverRequest,
        _cancel: CancellationToken,
    ) -> Result<DriverReport, HostError> {
        Ok(DriverReport {
            stdout: request.args.to_string(),
            ..DriverReport::default()
        })
    }
}

export_native_bundle_v2!(|ctx, out| {
    if ctx.bundle_id() == "hya/reject" {
        return Err(HostError::InvalidInput("rejected".to_string()));
    }
    out.tools.push(Arc::new(MacroTool));
    out.hooks.push(Arc::new(MacroHook));
    out.services.push(Arc::new(MacroService));
    out.api_handlers.push(Arc::new(MacroApi));
    out.projection_reducers.push(Arc::new(MacroReducer));
    out.uri_schema_handlers.push(Arc::new(MacroUri));
    out.drivers.push(Arc::new(MacroDriver));
    Ok::<(), HostError>(())
});

#[test]
fn abi_digest_v2_is_deterministic() {
    let d1 = abi_digest_v2();
    let d2 = abi_digest_v2();
    assert_eq!(d1, d2);
    assert_ne!(d1, [0_u8; 32]);

    let descriptor = NativeAbiV2::current();
    assert_eq!(descriptor.version, ABI_VERSION_V2);
    assert_eq!(descriptor.digest, d1);
}

#[test]
fn ffi_export_macro_round_trip_and_error_handling() {
    let mut actual = [0_u8; 32];
    // SAFETY: `actual` has 32 writable bytes.
    unsafe { hya_native_abi_v2(actual.as_mut_ptr()) };
    assert_eq!(actual, abi_digest_v2());

    let runtime: Arc<dyn HostRuntime> = Arc::new(InMemoryHostRuntime::default());
    let ctx = NativePluginContext::new("hya/macro", Arc::clone(&runtime));
    assert_eq!(ctx.bundle_id(), "hya/macro");
    let mut regs = NativeRegistrations::new();
    assert!(regs.is_empty());
    let mut err: Option<String> = None;
    // SAFETY: all pointers are live and match ABI v2.
    let rc = unsafe { hya_native_register_v2(&ctx, &mut regs, &mut err) };
    assert_eq!(rc, 0);
    assert!(err.is_none());
    assert!(!regs.is_empty());
    assert_eq!(regs.tools.len(), 1);
    assert_eq!(regs.hooks.len(), 1);
    assert_eq!(regs.services.len(), 1);
    assert_eq!(regs.api_handlers.len(), 1);
    assert_eq!(regs.projection_reducers.len(), 1);
    assert_eq!(regs.uri_schema_handlers.len(), 1);
    assert_eq!(regs.drivers.len(), 1);

    let mut second = NativeRegistrations::new();
    second.extend(regs);
    assert_eq!(second.tools.len(), 1);

    // Rejection path propagates diagnostic without panicking.
    let reject_ctx = NativePluginContext::new("hya/reject", runtime);
    let mut reject_regs = NativeRegistrations::new();
    let mut reject_err: Option<String> = None;
    // SAFETY: valid pointers.
    let rc = unsafe { hya_native_register_v2(&reject_ctx, &mut reject_regs, &mut reject_err) };
    assert_eq!(rc, 1);
    assert!(
        reject_err
            .as_deref()
            .is_some_and(|m| m.contains("rejected"))
    );

    // Null pointer guard returns -1 cleanly.
    let mut null_err: Option<String> = None;
    // SAFETY: testing null pointer validation.
    let rc = unsafe { hya_native_register_v2(std::ptr::null(), &mut reject_regs, &mut null_err) };
    assert_eq!(rc, -1);
    assert!(null_err.is_some());
}

#[tokio::test]
async fn host_runtime_subtraits_and_extension_traits_dispatch_cleanly()
-> Result<(), Box<dyn std::error::Error>> {
    let runtime: Arc<dyn HostRuntime> = Arc::new(InMemoryHostRuntime::default());
    let session = SessionId::new();

    // HostBundleStorage KV + CAS + Claim lifecycle
    let entry = runtime
        .bundle_storage()
        .put_state("hya/test", "global", "k1", json!({"n": 1}), None)
        .await?;
    assert_eq!(entry.version, 1);
    let conflict = runtime
        .bundle_storage()
        .put_state("hya/test", "global", "k1", json!({"n": 2}), Some(99))
        .await;
    assert!(matches!(conflict, Err(HostError::Conflict(_))));
    let lease = runtime
        .bundle_storage()
        .acquire_claim(BundleClaimRequest {
            bundle: "hya/test".to_string(),
            resource_key: "actor:main".to_string(),
            owner_id: "worker-1".to_string(),
            ttl_millis: 5_000,
            metadata: Value::Null,
        })
        .await?;
    assert_eq!(lease.epoch, 1);
    let renewed = runtime.bundle_storage().renew_claim(&lease, 5_000).await?;
    assert_eq!(renewed.epoch, 1);
    runtime.bundle_storage().release_claim(&renewed).await?;
    assert!(
        runtime
            .bundle_storage()
            .read_claim("hya/test", "actor:main")
            .await?
            .is_none()
    );

    // HostEventBus + HostTurnRunner + HostModelCaller + HostCatalogReader + HostExtensionRegistry
    let mut rx = runtime.event_bus().subscribe()?;
    runtime
        .event_bus()
        .publish_extension(session, "hya/test", "ping", json!({"ok": true}))
        .await?;
    let envelope = rx.recv().await?;
    assert_eq!(envelope.event.session(), Some(session));

    let turn = runtime
        .turn_runner()
        .run_turn(
            TurnStartRequest {
                session,
                prompt: Some("hello".to_string()),
                agent: None,
                model: None,
                system_override: None,
                metadata: None,
                actor_claim: None,
                guidance: None,
                route: None,
                start: TurnStart::Always,
            },
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(turn.output_text, "ran: hello");

    let model_resp = runtime
        .model_caller()
        .complete(
            ModelCallRequest {
                model: None,
                system: None,
                messages: Vec::new(),
                tools: Vec::new(),
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
                json_schema: None,
                purpose: None,
            },
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(model_resp.text, "ok");

    assert!(runtime.extension_registry().has_bundle("hya/test").await?);
    assert_eq!(runtime.catalog_reader().list_bundles().await?.len(), 1);

    // Extension traits
    let mut state = MacroReducer.initial_state();
    MacroReducer.apply(
        &mut state,
        &ExtensionEventContext {
            session,
            seq: EventSeq(1),
            ts_millis: 1,
            bundle: "hya/macro".to_string(),
            kind: "step".to_string(),
            payload: Value::Null,
        },
    )?;
    assert_eq!(state, json!({"last_kind": "step"}));

    let uri_out = MacroUri
        .read(
            UriResolveCtx {
                session: Some(session),
                actor_claim: None,
                workdir: Path::new("."),
                runtime: Some(runtime.as_ref()),
            },
            "macro://item/1",
        )
        .await?;
    assert_eq!(uri_out.body, "macro://item/1");

    let _unused: BTreeMap<String, String> = BTreeMap::new();
    let _abi_err = AbiError::DigestMismatch {
        bundle: "hya/test".to_string(),
    }
    .to_string();
    Ok(())
}

/// Map a Rust `std::any::type_name::<T>()` in `hya_proto` or `hya_bundle` to
/// the `(crate_label, rel_src_path)` expected in `UPSTREAM_ABI_SOURCES`.
fn module_source_for_type<T>(crate_root: &Path) -> (String, String) {
    let full = std::any::type_name::<T>();
    // Strip any generic parameter list before splitting module segments.
    let base = full.split('<').next().unwrap_or(full);
    let segments: Vec<&str> = base.split("::").collect();
    assert!(
        segments.len() >= 3,
        "expected crate::module::Type path, got `{full}`"
    );
    let crate_label = segments[0].replace('_', "-");
    let mod_segments = &segments[1..segments.len() - 1];
    let direct = format!("{}.rs", mod_segments.join("/"));
    let mod_rs = format!("{}/mod.rs", mod_segments.join("/"));
    let src_dir = crate_root.join(&crate_label).join("src");
    let rel = if src_dir.join(&direct).is_file() {
        direct
    } else if src_dir.join(&mod_rs).is_file() {
        mod_rs
    } else {
        panic!(
            "could not locate source file for `{full}` under {}",
            src_dir.display()
        );
    };
    (crate_label, rel)
}

#[test]
fn upstream_abi_sources_cover_every_abi_boundary_type() {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap_or_else(|| panic!("CARGO_MANIFEST_DIR has no parent"));
    let tracked: std::collections::BTreeSet<(&str, &str)> = hya_runtime_abi::UPSTREAM_ABI_SOURCES
        .iter()
        .copied()
        .collect();

    // Every `hya-proto` and `hya-bundle` type crossing Native ABI v2 (directly
    // or transitively inside `Event`, `Envelope`, `Projection`, `Bundle`,
    // `ToolCtx`, or `RewriteCtx`).
    let required = [
        module_source_for_type::<hya_proto::context::ReasoningReplayPolicy>(crates_dir),
        module_source_for_type::<hya_proto::Event>(crates_dir),
        module_source_for_type::<hya_proto::Envelope>(crates_dir),
        module_source_for_type::<hya_proto::SessionId>(crates_dir),
        module_source_for_type::<hya_proto::ActorClaim>(crates_dir),
        module_source_for_type::<hya_proto::EventSeq>(crates_dir),
        module_source_for_type::<hya_proto::Message>(crates_dir),
        module_source_for_type::<hya_proto::Part>(crates_dir),
        module_source_for_type::<hya_proto::FinishReason>(crates_dir),
        module_source_for_type::<hya_proto::FinishCause>(crates_dir),
        module_source_for_type::<hya_proto::TokenUsage>(crates_dir),
        module_source_for_type::<hya_proto::ToolPartState>(crates_dir),
        module_source_for_type::<hya_proto::UsagePurpose>(crates_dir),
        module_source_for_type::<hya_proto::AgentName>(crates_dir),
        module_source_for_type::<hya_proto::ModelRef>(crates_dir),
        module_source_for_type::<hya_proto::ToolName>(crates_dir),
        module_source_for_type::<hya_proto::ToolSchema>(crates_dir),
        module_source_for_type::<hya_proto::ProjectChanges>(crates_dir),
        module_source_for_type::<hya_proto::Projection>(crates_dir),
        module_source_for_type::<hya_proto::SessionProjection>(crates_dir),
        module_source_for_type::<hya_proto::MessageProjection>(crates_dir),
        module_source_for_type::<hya_proto::PartProjection>(crates_dir),
        module_source_for_type::<hya_proto::FileChange>(crates_dir),
        module_source_for_type::<hya_proto::RevertProjection>(crates_dir),
        module_source_for_type::<hya_proto::TodoItem>(crates_dir),
        module_source_for_type::<hya_proto::tokens::TokenAccountingMode>(crates_dir),
        module_source_for_type::<hya_proto::tokens::TokenSource>(crates_dir),
        module_source_for_type::<hya_proto::SessionUsage>(crates_dir),
        module_source_for_type::<hya_proto::MessageUsage>(crates_dir),
        module_source_for_type::<hya_proto::bundle::ApiMethod>(crates_dir),
        module_source_for_type::<hya_proto::bundle::ApiScope>(crates_dir),
        module_source_for_type::<hya_proto::bundle::CliCommand>(crates_dir),
        module_source_for_type::<hya_proto::bundle::Bundle>(crates_dir),
        module_source_for_type::<hya_proto::bundle::BundleIdentity>(crates_dir),
        module_source_for_type::<hya_proto::bundle::PreparedAgent>(crates_dir),
    ];

    for (krate, rel) in required {
        assert!(
            tracked.contains(&(krate.as_str(), rel.as_str())),
            "ABI-crossing module ({krate}, {rel}) is missing from hya-proto/build.rs"
        );
    }
}

#[test]
fn upstream_abi_sources_exclude_non_abi_files_and_classify_all_rs_files()
-> Result<(), Box<dyn std::error::Error>> {
    fn collect_rel_rs(
        root: &Path,
        dir: &Path,
        out: &mut Vec<String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                collect_rel_rs(root, &path, out)?;
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                let rel = path
                    .strip_prefix(root)?
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(rel);
            }
        }
        Ok(())
    }

    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("CARGO_MANIFEST_DIR has no parent")?;
    let tracked: std::collections::BTreeSet<(&str, &str)> = hya_runtime_abi::UPSTREAM_ABI_SOURCES
        .iter()
        .copied()
        .collect();

    // Documented host-only / non-ABI files excluded so edits to them do not
    // invalidate `abi_digest_v2()` or trigger rebuilds of native bundles.
    let non_abi_exclusions: std::collections::BTreeSet<(&str, &str)> = [
        ("hya-proto", "abi_norm.rs"),
        ("hya-proto", "bench.rs"),
        ("hya-proto", "lib.rs"),
        ("hya-proto", "bundle/mod.rs"),
        ("hya-proto", "projection/compaction.rs"),
        ("hya-proto", "projection/extension.rs"),
        ("hya-proto", "projection/helpers.rs"),
        ("hya-proto", "projection/snapshot.rs"),
        ("hya-proto", "projection/tests.rs"),
        ("hya-proto", "title.rs"),
        ("hya-proto", "workspace.rs"),
        ("hya-bundle", "catalog.rs"),
        ("hya-bundle", "catalog_document.rs"),
        ("hya-bundle", "chat_params.rs"),
        ("hya-bundle", "cli_validation.rs"),
        ("hya-bundle", "error.rs"),
        ("hya-bundle", "native_v3.rs"),
        ("hya-bundle", "selection.rs"),
        ("hya-bundle", "hook.rs"),
        ("hya-bundle", "lib.rs"),
        ("hya-bundle", "package.rs"),
        ("hya-bundle", "prepared.rs"),
        ("hya-bundle", "prerequisites.rs"),
        ("hya-bundle", "source.rs"),
    ]
    .into_iter()
    .collect();

    // Verify tracked and excluded sets are strictly disjoint.
    for entry in &non_abi_exclusions {
        assert!(
            !tracked.contains(entry),
            "file {entry:?} is both tracked in UPSTREAM_ABI_SOURCES and listed as non-ABI"
        );
    }

    // Verify every tracked file exists on disk.
    for (krate, rel) in &tracked {
        let full = crates_dir.join(krate).join("src").join(rel);
        assert!(
            full.is_file(),
            "tracked ABI source missing on disk: {}",
            full.display()
        );
    }

    // Verify every `.rs` file in `hya-proto/src` and `hya-bundle/src` is
    // explicitly classified as either ABI-crossing or non-ABI, so a newly added
    // file cannot silently escape ABI digest review.
    for krate in ["hya-proto", "hya-bundle"] {
        let src_dir = crates_dir.join(krate).join("src");
        let mut files = Vec::new();
        collect_rel_rs(&src_dir, &src_dir, &mut files)?;
        files.sort();
        for rel in files {
            let key = (krate, rel.as_str());
            assert!(
                tracked.contains(&key) || non_abi_exclusions.contains(&key),
                "unclassified source file {key:?}: add to hya-proto/build.rs if it defines ABI-crossing types, or document it in non_abi_exclusions"
            );
        }
    }

    // Sanity-check key non-ABI exclusions that frequently change on the host.
    for excluded in [
        ("hya-proto", "bench.rs"),
        ("hya-proto", "projection/tests.rs"),
        ("hya-bundle", "selection.rs"),
        ("hya-bundle", "package.rs"),
        ("hya-bundle", "prepared.rs"),
    ] {
        assert!(!tracked.contains(&excluded));
    }

    Ok(())
}

#[test]
fn abi_identity_does_not_depend_on_the_hya_release_version() {
    let manifest = include_str!("../Cargo.toml");
    let build = include_str!("../build.rs");
    let digest_impl = include_str!("../src/abi.rs");
    for text in [manifest, build, digest_impl] {
        assert!(!text.contains("hya-version"));
        assert!(!text.contains("hya_version"));
        assert!(!text.contains("versions.toml"));
        assert!(!text.contains("CARGO_PKG_VERSION"));
    }
    let digest = hya_runtime_abi::abi_digest_v2_hex();
    assert_eq!(digest.len(), 64);
    assert_eq!(
        hya_runtime_abi::abi_id_v2(),
        format!("v2-{}", &digest[..16])
    );
    let contract = hya_runtime_abi::abi_contract_digest_v2_hex();
    assert_eq!(contract.len(), 64);
    assert!(
        hya_runtime_abi::ABI_SEMVER.starts_with(&format!("{}.", hya_runtime_abi::ABI_VERSION_V2)),
        "ABI_SEMVER `{}` must match major ABI version {}",
        hya_runtime_abi::ABI_SEMVER,
        hya_runtime_abi::ABI_VERSION_V2
    );
    assert!(
        !digest_impl.contains("include_bytes!(\"scoped.rs\")"),
        "host-only scoped.rs must not be hashed into the Native ABI digest"
    );
}

#[test]
fn provider_abi_digest_matches_canonical_proto_normalizer() -> Result<(), Box<dyn std::error::Error>>
{
    use sha2::{Digest as _, Sha256};

    let provider_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("CARGO_MANIFEST_DIR has no parent")?
        .join("hya-provider");
    let mut hash = Sha256::new();
    for rel in [
        "src/lib.rs",
        "src/kinds.rs",
        "src/oauth.rs",
        "src/catalog_discovery.rs",
        "src/compat.rs",
    ] {
        let bytes = std::fs::read(provider_dir.join(rel))?;
        hash.update(rel.as_bytes());
        hash.update([0]);
        hash.update(hya_runtime_abi::hya_proto::abi_norm::normalize_abi_source(
            &bytes,
        ));
        hash.update([0xff]);
    }
    let expected: [u8; 32] = hash.finalize().into();
    assert_eq!(hya_runtime_abi::hya_provider::NATIVE_ABI_DIGEST, expected);
    Ok(())
}
