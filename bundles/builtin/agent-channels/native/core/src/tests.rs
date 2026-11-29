#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hya_bundle::{ApiMethod, ApiScope, Bundle, BundleCatalog, PreparedAgent};
use hya_proto::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, MessageId, ModelRef, Projection, SessionId,
    ToolCallId,
};
use hya_runtime_abi::{
    AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult, BundleCatalogSummary,
    BundleClaimLease, BundleClaimRequest, BundleStateEntry, ExtensionEntry, ExtensionEventContext,
    ExtensionKind, HostBundleStorage, HostCatalogReader, HostError, HostEventBus,
    HostExtensionRegistry, HostModelCaller, HostRuntime, HostSessionStore, HostTurnRunner,
    ModelCallRequest, ModelCallResponse, ModelStreamChunk, ModelWindowInfo, NativeBundleApiHandler,
    NativeBundleApiRequest, NativeHook, NativeToolAfterInput, NativeToolAfterOutcome,
    NativeToolResult, ProjectionReducer, SESSION_FENCE_CLAIMS, SessionListFilter,
    SessionSummaryMeta, TurnOutcome, TurnSpawnRequest, TurnStartRequest, TurnStatus, UriResolveCtx,
    UriSchemaHandler,
};
use hya_tool::{
    AgentDef, InteractionPlane, PermissionPlane, PermissionRules, SkillCatalogEntry, Tool, ToolCtx,
    ToolError,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::mail::{ChannelKind, ChannelPolicySnapshot, MailEndpoint, MailKind};
use crate::model::{BUNDLE_CHANNELS, ExtensionEvent, SubagentMode, team_projection};
use crate::team_reducer::ChannelsTeamReducer;
use crate::{
    AgentChannelsBundleApiHandler, AgentChannelsService, ChannelCapability, ChannelParticipantRole,
    ChannelPolicy, ChannelUriSchemaHandler, ListChannelTool, SendTool, UnreadMailSteerHook,
    append_steer_notice, parse_channel_uri,
};

/// One `stage_extension_event` call; the test plays the host's commit.
struct StagedMock {
    during: SessionId,
    target: SessionId,
    bundle: String,
    kind: String,
    payload: Value,
    on_commit: Option<Box<dyn FnOnce() + Send>>,
}

struct MockHost {
    events: Mutex<HashMap<SessionId, Vec<Envelope>>>,
    parents: Mutex<HashMap<SessionId, Option<SessionId>>>,
    claims: Mutex<HashMap<(String, String), BundleClaimLease>>,
    policies: Mutex<HashMap<SessionId, ChannelPolicySnapshot>>,
    marks: Mutex<HashMap<SessionId, u64>>,
    notified: Mutex<Vec<(SessionId, u64, bool)>>,
    stopped_by_user: Mutex<Vec<(SessionId, String)>>,
    transient: Mutex<HashMap<(SessionId, String, String), Value>>,
    staged: Mutex<Vec<StagedMock>>,
    api_calls: Mutex<Vec<BundleApiInvocation>>,
    /// The status and message `/members/revive` refuses with.
    revive_refusal: Mutex<Option<(u16, String)>>,
    /// Events another writer appends just before the next `append_batch`.
    interleave: Mutex<Vec<(SessionId, ExtensionEvent)>>,
    bus_tx: broadcast::Sender<Envelope>,
    next_seq: Mutex<u64>,
}

impl MockHost {
    fn new() -> Arc<Self> {
        let (bus_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            events: Mutex::new(HashMap::new()),
            parents: Mutex::new(HashMap::new()),
            claims: Mutex::new(HashMap::new()),
            policies: Mutex::new(HashMap::new()),
            marks: Mutex::new(HashMap::new()),
            notified: Mutex::new(Vec::new()),
            stopped_by_user: Mutex::new(Vec::new()),
            transient: Mutex::new(HashMap::new()),
            staged: Mutex::new(Vec::new()),
            api_calls: Mutex::new(Vec::new()),
            revive_refusal: Mutex::new(None),
            interleave: Mutex::new(Vec::new()),
            bus_tx,
            next_seq: Mutex::new(1),
        })
    }

    fn register_session(&self, session: SessionId, parent: Option<SessionId>) {
        self.parents.lock().unwrap().insert(session, parent);
        self.events.lock().unwrap().entry(session).or_default();
    }

    fn push_extension(&self, session: SessionId, event: ExtensionEvent) -> Envelope {
        let mut seq = self.next_seq.lock().unwrap();
        let current = *seq;
        *seq += 1;
        let env = Envelope {
            seq: EventSeq(current),
            ts_millis: 1_000,
            event: event.into_event(),
        };
        self.events
            .lock()
            .unwrap()
            .entry(session)
            .or_default()
            .push(env.clone());
        env
    }

    fn set_policy(&self, session: SessionId, policy: ChannelPolicySnapshot) {
        self.policies.lock().unwrap().insert(session, policy);
    }

    fn set_active_claim(&self, session: SessionId) {
        self.claims.lock().unwrap().insert(
            (SESSION_FENCE_CLAIMS.to_string(), session.to_string()),
            BundleClaimLease {
                bundle: SESSION_FENCE_CLAIMS.to_string(),
                resource_key: session.to_string(),
                owner_id: "owner-1".to_string(),
                epoch: 1,
                expires_at_millis: i64::MAX,
                metadata: Value::Null,
            },
        );
    }

    /// Fold `session`'s log as the host does with this bundle's reducer,
    /// which also observes `hya/multi-agent`.
    fn fold(&self, session: SessionId) -> Projection {
        let mut projection = Projection::default();
        let log = self
            .events
            .lock()
            .unwrap()
            .get(&session)
            .cloned()
            .unwrap_or_default();
        for env in &log {
            let Event::Extension {
                session,
                bundle,
                kind,
                payload,
            } = &env.event
            else {
                projection.apply(env);
                continue;
            };
            projection.last_seq = projection.last_seq.max(env.seq.0);
            if bundle == BUNDLE_CHANNELS || bundle == crate::contract::MULTI_AGENT_BUNDLE_ID {
                let state = projection
                    .extensions
                    .entry(BUNDLE_CHANNELS.to_owned())
                    .or_insert(Value::Null);
                ChannelsTeamReducer
                    .apply(
                        state,
                        &ExtensionEventContext {
                            session: *session,
                            seq: env.seq,
                            ts_millis: env.ts_millis,
                            bundle: bundle.clone(),
                            kind: kind.clone(),
                            payload: payload.clone(),
                        },
                    )
                    .unwrap();
            }
        }
        projection
    }
}

fn allow_all_policy() -> ChannelPolicySnapshot {
    ChannelPolicySnapshot {
        unit_leader: 0b11111,
        unit_member: 0b11111,
        dm_parent: 0b11111,
        dm_child: 0b11111,
    }
}

#[async_trait]
impl HostSessionStore for MockHost {
    async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
        Ok(self.parents.lock().unwrap().contains_key(&session))
    }

    async fn read_events(
        &self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        let mut out: Vec<Envelope> = self
            .events
            .lock()
            .unwrap()
            .get(&session)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| after_seq.is_none_or(|seq| e.seq.0 > seq.0))
            .collect();
        if let Some(limit) = limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn append_events(
        &self,
        session: SessionId,
        _claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        let mut out = Vec::with_capacity(events.len());
        let mut seq = self.next_seq.lock().unwrap();
        let mut store = self.events.lock().unwrap();
        let log = store.entry(session).or_default();
        for event in events {
            let env = Envelope {
                seq: EventSeq(*seq),
                ts_millis: 1_000,
                event,
            };
            *seq += 1;
            log.push(env.clone());
            out.push(env);
        }
        Ok(out)
    }

    async fn append_batch(&self, batch: AppendBatch) -> Result<AppendedBatch, HostError> {
        let AppendBatch { expect, events, .. } = batch;
        let interleaved = std::mem::take(&mut *self.interleave.lock().unwrap());
        for (session, event) in interleaved {
            self.push_extension(session, event);
        }
        let mut seq = self.next_seq.lock().unwrap();
        let mut store = self.events.lock().unwrap();
        for (session, at) in expect {
            let last = store
                .get(&session)
                .and_then(|log| log.last())
                .map_or(EventSeq(0), |env| env.seq);
            if last != at {
                return Err(HostError::Conflict(format!("{session} moved past {at:?}")));
            }
        }
        let mut out = Vec::with_capacity(events.len());
        for (session, event) in events {
            let env = Envelope {
                seq: EventSeq(*seq),
                ts_millis: 1_000,
                event,
            };
            *seq += 1;
            store.entry(session).or_default().push(env.clone());
            out.push(env);
        }
        Ok(AppendedBatch {
            envelopes: out,
            acquired: Vec::new(),
        })
    }

    async fn append_extension_event(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        let mut envs = self
            .append_events(
                session,
                claim,
                vec![Event::Extension {
                    session,
                    bundle: bundle.to_string(),
                    kind: kind.to_string(),
                    payload,
                }],
            )
            .await?;
        Ok(envs.remove(0))
    }

    async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        Ok(Arc::new(self.fold(session)))
    }

    async fn read_extension_state(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        Ok(self.fold(session).extensions.get(bundle).cloned())
    }

    async fn session_metadata(
        &self,
        session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        let parents = self.parents.lock().unwrap();
        let Some(&parent) = parents.get(&session) else {
            return Ok(None);
        };
        Ok(Some(SessionSummaryMeta {
            session,
            parent,
            agent: Some(AgentName::new("build")),
            model: None,
            workdir: Some(".".to_string()),
            title: None,
            project: None,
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

    fn stage_extension_event(
        &self,
        during: SessionId,
        target: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        on_commit: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), HostError> {
        self.staged.lock().unwrap().push(StagedMock {
            during,
            target,
            bundle: bundle.to_string(),
            kind: kind.to_string(),
            payload,
            on_commit,
        });
        Ok(())
    }
}

#[async_trait]
impl HostBundleStorage for MockHost {
    fn get_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<Option<Value>, HostError> {
        // The supervisor's published keys, played from the fixture fields.
        let published = match (bundle, key) {
            (crate::contract::MULTI_AGENT_BUNDLE_ID, crate::contract::MAIL_MARK_KEY) => self
                .marks
                .lock()
                .unwrap()
                .get(&session)
                .map(|mark| json!(mark)),
            (crate::contract::MULTI_AGENT_BUNDLE_ID, crate::contract::USER_STOPPED_KEY) => {
                let stopped: Vec<String> = self
                    .stopped_by_user
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(root, _)| *root == session)
                    .map(|(_, handle)| handle.clone())
                    .collect();
                (!stopped.is_empty()).then(|| json!(stopped))
            }
            (BUNDLE_CHANNELS, crate::contract::CHANNEL_POLICY_KEY) => {
                self.policies.lock().unwrap().get(&session).map(|policy| {
                    json!({
                        "unit_leader": policy.unit_leader,
                        "unit_member": policy.unit_member,
                        "dm_parent": policy.dm_parent,
                        "dm_child": policy.dm_child,
                    })
                })
            }
            _ => None,
        };
        Ok(published.or_else(|| {
            self.transient
                .lock()
                .unwrap()
                .get(&(session, bundle.to_string(), key.to_string()))
                .cloned()
        }))
    }

    fn set_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
        value: Option<Value>,
    ) -> Result<(), HostError> {
        if key == crate::contract::MAIL_CONSUMED_KEY
            && let Some(value) = &value
        {
            self.notified.lock().unwrap().push((
                session,
                value["mark"].as_u64().unwrap(),
                value["incoming"].as_bool().unwrap(),
            ));
        }
        let entry = (session, bundle.to_string(), key.to_string());
        match value {
            Some(value) => self.transient.lock().unwrap().insert(entry, value),
            None => self.transient.lock().unwrap().remove(&entry),
        };
        Ok(())
    }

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
        bundle: &str,
        scope: &str,
        key: &str,
        value: Value,
        _expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        Ok(BundleStateEntry {
            bundle: bundle.to_string(),
            scope: scope.to_string(),
            key: key.to_string(),
            value,
            version: 1,
            updated_at_millis: 0,
        })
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
        let lease = BundleClaimLease {
            bundle: request.bundle.clone(),
            resource_key: request.resource_key.clone(),
            owner_id: request.owner_id,
            epoch: 1,
            expires_at_millis: i64::MAX,
            metadata: request.metadata,
        };
        self.claims
            .lock()
            .unwrap()
            .insert((request.bundle, request.resource_key), lease.clone());
        Ok(lease)
    }

    async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        _ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        Ok(lease.clone())
    }

    async fn release_claim(&self, lease: &BundleClaimLease) -> Result<(), HostError> {
        self.claims
            .lock()
            .unwrap()
            .remove(&(lease.bundle.clone(), lease.resource_key.clone()));
        Ok(())
    }

    async fn read_claim(
        &self,
        bundle: &str,
        resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        Ok(self
            .claims
            .lock()
            .unwrap()
            .get(&(bundle.to_string(), resource_key.to_string()))
            .cloned())
    }
}

#[async_trait]
impl HostTurnRunner for MockHost {
    async fn spawn_session(&self, _request: TurnSpawnRequest) -> Result<SessionId, HostError> {
        Err(HostError::Unavailable("mock".into()))
    }

    async fn run_turn(
        &self,
        _request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        Err(HostError::Unavailable("mock".into()))
    }

    async fn spawn_session_and_run(
        &self,
        _request: TurnSpawnRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        Err(HostError::Unavailable("mock".into()))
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
impl HostModelCaller for MockHost {
    async fn complete(
        &self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError> {
        Err(HostError::Unavailable("mock".into()))
    }

    async fn stream(
        &self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
        Err(HostError::Unavailable("mock".into()))
    }

    async fn compact_window(
        &self,
        _model: &ModelRef,
        _messages: &[hya_proto::Message],
    ) -> Result<Option<String>, HostError> {
        Ok(None)
    }

    async fn model_window(&self, _model: &ModelRef) -> Result<Option<ModelWindowInfo>, HostError> {
        Ok(None)
    }
}

#[async_trait]
impl HostEventBus for MockHost {
    fn publish(&self, envelope: Envelope) -> Result<(), HostError> {
        let _ = self.bus_tx.send(envelope);
        Ok(())
    }

    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.bus_tx.subscribe())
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
impl HostCatalogReader for MockHost {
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
}

#[async_trait]
impl HostExtensionRegistry for MockHost {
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
        invocation: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        if invocation.path == crate::contract::REVIVE_PATH
            && let Some((status, message)) = self.revive_refusal.lock().unwrap().take()
        {
            self.api_calls.lock().unwrap().push(invocation);
            return Ok(BundleApiResult {
                status,
                body: json!({ "error": { "code": "failed_precondition", "message": message } }),
            });
        }
        if invocation.path == crate::contract::REVIVE_PATH {
            // Play the supervisor's revival: the member is back on the roster.
            let root = invocation.session.unwrap();
            let handle = invocation.body["handle"].as_str().unwrap().to_owned();
            let entry = team_projection(&self.fold(root)).unwrap().archived[&handle].clone();
            // The supervisor's revival takes a fresh claim for the member.
            self.set_active_claim(entry.session);
            self.push_extension(
                root,
                ExtensionEvent::AgentRegistered {
                    session: root,
                    agent_session: entry.session,
                    handle: crate::model::scope::leaf(&handle).to_owned(),
                    parent: crate::model::scope::parent_path(&handle).map(str::to_owned),
                    agent_type: AgentName::new("hya-task"),
                    mode: SubagentMode::Resident,
                },
            );
            self.push_extension(
                root,
                ExtensionEvent::AgentRestarted {
                    session: root,
                    handle,
                    child: entry.session,
                    epoch: hya_proto::ActorEpoch::INITIAL,
                },
            );
        }
        self.api_calls.lock().unwrap().push(invocation);
        Ok(BundleApiResult {
            status: 200,
            body: json!({ "revived": true }),
        })
    }

    async fn invoke_tool(
        &self,
        _session: Option<SessionId>,
        _tool_name: &str,
        _input: Value,
        _cancel: CancellationToken,
    ) -> Result<Value, HostError> {
        Err(HostError::Unavailable("mock".into()))
    }
}

impl HostRuntime for MockHost {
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

fn tool_ctx(session: SessionId) -> ToolCtx {
    let (permission, _rx) = PermissionPlane::new(PermissionRules::new(vec![]));
    let (interaction, _irx) = InteractionPlane::new();
    let mut ctx = ToolCtx::new(
        PathBuf::from("."),
        permission.for_session(session),
        CancellationToken::new(),
    );
    ctx.session = Some(session);
    ctx.interaction = interaction.for_session(session);
    ctx
}

fn setup_team() -> (Arc<MockHost>, SessionId, SessionId, String, String) {
    let host = MockHost::new();
    let root = SessionId::new();
    let child = SessionId::new();
    host.register_session(root, None);
    host.register_session(child, Some(root));
    host.set_policy(root, allow_all_policy());
    host.set_policy(child, allow_all_policy());
    host.set_active_claim(child);

    host.push_extension(
        root,
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: root,
            handle: "main".to_string(),
            parent: None,
            agent_type: AgentName::new("build"),
            mode: SubagentMode::Transient,
        },
    );
    host.push_extension(
        root,
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: child,
            handle: "scout-1".to_string(),
            parent: Some("main".to_string()),
            agent_type: AgentName::new("scout"),
            mode: SubagentMode::Resident,
        },
    );
    let group = "announce-12345678".to_string();
    let dm = "DM-87654321".to_string();
    host.push_extension(
        root,
        ExtensionEvent::ChannelCreated {
            session: root,
            channel: group.clone(),
            kind: ChannelKind::Group,
            unit: Some("main".to_string()),
            members: vec!["main".to_string(), "main/scout-1".to_string()],
        },
    );
    host.push_extension(
        root,
        ExtensionEvent::ChannelCreated {
            session: root,
            channel: dm.clone(),
            kind: ChannelKind::Dm,
            unit: None,
            members: vec!["main".to_string(), "main/scout-1".to_string()],
        },
    );
    (host, root, child, group, dm)
}

#[test]
fn projection_reducer_folds_channels_mail_and_cursors() {
    let reducer = ChannelsTeamReducer;
    let session = SessionId::new();
    let mut state = reducer.initial_state();

    let created = ExtensionEvent::ChannelCreated {
        session,
        channel: "DM-11112222".to_string(),
        kind: ChannelKind::Dm,
        unit: None,
        members: vec!["main".to_string(), "main/w1".to_string()],
    }
    .into_event();
    let Event::Extension { kind, payload, .. } = created else {
        unreachable!()
    };
    reducer
        .apply(
            &mut state,
            &ExtensionEventContext {
                session,
                seq: EventSeq(1),
                ts_millis: 1,
                bundle: BUNDLE_CHANNELS.to_string(),
                kind,
                payload,
            },
        )
        .unwrap();

    let sent = ExtensionEvent::MailSent {
        session,
        from: "main/w1".to_string(),
        to: MailEndpoint::Channel("DM-11112222".to_string()),
        kind: MailKind::Message,
        body: "hello".to_string(),
    }
    .into_event();
    let Event::Extension { kind, payload, .. } = sent else {
        unreachable!()
    };
    reducer
        .apply(
            &mut state,
            &ExtensionEventContext {
                session,
                seq: EventSeq(2),
                ts_millis: 2,
                bundle: BUNDLE_CHANNELS.to_string(),
                kind,
                payload,
            },
        )
        .unwrap();

    let consumed = ExtensionEvent::MailConsumed {
        session,
        handle: "main".to_string(),
        through: 1,
    }
    .into_event();
    let Event::Extension { kind, payload, .. } = consumed else {
        unreachable!()
    };
    reducer
        .apply(
            &mut state,
            &ExtensionEventContext {
                session,
                seq: EventSeq(3),
                ts_millis: 3,
                bundle: BUNDLE_CHANNELS.to_string(),
                kind,
                payload,
            },
        )
        .unwrap();

    let mut projection = Projection::default();
    projection
        .extensions
        .insert(BUNDLE_CHANNELS.to_string(), state);
    let decoded = team_projection(&projection).unwrap();
    assert_eq!(decoded.mail.len(), 1);
    assert_eq!(decoded.inboxes["main"], vec![0]);
    assert_eq!(decoded.cursors["main"], 1);
}

#[tokio::test]
async fn send_list_and_channel_uri_handler_round_trip() {
    let (host, root, child, group, dm) = setup_team();
    host.marks.lock().unwrap().insert(root, 7);
    let service = Arc::new(AgentChannelsService::with_runtime(
        Arc::clone(&host) as Arc<dyn HostRuntime>
    ));

    // Child sends DM to parent via default channel (`channel` omitted).
    let send = SendTool::new(Arc::clone(&service));
    let out = send
        .execute(&tool_ctx(child), json!({ "body": "status ok" }))
        .await
        .unwrap();
    assert_eq!(out["metadata"]["from"], "main/scout-1");
    assert_eq!(out["metadata"]["to"], format!("#{dm}"));

    // Root lists channels and sees 1 unread in DM + 1 direct child in team section.
    let list = ListChannelTool::new(Arc::clone(&service));
    let listed = list.execute(&tool_ctx(root), json!({})).await.unwrap();
    let channels = listed["channels"].as_array().unwrap();
    assert_eq!(channels.len(), 2);
    let dm_row = channels.iter().find(|c| c["id"] == dm).unwrap();
    assert_eq!(dm_row["unread"], 1);
    let group_row = channels.iter().find(|c| c["id"] == group).unwrap();
    assert_eq!(group_row["can_speak"], true);
    assert_eq!(listed["team"].as_array().unwrap().len(), 1);

    // Root reads via ChannelUriSchemaHandler using a member-handle alias (`channel://scout-1`).
    let uri = ChannelUriSchemaHandler::new(Arc::clone(&service));
    let resolved = uri
        .read(
            UriResolveCtx {
                session: Some(root),
                actor_claim: None,
                workdir: Path::new("."),
                runtime: Some(host.as_ref()),
            },
            "channel://scout-1?last=5",
        )
        .await
        .unwrap();
    assert!(resolved.body.contains("[main/scout-1] status ok"));
    assert!(resolved.body.contains("[warning]"));
    assert_eq!(resolved.metadata.as_ref().unwrap()["channel"], dm);
    // Reading showed all unread mail -> notified host with mark=7, incoming=true.
    assert_eq!(*host.notified.lock().unwrap(), vec![(root, 7, true)]);

    // Subsequent list_channel shows 0 unread.
    let listed_after = list.execute(&tool_ctx(root), json!({})).await.unwrap();
    let dm_after = listed_after["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == dm)
        .unwrap();
    assert_eq!(dm_after["unread"], 0);
}

#[tokio::test]
async fn send_routes_each_address_form_and_list_channel_renders_team_heartbeats() {
    let (host, root, child, group, dm) = setup_team();
    let idle_child = SessionId::new();
    host.register_session(idle_child, Some(root));
    host.push_extension(
        root,
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: idle_child,
            handle: "scout-2".to_string(),
            parent: Some("main".to_string()),
            agent_type: AgentName::new("scout"),
            mode: SubagentMode::Transient,
        },
    );
    let now = u64::try_from(hya_proto::now_millis()).unwrap();
    host.push_extension(
        root,
        ExtensionEvent::AgentHeartbeat {
            session: root,
            handle: "main/scout-1".to_string(),
            heartbeat_ms: now - 42_000,
        },
    );
    let service = Arc::new(AgentChannelsService::with_runtime(
        Arc::clone(&host) as Arc<dyn HostRuntime>
    ));
    let send = SendTool::new(Arc::clone(&service));

    for (session, channel, to) in [
        (root, Some(format!("#{group}")), format!("#{group}")),
        (root, Some(dm.clone()), format!("#{dm}")),
        (root, None, format!("#{group}")),
        (child, Some("^parent".to_string()), format!("#{dm}")),
    ] {
        let mut input = json!({ "body": "hello" });
        if let Some(channel) = channel {
            input["channel"] = json!(channel);
        }
        let out = send.execute(&tool_ctx(session), input).await.unwrap();
        assert_eq!(out["metadata"]["to"], to);
    }
    assert!(matches!(
        send.execute(&tool_ctx(root), json!({ "channel": dm, "body": "   " })).await,
        Err(ToolError::Input(message)) if message.contains("empty")
    ));

    let list = ListChannelTool::new(Arc::clone(&service));
    let listed = list.execute(&tool_ctx(root), json!({})).await.unwrap();
    let output = listed["output"].as_str().unwrap();
    assert!(
        output.contains(&format!("#{dm} · dm · peer main/scout-1 · 1 unread")),
        "{output}"
    );
    assert!(
        output.contains("scout-1 · idle · last active 42s ago (heartbeat)"),
        "{output}"
    );
    assert!(
        output.contains("scout-2 · idle · no heartbeat yet"),
        "{output}"
    );

    let childless = list.execute(&tool_ctx(child), json!({})).await.unwrap();
    assert!(childless.get("team").is_none());

    let unstarted = SendTool::new(Arc::new(AgentChannelsService::new()));
    assert!(matches!(
        unstarted.execute(&tool_ctx(root), json!({ "body": "hi" })).await,
        Err(ToolError::Other(message)) if message.contains("only available inside a running team")
    ));
}

#[tokio::test]
async fn send_enforces_policy_user_stop_claim_and_revival() {
    let (host, root, child, _group, dm) = setup_team();
    let service = Arc::new(AgentChannelsService::with_runtime(
        Arc::clone(&host) as Arc<dyn HostRuntime>
    ));
    let send = SendTool::new(Arc::clone(&service));

    // 1. Policy denies send -> rejected.
    host.set_policy(root, ChannelPolicySnapshot::default());
    let err = send
        .execute(&tool_ctx(root), json!({ "channel": dm, "body": "blocked" }))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("direction denied by policy"),
        "{err}"
    );
    host.set_policy(root, allow_all_policy());

    // 2. User-stopped guard -> rejected.
    host.stopped_by_user
        .lock()
        .unwrap()
        .push((root, "main/scout-1".to_string()));
    let err = send
        .execute(&tool_ctx(root), json!({ "channel": dm, "body": "wake up" }))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("the user stopped"), "{err}");
    host.stopped_by_user.lock().unwrap().clear();

    // 3. Missing resident actor claim -> rejected.
    host.claims.lock().unwrap().clear();
    let err = send
        .execute(
            &tool_ctx(root),
            json!({ "channel": dm, "body": "no claim" }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no active actor claim"), "{err}");

    // 4. Archived direct child -> invokes host revival callback.
    host.push_extension(
        root,
        ExtensionEvent::AgentArchived {
            session: root,
            handle: "main/scout-1".to_string(),
            child,
        },
    );
    // A full team refuses the revival: an overload, asked once.
    *host.revive_refusal.lock().unwrap() = Some((
        409,
        "member capacity exceeded: 1 requested, 2 of 2 live".into(),
    ));
    let err = send
        .execute(&tool_ctx(root), json!({ "channel": dm, "body": "full" }))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::Overloaded(_)), "{err:?}");
    assert_eq!(
        std::mem::take(&mut *host.api_calls.lock().unwrap()).len(),
        1
    );
    let out = send
        .execute(
            &tool_ctx(root),
            json!({ "channel": dm, "body": "revive now" }),
        )
        .await
        .unwrap();
    // After the revival the mail is authorized like any DM: both live members count.
    assert_eq!(out["metadata"]["recipients"], 2);
    let calls = host.api_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, crate::contract::REVIVE_PATH);
    assert_eq!(calls[0].body["handle"], "main/scout-1");
    drop(calls);
    let team = team_projection(&host.fold(root)).unwrap();
    assert_eq!(team.mail.last().unwrap().body, "revive now");
}

/// Root with one unread DM from its child, mail mark 42, and a started hook.
async fn steer_fixture() -> (Arc<MockHost>, SessionId, String, UnreadMailSteerHook) {
    let (host, root, child, _group, dm) = setup_team();
    host.marks.lock().unwrap().insert(root, 42);
    let service = Arc::new(AgentChannelsService::with_runtime(
        Arc::clone(&host) as Arc<dyn HostRuntime>
    ));
    host.set_policy(child, allow_all_policy());
    crate::send::send(
        host.as_ref(),
        child,
        crate::send::SendRequest {
            to: format!("#{dm}"),
            kind: MailKind::Message,
            body: "found root cause".to_string(),
            user_steer: false,
            harness: false,
        },
    )
    .await
    .unwrap();
    (host, root, dm, UnreadMailSteerHook::new(service))
}

async fn after_hook_output(
    hook: &UnreadMailSteerHook,
    session: SessionId,
    tool: &str,
    notices: bool,
) -> Value {
    let outcome = hook
        .tool_execute_after(NativeToolAfterInput {
            session,
            message: MessageId::new(),
            call: ToolCallId::new(),
            tool: tool.to_string(),
            input: json!({}),
            result: NativeToolResult::Ok {
                output: json!({"output": "done"}),
                time_ms: 5,
            },
            notices,
        })
        .await
        .unwrap();
    let NativeToolAfterOutcome::Continue {
        result: NativeToolResult::Ok { output, .. },
    } = outcome
    else {
        panic!("expected Ok");
    };
    output
}

#[tokio::test]
async fn steer_hook_stages_ack_and_notifies_after_commit() {
    let (host, root, dm, hook) = steer_fixture().await;

    let output = after_hook_output(&hook, root, "bash", true).await;
    let text = output["output"].as_str().unwrap();
    assert!(text.contains("[NEW MAIL"), "{text}");
    assert!(text.contains("found root cause"), "{text}");
    assert!(text.contains(&format!("@{dm}")), "{text}");

    let mut staged = std::mem::take(&mut *host.staged.lock().unwrap());
    assert_eq!(staged.len(), 1);
    let ack = staged.remove(0);
    assert_eq!((ack.during, ack.target), (root, root));
    assert_eq!(
        (ack.bundle.as_str(), ack.kind.as_str()),
        (BUNDLE_CHANNELS, "mail_consumed")
    );
    assert_eq!(ack.payload["through"], 1);
    // The watermark moves only when the host runs the commit callback.
    assert!(host.notified.lock().unwrap().is_empty());
    (ack.on_commit.unwrap())();
    assert_eq!(*host.notified.lock().unwrap(), vec![(root, 42, true)]);
}

#[tokio::test]
async fn steer_hook_is_silent_when_the_host_takes_no_notices() {
    let (host, root, _dm, hook) = steer_fixture().await;

    let output = after_hook_output(&hook, root, "bash", false).await;
    assert_eq!(output, json!({"output": "done"}));
    assert!(host.staged.lock().unwrap().is_empty());
    assert!(host.notified.lock().unwrap().is_empty());
}

#[tokio::test]
async fn bundle_api_serves_read_only_channels_messages_inbox_and_team_status() {
    let (host, root, child, _group, dm) = setup_team();
    let service = Arc::new(AgentChannelsService::with_runtime(
        Arc::clone(&host) as Arc<dyn HostRuntime>
    ));
    host.set_policy(child, allow_all_policy());
    crate::send::send(
        host.as_ref(),
        child,
        crate::send::SendRequest {
            to: format!("#{dm}"),
            kind: MailKind::Message,
            body: "peekable message".to_string(),
            user_steer: false,
            harness: false,
        },
    )
    .await
    .unwrap();

    let api = AgentChannelsBundleApiHandler::new(Arc::clone(&service));
    assert_eq!(api.endpoints().len(), 4);

    // GET /channels/{channel}/messages is read-only (does NOT consume unread cursor).
    let mut path_params = BTreeMap::new();
    path_params.insert("channel".to_string(), dm.clone());
    let reply = api
        .handle(NativeBundleApiRequest {
            api: "channels.messages".to_string(),
            method: ApiMethod::Get,
            scope: ApiScope::Session,
            path: format!("/channels/{dm}/messages"),
            path_params,
            query: BTreeMap::new(),
            body: Value::Null,
            session: Some(root),
        })
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body["messages"][0]["body"], "peekable message");
    assert_eq!(reply.body["unread_remaining"], 1);

    // GET /inbox confirms unread message is still unread after peek!
    let inbox_reply = api
        .handle(NativeBundleApiRequest {
            api: "channels.inbox".to_string(),
            method: ApiMethod::Get,
            scope: ApiScope::Session,
            path: "/inbox".to_string(),
            path_params: BTreeMap::new(),
            query: BTreeMap::new(),
            body: Value::Null,
            session: Some(root),
        })
        .await
        .unwrap();
    assert_eq!(inbox_reply.status, 200);
    assert_eq!(inbox_reply.body["unread"].as_array().unwrap().len(), 1);
    let team = team_projection(&host.fold(root)).unwrap();
    assert_eq!(team.roster["main"].resident_cursor, 0);
}

#[test]
fn channel_read_tool_uri_parser_and_policy_helpers() {
    assert_eq!(
        parse_channel_uri("channel://DM-12345678?last=10").unwrap(),
        ("DM-12345678".to_string(), Some(10))
    );
    assert!(parse_channel_uri("channel://").is_err());

    let mut val = json!({"output": "hello"});
    append_steer_notice(&mut val, "\n\nmail");
    assert_eq!(val["output"], "hello\n\nmail");

    let empty_policy = ChannelPolicy::empty();
    assert!(!empty_policy.allows_unit(
        ChannelCapability::Send,
        "build",
        ChannelParticipantRole::UnitLeader
    ));

    // The trusted defaults come from this bundle's own templates.
    let defaults =
        ChannelPolicy::from_bundle_catalog(&BundleCatalog::from_prepared(&[]).unwrap()).unwrap();
    assert!(defaults.allows_unit(
        ChannelCapability::Send,
        "build",
        ChannelParticipantRole::UnitLeader
    ));
}

/// A registered root and child with no channels yet.
fn bare_team() -> (Arc<MockHost>, SessionId, SessionId) {
    let host = MockHost::new();
    let root = SessionId::new();
    let child = SessionId::new();
    host.register_session(root, None);
    host.register_session(child, Some(root));
    host.set_active_claim(child);
    for (agent_session, handle, parent, mode) in [
        (root, "main", None, SubagentMode::Transient),
        (
            child,
            "scout-1",
            Some("main".to_string()),
            SubagentMode::Resident,
        ),
    ] {
        host.push_extension(
            root,
            ExtensionEvent::AgentRegistered {
                session: root,
                agent_session,
                handle: handle.to_string(),
                parent,
                agent_type: AgentName::new("scout"),
                mode,
            },
        );
    }
    (host, root, child)
}

fn send_request(to: &str, body: &str) -> crate::send::SendRequest {
    serde_json::from_value(json!({ "to": to, "body": body })).unwrap()
}

#[tokio::test]
async fn contract_send_creates_the_pair_channels_and_delivers() {
    let (host, root, _child) = bare_team();
    let receipt = crate::send::send(host.as_ref(), root, send_request("main/scout-1", "look"))
        .await
        .unwrap();
    assert_eq!(receipt["from"], "main");
    assert_eq!(receipt["recipients"], 2);
    let team = team_projection(&host.fold(root)).unwrap();
    let kinds: Vec<_> = team.channels.values().map(|channel| channel.kind).collect();
    assert!(
        kinds.contains(&ChannelKind::Dm) && kinds.contains(&ChannelKind::Group),
        "{kinds:?}"
    );
    let unread: Vec<_> = team
        .unread_incoming_mail("main/scout-1", 0)
        .map(|mail| mail.body.clone())
        .collect();
    assert_eq!(unread, vec!["look".to_string()]);
    // A second send reuses the channels.
    crate::send::send(host.as_ref(), root, send_request("scout-1", "more"))
        .await
        .unwrap();
    assert_eq!(team_projection(&host.fold(root)).unwrap().channels.len(), 2);
}

#[tokio::test]
async fn contract_send_retries_on_a_concurrent_first_send_without_duplicating_channels() {
    let (host, root, _child) = bare_team();
    let pair = vec!["main".to_string(), "main/scout-1".to_string()];
    host.interleave.lock().unwrap().push((
        root,
        ExtensionEvent::ChannelCreated {
            session: root,
            channel: crate::mail::mint_channel_id(ChannelKind::Dm),
            kind: ChannelKind::Dm,
            unit: None,
            members: pair.clone(),
        },
    ));
    crate::send::send(host.as_ref(), root, send_request("main/scout-1", "look"))
        .await
        .unwrap();
    let team = team_projection(&host.fold(root)).unwrap();
    let dms: Vec<_> = team
        .channels
        .iter()
        .filter(|(_, channel)| channel.kind == ChannelKind::Dm)
        .collect();
    assert_eq!(dms.len(), 1, "the retry reuses the other sender's DM");
    assert_eq!(
        team.mail.last().unwrap().to,
        MailEndpoint::Channel(dms[0].0.clone())
    );
    assert_eq!(
        team.channels
            .values()
            .filter(|channel| channel.kind == ChannelKind::Group)
            .count(),
        1
    );
}

#[tokio::test]
async fn contract_send_honours_user_stops_harness_notices_and_revival() {
    let (host, root, child) = bare_team();
    crate::send::send(host.as_ref(), root, send_request("main/scout-1", "first"))
        .await
        .unwrap();
    host.transient.lock().unwrap().insert(
        (
            root,
            "hya/multi-agent".to_string(),
            "user_stopped".to_string(),
        ),
        json!(["main/scout-1"]),
    );
    let refused = crate::send::send(host.as_ref(), root, send_request("main/scout-1", "wake"))
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("the user stopped"),
        "{refused}"
    );
    let steer: crate::send::SendRequest = serde_json::from_value(
        json!({ "to": "main/scout-1", "body": "[user] go", "user_steer": true }),
    )
    .unwrap();
    crate::send::send(host.as_ref(), root, steer).await.unwrap();
    host.transient.lock().unwrap().clear();

    let notice: crate::send::SendRequest = serde_json::from_value(
        json!({ "to": "main/scout-1", "body": "LEADER FAILED", "harness": true }),
    )
    .unwrap();
    let receipt = crate::send::send(host.as_ref(), root, notice)
        .await
        .unwrap();
    assert_eq!(receipt["from"], "harness");
    let team = team_projection(&host.fold(root)).unwrap();
    assert!(team.mail.iter().any(|mail| mail.from == "harness"
        && mail.to == MailEndpoint::Handle("main/scout-1".to_string())));

    host.push_extension(
        root,
        ExtensionEvent::AgentArchived {
            session: root,
            handle: "main/scout-1".to_string(),
            child,
        },
    );
    crate::send::send(
        host.as_ref(),
        root,
        send_request("main/scout-1", "come back"),
    )
    .await
    .unwrap();
    let calls = host.api_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].bundle, "hya/multi-agent");
    assert_eq!(calls[0].path, crate::contract::REVIVE_PATH);
    assert_eq!(calls[0].body["handle"], "main/scout-1");
    let team = team_projection(&host.fold(root)).unwrap();
    assert_eq!(team.mail.last().unwrap().body, "come back");
}

#[test]
fn the_headless_line_counts_the_leads_unread_mail() {
    assert_eq!(crate::contract_hook::unread_mail_line(0), None);
    assert_eq!(
        crate::contract_hook::unread_mail_line(2).unwrap(),
        "Your inbox has 2 unread message(s).\n  → Read and integrate the new mail before completing the run."
    );
}

/// Services stop concurrently: mail sent after this service stopped (a
/// member's report committed during shutdown) is still delivered.
#[tokio::test]
async fn send_still_delivers_after_the_service_stopped() {
    use hya_runtime_abi::NativeService as _;
    let (host, root, _child, _group, dm) = setup_team();
    host.set_policy(root, allow_all_policy());
    let service = Arc::new(AgentChannelsService::with_runtime(
        Arc::clone(&host) as Arc<dyn HostRuntime>
    ));
    service.stop().await.unwrap();
    SendTool::new(Arc::clone(&service))
        .execute(
            &tool_ctx(root),
            json!({ "channel": dm, "body": "late report" }),
        )
        .await
        .unwrap();
    let team = team_projection(&host.fold(root)).unwrap();
    assert_eq!(team.mail.last().unwrap().body, "late report");
}

/// `/send/prepare` decides mail without writing it: a directive to a member
/// the caller's batch registers creates its channels and the mail, decided
/// on the root's current sequence; the log is unchanged.
#[tokio::test]
async fn prepare_decides_mail_for_a_pending_member_without_writing() {
    let (host, root, _child, _group, _dm) = setup_team();
    let fresh = SessionId::new();
    host.register_session(fresh, Some(root));
    host.set_active_claim(fresh);
    let before = host.fold(root).last_seq;
    let request: crate::send::PrepareRequest = serde_json::from_value(json!({
        "pending": [{ "handle": "main/scout-2", "session": fresh, "mode": "resident" }],
        "mails": [{ "to": "main/scout-2", "body": "your task" }],
    }))
    .unwrap();
    let prepared = crate::send::prepare(host.as_ref(), root, request)
        .await
        .unwrap();
    assert_eq!(host.fold(root).last_seq, before);
    assert_eq!(prepared["expect"], json!([[root, before]]));
    let events: Vec<hya_proto::Event> = serde_json::from_value(prepared["events"].clone()).unwrap();
    let kinds: Vec<ExtensionEvent> = events
        .iter()
        .filter_map(ExtensionEvent::from_event)
        .collect();
    assert!(
        matches!(
            kinds.as_slice(),
            [
                ExtensionEvent::ChannelCreated { kind: ChannelKind::Dm, .. },
                ExtensionEvent::ChannelCreated { kind: ChannelKind::Group, .. },
                ExtensionEvent::MailSent { from, body, .. },
            ] if from == "main" && body == "your task"
        ),
        "{kinds:?}"
    );
}

/// Gap 15 (`send_default_routes_by_role`): omitting `channel` on `send`
/// routes a unit leader to its unit group channel (delivering to direct
/// reports) and routes a leaf/child to its direct parent's DM inbox.
#[tokio::test]
async fn send_default_routes_by_role() {
    let host = MockHost::new();
    let root = SessionId::new();
    let lead_1 = SessionId::new();
    let worker_1 = SessionId::new();
    host.register_session(root, None);
    host.register_session(lead_1, Some(root));
    host.register_session(worker_1, Some(lead_1));
    host.set_active_claim(lead_1);
    host.set_active_claim(worker_1);
    host.set_policy(root, allow_all_policy());
    host.set_policy(lead_1, allow_all_policy());
    host.set_policy(worker_1, allow_all_policy());

    let root_group = "announce-root1234";
    let lead_group = "announce-lead1234";
    let lead_dm = "DM-lead1234";
    let worker_dm = "DM-work1234";
    for event in [
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: root,
            handle: "main".to_string(),
            parent: None,
            agent_type: AgentName::new("build"),
            mode: SubagentMode::Transient,
        },
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: lead_1,
            handle: "lead-1".to_string(),
            parent: Some("main".to_string()),
            agent_type: AgentName::new("lead"),
            mode: SubagentMode::Resident,
        },
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: worker_1,
            handle: "worker-1".to_string(),
            parent: Some("main/lead-1".to_string()),
            agent_type: AgentName::new("worker"),
            mode: SubagentMode::Resident,
        },
        ExtensionEvent::ChannelCreated {
            session: root,
            channel: root_group.to_string(),
            kind: ChannelKind::Group,
            unit: Some("main".to_string()),
            members: vec!["main".to_string(), "main/lead-1".to_string()],
        },
        ExtensionEvent::ChannelCreated {
            session: root,
            channel: lead_dm.to_string(),
            kind: ChannelKind::Dm,
            unit: None,
            members: vec!["main".to_string(), "main/lead-1".to_string()],
        },
        ExtensionEvent::ChannelCreated {
            session: root,
            channel: lead_group.to_string(),
            kind: ChannelKind::Group,
            unit: Some("main/lead-1".to_string()),
            members: vec![
                "main/lead-1".to_string(),
                "main/lead-1/worker-1".to_string(),
            ],
        },
        ExtensionEvent::ChannelCreated {
            session: root,
            channel: worker_dm.to_string(),
            kind: ChannelKind::Dm,
            unit: None,
            members: vec![
                "main/lead-1".to_string(),
                "main/lead-1/worker-1".to_string(),
            ],
        },
    ] {
        host.push_extension(root, event);
    }

    let service = Arc::new(AgentChannelsService::with_runtime(
        Arc::clone(&host) as Arc<dyn HostRuntime>
    ));
    let tool = SendTool::new(service);

    // 1. Root omits `channel`: routes to unit group announcement, reaching direct reports.
    let lead_out = tool
        .execute(&tool_ctx(root), json!({ "body": "default all hands" }))
        .await
        .unwrap();
    assert_eq!(lead_out["metadata"]["to"], format!("#{root_group}"));
    assert!(lead_out["metadata"]["recipients"].as_u64().unwrap() >= 2);
    let team = team_projection(&host.fold(root)).unwrap();
    let lead_inbox: Vec<&str> = team
        .inboxes
        .get("main/lead-1")
        .unwrap()
        .iter()
        .map(|&idx| team.mail[idx].body.as_str())
        .collect();
    assert_eq!(lead_inbox, ["default all hands"]);

    // 2. Leaf child omits `channel`: routes to direct parent DM (`#DM-...`), reaching parent inbox.
    let leaf_out = tool
        .execute(&tool_ctx(worker_1), json!({ "body": "leaf default up" }))
        .await
        .unwrap();
    assert!(
        leaf_out["metadata"]["to"]
            .as_str()
            .unwrap()
            .starts_with("#DM-"),
        "leaf default must route to parent DM: {:?}",
        leaf_out
    );
    assert_eq!(leaf_out["metadata"]["recipients"], 2);
    let team = team_projection(&host.fold(root)).unwrap();
    let lead_inbox: Vec<&str> = team
        .inboxes
        .get("main/lead-1")
        .unwrap()
        .iter()
        .map(|&idx| team.mail[idx].body.as_str())
        .collect();
    assert_eq!(lead_inbox, ["default all hands", "leaf default up"]);
}

/// Evict transient channel policy and mail-consumed keys on `SessionEnd` when
/// idle so long-lived daemons never leak per-session keys.
#[tokio::test]
async fn contract_hook_evicts_channel_policy_on_session_end() {
    use hya_runtime_abi::{NativeHook as _, NativeSessionLifecycleInput};
    let host = MockHost::new();
    let session = SessionId::new();
    host.register_session(session, None);
    host.bundle_storage()
        .set_transient_state(
            crate::service::AGENT_CHANNELS_BUNDLE_ID,
            session,
            crate::contract::CHANNEL_POLICY_KEY,
            Some(serde_json::to_value(allow_all_policy()).unwrap()),
        )
        .unwrap();
    crate::team_contract::mail_consumed(host.as_ref(), session, 7, true);
    assert!(
        crate::team_contract::policy(host.as_ref(), session)
            .unwrap()
            .is_some()
    );
    assert!(
        host.bundle_storage()
            .get_transient_state(
                crate::service::AGENT_CHANNELS_BUNDLE_ID,
                session,
                crate::contract::MAIL_CONSUMED_KEY,
            )
            .unwrap()
            .is_some()
    );

    let service = Arc::new(AgentChannelsService::with_runtime(
        Arc::clone(&host) as Arc<dyn HostRuntime>
    ));
    let hook = crate::contract_hook::ContractHook::new(service);
    assert!(
        hook.hook_points()
            .contains(&hya_runtime_abi::HookPoint::SessionEnd)
    );
    hook.session_end(NativeSessionLifecycleInput { session })
        .await
        .unwrap();
    assert!(
        crate::team_contract::policy(host.as_ref(), session)
            .unwrap()
            .is_none(),
        "CHANNEL_POLICY_KEY must be evicted on SessionEnd"
    );
    assert!(
        host.bundle_storage()
            .get_transient_state(
                crate::service::AGENT_CHANNELS_BUNDLE_ID,
                session,
                crate::contract::MAIL_CONSUMED_KEY,
            )
            .unwrap()
            .is_none(),
        "MAIL_CONSUMED_KEY must be evicted on SessionEnd"
    );
}

mod channel_gaps;
