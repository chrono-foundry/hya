//! A [`HostRuntime`] over [`SessionEngine`](crate::engine::SessionEngine)'s
//! shared handles for engine tests.

use super::*;
pub(crate) use std::sync::Arc;

pub(crate) use async_trait::async_trait;
pub(crate) use hya_bundle::{Bundle, PreparedAgent};
pub(crate) use hya_native_v3_wire::domain::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, Message, ModelRef, OwnerRunId,
    ProjectChanges, ProjectId, Projection, SessionId, now_millis,
};
pub(crate) use hya_tool::host_runtime::{
    AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult, BundleCatalogSummary,
    BundleClaimLease, BundleClaimRequest, BundleStateEntry, ExtensionEntry, ExtensionKind,
    HostError, HostRuntime, ModelCallRequest, ModelCallResponse, ModelStreamChunk, ModelWindowInfo,
    SessionListFilter, SessionSummaryMeta, TurnOutcome, TurnSpawnRequest, TurnStartRequest,
    TurnStatus,
};
pub(crate) use hya_tool::{AgentDef, SkillCatalogEntry};
pub(crate) use serde_json::Value;
pub(crate) use tokio::sync::{broadcast, mpsc, watch};
pub(crate) use tokio_util::sync::CancellationToken;

pub(crate) use crate::engine::bus::EventBus;
pub(crate) use crate::engine::engine::turn_gate::TurnGate;

/// Minimal [`HostRuntime`] exposing store, bus, bundle claims, permission
/// checks, and turn-runner mailbox hooks directly from `SessionEngine`'s shared
/// `Arc` fields.
pub(crate) struct EngineHostRuntime {
    pub(crate) engine: crate::engine::SessionEngine,
    pub(crate) adapter: StoreHostAdapter,
    pub(crate) bus: EventBus,
    pub(crate) transient_state: TransientState,
    pub(crate) staged_events: StagedEvents,
    pub(crate) turn_gate: Arc<TurnGate>,
    pub(crate) permission: hya_tool::PermissionPlane,
}

#[async_trait]
impl HostRuntime for EngineHostRuntime {
    async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
        self.adapter.session_exists(session).await
    }

    async fn read_events(
        &self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        self.adapter.read_events(session, after_seq, limit).await
    }

    async fn append_events(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        let envelopes = self.adapter.append_events(session, claim, events).await?;
        self.engine.publish_envelopes(envelopes.clone());
        Ok(envelopes)
    }

    async fn append_extension_event(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        let envelope = self
            .adapter
            .append_extension_event(session, bundle, kind, payload, claim)
            .await?;
        self.engine.publish_envelopes(vec![envelope.clone()]);
        Ok(envelope)
    }

    async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        self.adapter.read_projection(session).await
    }

    async fn read_extension_state(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        self.adapter.read_extension_state(session, bundle).await
    }

    async fn session_metadata(
        &self,
        session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        self.adapter.session_metadata(session).await
    }

    async fn list_sessions(
        &self,
        _filter: SessionListFilter,
    ) -> Result<Vec<SessionSummaryMeta>, HostError> {
        Err(HostError::Unavailable(
            "list_sessions is not implemented on EngineHostRuntime".into(),
        ))
    }

    async fn find_sessions_with_extension(
        &self,
        bundle: &str,
        kind: &str,
    ) -> Result<Vec<SessionId>, HostError> {
        self.adapter
            .find_sessions_with_extension(bundle, kind)
            .await
    }

    async fn project_changes(
        &self,
        project: ProjectId,
        since_ms: i64,
        limit: usize,
        exclude: Option<SessionId>,
    ) -> Result<ProjectChanges, HostError> {
        self.adapter
            .project_changes(project, since_ms, limit, exclude)
            .await
    }

    async fn append_batch(&self, batch: AppendBatch) -> Result<AppendedBatch, HostError> {
        let result = self.adapter.append_batch(batch).await?;
        self.engine.publish_envelopes(result.envelopes.clone());
        Ok(result)
    }

    fn runtime_owner_id(&self) -> Option<OwnerRunId> {
        Some(self.adapter.runtime_owner())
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
        stage_event(
            &self.staged_events,
            during,
            target,
            bundle,
            kind,
            payload,
            on_commit,
        )
    }

    async fn allowed_workspace_roots(&self) -> Result<Vec<std::path::PathBuf>, HostError> {
        self.adapter.allowed_workspace_roots().await
    }

    fn get_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<Option<Value>, HostError> {
        Ok(get_transient(&self.transient_state, bundle, session, key))
    }

    fn set_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
        value: Option<Value>,
    ) -> Result<(), HostError> {
        set_transient(&self.transient_state, bundle, session, key, value);
        Ok(())
    }

    fn subscribe_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<watch::Receiver<Option<Value>>, HostError> {
        Ok(subscribe_transient(
            &self.transient_state,
            bundle,
            session,
            key,
        ))
    }

    async fn get_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        self.adapter.get_state(bundle, scope, key).await
    }

    async fn put_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: Value,
        expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        self.adapter
            .put_state(bundle, scope, key, value, expected_version)
            .await
    }

    async fn delete_state(&self, bundle: &str, scope: &str, key: &str) -> Result<bool, HostError> {
        self.adapter.delete_state(bundle, scope, key).await
    }

    async fn list_state(
        &self,
        bundle: &str,
        scope: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<BundleStateEntry>, HostError> {
        self.adapter.list_state(bundle, scope, prefix).await
    }

    async fn acquire_claim(
        &self,
        request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        self.adapter.acquire_claim(request).await
    }

    async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        self.adapter.renew_claim(lease, ttl_millis).await
    }

    async fn release_claim(&self, lease: &BundleClaimLease) -> Result<(), HostError> {
        self.adapter.release_claim(lease).await
    }

    async fn read_claim(
        &self,
        bundle: &str,
        resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        self.adapter.read_claim(bundle, resource_key).await
    }

    async fn list_claims(&self, bundle: &str) -> Result<Vec<BundleClaimLease>, HostError> {
        self.adapter.list_claims(bundle).await
    }

    async fn spawn_session(&self, _request: TurnSpawnRequest) -> Result<SessionId, HostError> {
        Err(HostError::Unavailable("engine host runtime".into()))
    }

    async fn list_child_sessions(&self, parent: SessionId) -> Result<Vec<SessionId>, HostError> {
        self.adapter.list_child_sessions(parent).await
    }

    async fn run_turn(
        &self,
        _request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        Err(HostError::Unavailable("engine host runtime".into()))
    }

    async fn spawn_session_and_run(
        &self,
        _request: TurnSpawnRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        Err(HostError::Unavailable("engine host runtime".into()))
    }

    async fn steer_turn(&self, _session: SessionId, _message: String) -> Result<(), HostError> {
        Err(HostError::Unavailable("engine host runtime".into()))
    }

    async fn cancel_turn(
        &self,
        session: SessionId,
        reason: Option<String>,
    ) -> Result<bool, HostError> {
        Ok(self
            .turn_gate
            .cancel(session, finish_cause(reason.as_deref())))
    }

    async fn turn_status(&self, session: SessionId) -> Result<TurnStatus, HostError> {
        if self.turn_gate.is_active(session) {
            Ok(TurnStatus::Running)
        } else {
            Ok(TurnStatus::Idle)
        }
    }

    async fn complete(
        &self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError> {
        Err(HostError::Unavailable("engine host runtime".into()))
    }

    async fn stream(
        &self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
        Err(HostError::Unavailable("engine host runtime".into()))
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

    fn publish(&self, envelope: Envelope) -> Result<(), HostError> {
        self.bus.publish(envelope);
        Ok(())
    }

    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.bus.subscribe())
    }

    async fn publish_extension(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
    ) -> Result<(), HostError> {
        self.bus.publish(Envelope {
            seq: EventSeq(0),
            ts_millis: now_millis(),
            event: Event::Extension {
                session,
                bundle: bundle.to_string(),
                kind: kind.to_string(),
                payload,
            },
        });
        Ok(())
    }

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

    async fn authorize_permission(
        &self,
        action: hya_tool::Action,
        resource: hya_tool::Resource,
        tool: Option<&str>,
        read_only: bool,
    ) -> Result<(), HostError> {
        let fallback = if read_only {
            hya_tool::Mode::Allow
        } else {
            hya_tool::Mode::Ask
        };
        let invocation = tool.map(|name| hya_tool::Invocation::tool(name, fallback));
        self.permission
            .check_non_interactive(action, &resource, invocation.as_ref())
            .await
            .map_err(|error| HostError::PermissionDenied(error.to_string()))
    }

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
        _invocation: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        Err(HostError::Unavailable("engine host runtime".into()))
    }

    async fn invoke_tool(
        &self,
        _session: Option<SessionId>,
        _tool_name: &str,
        _input: Value,
        _cancel: CancellationToken,
    ) -> Result<Value, HostError> {
        Err(HostError::Unavailable("engine host runtime".into()))
    }
}

/// The [`FinishCause`](hya_native_v3_wire::domain::FinishCause) a `cancel_turn` reason names
/// on the wire (`archived`, `leader_failed`, …); other text records `other`
/// and no reason records `user_cancel`.
pub(crate) fn finish_cause(reason: Option<&str>) -> hya_native_v3_wire::domain::FinishCause {
    reason.map_or(
        hya_native_v3_wire::domain::FinishCause::UserCancel,
        |reason| {
            serde_json::from_value(Value::String(reason.to_string()))
                .unwrap_or(hya_native_v3_wire::domain::FinishCause::Other)
        },
    )
}

impl StoreHostAdapter {
    /// Append a single `Event::Extension` to `session`.
    pub(crate) async fn append_extension_event(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        let event = Event::Extension {
            session,
            bundle: bundle.to_string(),
            kind: kind.to_string(),
            payload,
        };
        let mut appended = self.append_events(session, claim, vec![event]).await?;
        appended.pop().ok_or_else(|| {
            HostError::Internal("append_extension_event produced no envelope".into())
        })
    }
}
