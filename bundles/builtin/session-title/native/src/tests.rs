#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hya_bundle::{Bundle, PreparedAgent};
use hya_proto::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishReason, Message, MessageId,
    MessageProjection, ModelRef, PartId, PartProjection, Projection, Role, SessionId, TokenUsage,
    UsagePurpose,
};
use hya_runtime_abi::{
    AgentCallOptions, BundleApiInvocation, BundleApiResult, BundleCatalogSummary, BundleClaimLease,
    BundleClaimRequest, BundleStateEntry, ExtensionEntry, ExtensionKind, HostBundleStorage,
    HostCatalogReader, HostError, HostEventBus, HostExtensionRegistry, HostModelCaller,
    HostRuntime, HostSessionStore, HostTurnRunner, ModelCallRequest, ModelCallResponse,
    ModelStreamChunk, ModelWindowInfo, NativeHook, NativeService, SessionListFilter,
    SessionSummaryMeta, TurnOutcome, TurnSpawnRequest, TurnStartRequest, TurnStatus,
};
use hya_tool::{AgentDef, SkillCatalogEntry};
use serde_json::Value;
use tokio::sync::{Notify, broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use super::{TitleService, TitleTrigger};

const TURN_MODEL: &str = "turn/model";
const USAGE: TokenUsage = TokenUsage {
    input: 21,
    output: 8,
    reasoning: 0,
    cache_read: 4,
    cache_write: 1,
    reasoning_unknown: true,
};

/// How the fake model answers a title call.
#[derive(Clone)]
enum Reply {
    Text(&'static str),
    Fail,
    /// Wait for the call's cancellation.
    Hang,
    /// Rename the session to the given title while the call runs, then
    /// answer `Generated`.
    Rename(&'static str),
}

struct FakeHost {
    projections: Mutex<HashMap<SessionId, Projection>>,
    options: Mutex<Option<AgentCallOptions>>,
    reply: Mutex<Reply>,
    usage: Mutex<Option<TokenUsage>>,
    /// Released by the test to let a `Hang`ing call be cancelled.
    entered: Notify,
    reads: Mutex<Vec<SessionId>>,
    requests: Mutex<Vec<ModelCallRequest>>,
    appended: Mutex<Vec<Event>>,
    bus: broadcast::Sender<Envelope>,
}

impl FakeHost {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            projections: Mutex::new(HashMap::new()),
            options: Mutex::new(Some(AgentCallOptions {
                system: Some("You are a title generator.".into()),
                model: None,
                reasoning: None,
            })),
            reply: Mutex::new(Reply::Text("Generated")),
            usage: Mutex::new(None),
            entered: Notify::new(),
            reads: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
            appended: Mutex::new(Vec::new()),
            bus: broadcast::channel(8).0,
        })
    }

    /// A session with `users` user prompts, then the started assistant message.
    fn session(&self, parent: Option<SessionId>, title: Option<&str>, users: usize) -> SessionId {
        let session = SessionId::new();
        let mut projection = Projection::default();
        projection.session.id = Some(session);
        projection.session.parent = parent;
        projection.session.title = title.map(str::to_string);
        for index in 0..users {
            projection
                .session
                .messages
                .push(message(Role::User, &format!("prompt {index}")));
        }
        projection
            .session
            .messages
            .push(message(Role::Assistant, ""));
        self.projections.lock().unwrap().insert(session, projection);
        session
    }

    fn set_title(&self, session: SessionId, title: &str) {
        self.projections
            .lock()
            .unwrap()
            .get_mut(&session)
            .unwrap()
            .session
            .title = Some(title.to_string());
    }

    fn requests(&self) -> Vec<ModelCallRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn appended(&self) -> Vec<Event> {
        self.appended.lock().unwrap().clone()
    }

    fn titles(&self) -> Vec<String> {
        self.appended()
            .into_iter()
            .filter_map(|event| match event {
                Event::SessionTitled { title, .. } => Some(title),
                _ => None,
            })
            .collect()
    }
}

fn message(role: Role, text: &str) -> MessageProjection {
    MessageProjection {
        id: MessageId::new(),
        role,
        agent: None,
        model: None,
        time_created: None,
        time_updated: None,
        config_generation: None,
        last_step_start: None,
        folded_parts: 0,
        finish: None,
        tokens: None,
        usage: None,
        files: Vec::new(),
        agents: Vec::new(),
        parts: vec![PartProjection::Text {
            id: PartId::new(),
            text: text.to_string(),
        }],
        file_changes: Vec::new(),
        cause: None,
        error: None,
    }
}

fn started(session: SessionId, model: Option<&str>) -> Envelope {
    Envelope {
        seq: EventSeq(1),
        ts_millis: 0,
        event: Event::MessageStarted {
            session,
            message: MessageId::new(),
            role: Role::Assistant,
            agent: model.map(|_| AgentName::new("hya-main")),
            model: model.map(ModelRef::new),
        },
    }
}

async fn started_service(host: &Arc<FakeHost>) -> (Arc<TitleService>, TitleTrigger) {
    let service = Arc::new(TitleService::default());
    service
        .start(Arc::clone(host) as Arc<dyn HostRuntime>)
        .await
        .unwrap();
    (Arc::clone(&service), TitleTrigger(service))
}

/// Publish the session's first model `MessageStarted` and wait for its title.
async fn first_turn(service: &TitleService, trigger: &TitleTrigger, session: SessionId) {
    trigger.on_event(&started(session, Some(TURN_MODEL)));
    service.wait_session_idle(session).await.unwrap();
}

#[tokio::test]
async fn titles_root_session_once_on_first_model_turn() {
    let host = FakeHost::new();
    let (service, trigger) = started_service(&host).await;
    let session = host.session(None, Some("Untitled Session_2026-11-28-12-00"), 1);

    first_turn(&service, &trigger, session).await;
    host.set_title(session, "Generated");
    first_turn(&service, &trigger, session).await;

    assert_eq!(host.titles(), ["Generated"]);
    let requests = host.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(
        (
            request.model.as_ref().map(ModelRef::as_str),
            request.system.as_deref(),
            request.temperature,
            request.max_tokens,
            request.purpose,
            request.tools.is_empty(),
        ),
        (
            Some(TURN_MODEL),
            Some("You are a title generator."),
            Some(0.0),
            Some(128),
            Some(UsagePurpose::Title),
            true,
        )
    );
    assert!(matches!(
        &request.messages[..],
        [Message::User { parts, .. }] if matches!(&parts[..], [hya_proto::Part::Text { text, .. }] if text == "prompt 0")
    ));

    // The agent's own model and reasoning win over the turn's model.
    *host.options.lock().unwrap() = Some(AgentCallOptions {
        system: None,
        model: Some(ModelRef::new("title/model")),
        reasoning: Some("low".into()),
    });
    let other = host.session(None, None, 1);
    first_turn(&service, &trigger, other).await;
    let request = &host.requests()[1];
    assert_eq!(
        (
            request.model.as_ref().map(ModelRef::as_str),
            request.reasoning_effort.as_deref()
        ),
        (Some("title/model"), Some("low"))
    );
    assert!(!service.is_session_busy(other));
}

#[tokio::test]
async fn skips_child_shell_first_and_manually_titled_sessions() {
    let host = FakeHost::new();
    let (service, trigger) = started_service(&host).await;
    let root = host.session(None, None, 1);
    let child = host.session(Some(root), None, 1);
    let titled = host.session(None, Some("Roadmap"), 1);
    let second_prompt = host.session(None, None, 2);
    for session in [child, titled, second_prompt] {
        first_turn(&service, &trigger, session).await;
    }
    // A shell turn's message names no model, so it queues nothing.
    trigger.on_event(&started(root, None));
    assert!(!service.is_session_busy(root));

    assert!(host.requests().is_empty());
    assert!(host.appended().is_empty());
}

#[tokio::test]
async fn manual_rename_during_call_wins() {
    let host = FakeHost::new();
    let (service, trigger) = started_service(&host).await;
    let session = host.session(None, None, 1);
    *host.reply.lock().unwrap() = Reply::Rename("Manual");

    first_turn(&service, &trigger, session).await;

    assert_eq!(host.requests().len(), 1);
    assert!(host.titles().is_empty());
}

#[tokio::test]
async fn records_title_usage() {
    let host = FakeHost::new();
    let (service, trigger) = started_service(&host).await;
    let session = host.session(None, None, 1);
    *host.usage.lock().unwrap() = Some(USAGE);

    first_turn(&service, &trigger, session).await;

    let usage: Vec<_> = host
        .appended()
        .into_iter()
        .filter_map(|event| match event {
            Event::UsageRecorded {
                session: billed,
                message,
                step,
                model,
                purpose,
                tokens,
            } => Some((billed, message, step, model, purpose, tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(
        usage,
        [(
            session,
            None,
            None,
            ModelRef::new(TURN_MODEL),
            UsagePurpose::Title,
            USAGE
        )]
    );
    assert_eq!(host.titles(), ["Generated"]);
}

#[tokio::test]
async fn empty_or_failed_reply_leaves_default_title_and_is_not_retried() {
    let host = FakeHost::new();
    let (service, trigger) = started_service(&host).await;
    for reply in [
        Reply::Text(" \n<think>only thinking</think>\n"),
        Reply::Fail,
    ] {
        *host.reply.lock().unwrap() = reply;
        let session = host.session(None, None, 1);
        first_turn(&service, &trigger, session).await;
        assert!(!service.is_session_busy(session));
        // A later model turn on the same one-prompt transcript makes no
        // second attempt.
        first_turn(&service, &trigger, session).await;
    }
    assert_eq!(host.requests().len(), 2);
    assert!(host.appended().is_empty());
}

#[tokio::test]
async fn no_title_agent_means_no_model_call() {
    let host = FakeHost::new();
    let (service, trigger) = started_service(&host).await;
    *host.options.lock().unwrap() = None;
    let session = host.session(None, None, 1);

    first_turn(&service, &trigger, session).await;

    assert!(host.requests().is_empty());
    assert!(host.appended().is_empty());
}

#[tokio::test]
async fn cancel_session_stops_inflight_call_and_wait_session_idle_returns() {
    let host = FakeHost::new();
    let (service, trigger) = started_service(&host).await;
    *host.reply.lock().unwrap() = Reply::Hang;
    let session = host.session(None, None, 1);
    let entered = host.entered.notified();

    trigger.on_event(&started(session, Some(TURN_MODEL)));
    entered.await;
    assert!(service.is_session_busy(session));
    assert!(service.cancel_session(session));
    service.wait_session_idle(session).await.unwrap();

    assert!(!service.is_session_busy(session));
    assert!(host.appended().is_empty());
    // Cancelled for good: a later first turn of it is ignored.
    trigger.on_event(&started(session, Some(TURN_MODEL)));
    assert!(!service.is_session_busy(session));
}

#[tokio::test]
async fn cancel_while_queued_drops_the_session() {
    let host = FakeHost::new();
    let (service, trigger) = started_service(&host).await;
    let session = host.session(None, None, 1);

    // The current-thread test runtime has not run the queued call yet.
    trigger.on_event(&started(session, Some(TURN_MODEL)));
    assert!(service.is_session_busy(session));
    assert!(service.cancel_session(session));
    service.wait_session_idle(session).await.unwrap();

    assert!(host.reads.lock().unwrap().is_empty());
    assert!(host.requests().is_empty());
    assert!(host.appended().is_empty());
    trigger.on_event(&started(session, Some(TURN_MODEL)));
    assert!(!service.is_session_busy(session));
    // An unknown session has nothing to cancel.
    assert!(!service.cancel_session(SessionId::new()));
}

#[tokio::test]
async fn stopped_service_queues_nothing() {
    let host = FakeHost::new();
    let (service, trigger) = started_service(&host).await;
    service.stop().await.unwrap();
    let session = host.session(None, None, 1);

    trigger.on_event(&started(session, Some(TURN_MODEL)));

    assert!(!service.is_session_busy(session));
    assert!(host.requests().is_empty());
}

#[async_trait]
impl HostSessionStore for FakeHost {
    async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
        Ok(self.projections.lock().unwrap().contains_key(&session))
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
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        self.appended.lock().unwrap().extend(events);
        Ok(Vec::new())
    }
    async fn append_extension_event(
        &self,
        _session: SessionId,
        _bundle: &str,
        _kind: &str,
        _payload: Value,
        _claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        Err(HostError::Unavailable("unused".into()))
    }
    async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        self.reads.lock().unwrap().push(session);
        Ok(Arc::new(
            self.projections
                .lock()
                .unwrap()
                .get(&session)
                .cloned()
                .unwrap_or_default(),
        ))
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
impl HostBundleStorage for FakeHost {
    async fn get_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        Ok(None)
    }
    async fn put_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
        _value: Value,
        _expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        Err(HostError::Unavailable("unused".into()))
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
        _request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        Err(HostError::Unavailable("unused".into()))
    }
    async fn renew_claim(
        &self,
        _lease: &BundleClaimLease,
        _ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        Err(HostError::Unavailable("unused".into()))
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
impl HostTurnRunner for FakeHost {
    async fn spawn_session(&self, _request: TurnSpawnRequest) -> Result<SessionId, HostError> {
        Err(HostError::Unavailable("unused".into()))
    }
    async fn run_turn(
        &self,
        _request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        Err(HostError::Unavailable("unused".into()))
    }
    async fn spawn_session_and_run(
        &self,
        _request: TurnSpawnRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        Err(HostError::Unavailable("unused".into()))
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
impl HostModelCaller for FakeHost {
    async fn complete(
        &self,
        request: ModelCallRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError> {
        let model = request.model.clone().unwrap();
        let session = self
            .reads
            .lock()
            .unwrap()
            .last()
            .copied()
            .expect("the projection is read before the call");
        self.requests.lock().unwrap().push(request);
        let reply = self.reply.lock().unwrap().clone();
        let text = match reply {
            Reply::Text(text) => text,
            Reply::Fail => return Err(HostError::Unavailable("provider down".into())),
            Reply::Hang => {
                self.entered.notify_waiters();
                cancel.cancelled().await;
                return Err(HostError::Cancelled);
            }
            Reply::Rename(title) => {
                self.set_title(session, title);
                "Generated"
            }
        };
        Ok(ModelCallResponse {
            model,
            text: text.to_string(),
            reasoning: None,
            tool_calls: Vec::new(),
            finish_reason: FinishReason::Stop,
            usage: *self.usage.lock().unwrap(),
        })
    }
    async fn stream(
        &self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
        Err(HostError::Unavailable("unused".into()))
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
impl HostEventBus for FakeHost {
    fn publish(&self, envelope: Envelope) -> Result<(), HostError> {
        let _ = self.bus.send(envelope);
        Ok(())
    }
    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.bus.subscribe())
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
impl HostCatalogReader for FakeHost {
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
        Ok(Vec::new())
    }
    async fn get_bundle(&self, _id: &str) -> Result<Option<Bundle>, HostError> {
        Ok(None)
    }
    async fn bundle_config(&self, _bundle_id: &str) -> Result<Value, HostError> {
        Ok(Value::Null)
    }
    async fn global_config(&self) -> Result<Value, HostError> {
        Ok(Value::Null)
    }
    async fn agent_call_options(
        &self,
        _session: SessionId,
        agent: &AgentName,
    ) -> Result<Option<AgentCallOptions>, HostError> {
        assert_eq!(agent.as_str(), "hya-title");
        Ok(self.options.lock().unwrap().clone())
    }
}

#[async_trait]
impl HostExtensionRegistry for FakeHost {
    async fn list_extensions(
        &self,
        _kind: Option<ExtensionKind>,
    ) -> Result<Vec<ExtensionEntry>, HostError> {
        Ok(Vec::new())
    }
    async fn has_bundle(&self, _bundle_id: &str) -> Result<bool, HostError> {
        Ok(false)
    }
    async fn invoke_bundle_api(
        &self,
        _call: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        Err(HostError::Unavailable("unused".into()))
    }
    async fn invoke_tool(
        &self,
        _session: Option<SessionId>,
        _tool_name: &str,
        _input: Value,
        _cancel: CancellationToken,
    ) -> Result<Value, HostError> {
        Err(HostError::Unavailable("unused".into()))
    }
}

impl HostRuntime for FakeHost {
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
