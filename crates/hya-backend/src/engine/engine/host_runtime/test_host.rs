//! A [`HostRuntime`] over [`SessionEngine`](crate::engine::SessionEngine)'s
//! shared handles for engine tests.

use super::*;
use futures::future::BoxFuture;
pub(crate) use std::sync::Arc;

pub(crate) use hya_bundle::{Bundle, PreparedAgent};
pub(crate) use hya_native_v3_wire::domain::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, Message, ModelRef, OwnerRunId,
    ProjectChanges, ProjectId, Projection, SessionId, now_millis,
};
pub(crate) use hya_tool::host_runtime::{
    AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult, BundleClaimLease,
    BundleClaimRequest, BundleStateEntry, HostError, HostRuntime, ModelCallRequest,
    ModelCallResponse, ModelStreamChunk, SessionSummaryMeta, TurnOutcome, TurnSpawnRequest,
    TurnStartRequest, TurnStatus,
};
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
    pub(crate) turn_gate: Arc<TurnGate>,
    pub(crate) permission: hya_tool::PermissionPlane,
}

// Boxed by inherent fns outside async_trait's where-clauses (see host_runtime.rs).
impl HostRuntime for EngineHostRuntime {
    fn session_exists<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
    ) -> BoxFuture<'async_trait, Result<bool, HostError>>
    where
        'life0: 'async_trait,
    {
        self.session_exists_body(session)
    }

    fn read_events<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> BoxFuture<'async_trait, Result<Vec<Envelope>, HostError>>
    where
        'life0: 'async_trait,
    {
        self.read_events_body(session, after_seq, limit)
    }

    fn append_events<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> BoxFuture<'async_trait, Result<Vec<Envelope>, HostError>>
    where
        'life0: 'async_trait,
    {
        self.append_events_body(session, claim, events)
    }

    fn append_extension_event<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        session: SessionId,
        bundle: &'life1 str,
        kind: &'life2 str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> BoxFuture<'async_trait, Result<Envelope, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.append_extension_event_body(session, bundle, kind, payload, claim)
    }

    fn read_projection<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
    ) -> BoxFuture<'async_trait, Result<Arc<Projection>, HostError>>
    where
        'life0: 'async_trait,
    {
        self.read_projection_body(session)
    }

    fn session_metadata<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
    ) -> BoxFuture<'async_trait, Result<Option<SessionSummaryMeta>, HostError>>
    where
        'life0: 'async_trait,
    {
        self.session_metadata_body(session)
    }

    fn find_sessions_with_extension<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        bundle: &'life1 str,
        kind: &'life2 str,
    ) -> BoxFuture<'async_trait, Result<Vec<SessionId>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.find_sessions_with_extension_body(bundle, kind)
    }

    fn project_changes<'life0, 'async_trait>(
        &'life0 self,
        project: ProjectId,
        since_ms: i64,
        limit: usize,
        exclude: Option<SessionId>,
    ) -> BoxFuture<'async_trait, Result<ProjectChanges, HostError>>
    where
        'life0: 'async_trait,
    {
        self.project_changes_body(project, since_ms, limit, exclude)
    }

    fn append_batch<'life0, 'async_trait>(
        &'life0 self,
        batch: AppendBatch,
    ) -> BoxFuture<'async_trait, Result<AppendedBatch, HostError>>
    where
        'life0: 'async_trait,
    {
        self.append_batch_body(batch)
    }

    fn runtime_owner_id(&self) -> Option<OwnerRunId> {
        Some(self.adapter.runtime_owner())
    }

    fn allowed_workspace_roots<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, Result<Vec<std::path::PathBuf>, HostError>>
    where
        'life0: 'async_trait,
    {
        self.allowed_workspace_roots_body()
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

    fn get_state<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        bundle: &'life1 str,
        scope: &'life2 str,
        key: &'life3 str,
    ) -> BoxFuture<'async_trait, Result<Option<BundleStateEntry>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
    {
        self.get_state_body(bundle, scope, key)
    }

    fn put_state<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        bundle: &'life1 str,
        scope: &'life2 str,
        key: &'life3 str,
        value: Value,
        expected_version: Option<u64>,
    ) -> BoxFuture<'async_trait, Result<BundleStateEntry, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
    {
        self.put_state_body(bundle, scope, key, value, expected_version)
    }

    fn acquire_claim<'life0, 'async_trait>(
        &'life0 self,
        request: BundleClaimRequest,
    ) -> BoxFuture<'async_trait, Result<BundleClaimLease, HostError>>
    where
        'life0: 'async_trait,
    {
        self.acquire_claim_body(request)
    }

    fn renew_claim<'life0, 'life1, 'async_trait>(
        &'life0 self,
        lease: &'life1 BundleClaimLease,
        ttl_millis: u64,
    ) -> BoxFuture<'async_trait, Result<BundleClaimLease, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.renew_claim_body(lease, ttl_millis)
    }

    fn release_claim<'life0, 'life1, 'async_trait>(
        &'life0 self,
        lease: &'life1 BundleClaimLease,
    ) -> BoxFuture<'async_trait, Result<(), HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.release_claim_body(lease)
    }

    fn read_claim<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        bundle: &'life1 str,
        resource_key: &'life2 str,
    ) -> BoxFuture<'async_trait, Result<Option<BundleClaimLease>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.read_claim_body(bundle, resource_key)
    }

    fn list_claims<'life0, 'life1, 'async_trait>(
        &'life0 self,
        bundle: &'life1 str,
    ) -> BoxFuture<'async_trait, Result<Vec<BundleClaimLease>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.list_claims_body(bundle)
    }

    fn run_turn<'life0, 'async_trait>(
        &'life0 self,
        _request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'async_trait, Result<TurnOutcome, HostError>>
    where
        'life0: 'async_trait,
    {
        self.run_turn_body(_request, _cancel)
    }

    fn spawn_session_and_run<'life0, 'async_trait>(
        &'life0 self,
        _request: TurnSpawnRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'async_trait, Result<TurnOutcome, HostError>>
    where
        'life0: 'async_trait,
    {
        self.spawn_session_and_run_body(_request, _cancel)
    }

    fn cancel_turn<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
        reason: Option<String>,
    ) -> BoxFuture<'async_trait, Result<bool, HostError>>
    where
        'life0: 'async_trait,
    {
        self.cancel_turn_body(session, reason)
    }

    fn turn_status<'life0, 'async_trait>(
        &'life0 self,
        session: SessionId,
    ) -> BoxFuture<'async_trait, Result<TurnStatus, HostError>>
    where
        'life0: 'async_trait,
    {
        self.turn_status_body(session)
    }

    fn complete<'life0, 'async_trait>(
        &'life0 self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'async_trait, Result<ModelCallResponse, HostError>>
    where
        'life0: 'async_trait,
    {
        self.complete_body(_request, _cancel)
    }

    fn stream<'life0, 'async_trait>(
        &'life0 self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<
        'async_trait,
        Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError>,
    >
    where
        'life0: 'async_trait,
    {
        self.stream_body(_request, _cancel)
    }

    fn compact_window<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        _model: &'life1 ModelRef,
        _messages: &'life2 [Message],
    ) -> BoxFuture<'async_trait, Result<Option<String>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.compact_window_body(_model, _messages)
    }

    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.bus.subscribe())
    }

    fn publish_extension<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        session: SessionId,
        bundle: &'life1 str,
        kind: &'life2 str,
        payload: Value,
    ) -> BoxFuture<'async_trait, Result<(), HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
    {
        self.publish_extension_body(session, bundle, kind, payload)
    }

    fn get_agent<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _name: &'life1 AgentName,
        _session: Option<SessionId>,
    ) -> BoxFuture<'async_trait, Result<Option<PreparedAgent>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.get_agent_body(_name, _session)
    }

    fn get_bundle<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _id: &'life1 str,
    ) -> BoxFuture<'async_trait, Result<Option<Bundle>, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.get_bundle_body(_id)
    }

    fn bundle_config<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _bundle_id: &'life1 str,
    ) -> BoxFuture<'async_trait, Result<Value, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.bundle_config_body(_bundle_id)
    }

    fn global_config<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, Result<Value, HostError>>
    where
        'life0: 'async_trait,
    {
        self.global_config_body()
    }

    fn authorize_permission<'life0, 'life1, 'async_trait>(
        &'life0 self,
        action: hya_tool::Action,
        resource: hya_tool::Resource,
        tool: Option<&'life1 str>,
        read_only: bool,
    ) -> BoxFuture<'async_trait, Result<(), HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.authorize_permission_body(action, resource, tool, read_only)
    }

    fn has_bundle<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _bundle_id: &'life1 str,
    ) -> BoxFuture<'async_trait, Result<bool, HostError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        self.has_bundle_body(_bundle_id)
    }

    fn invoke_bundle_api<'life0, 'async_trait>(
        &'life0 self,
        _invocation: BundleApiInvocation,
    ) -> BoxFuture<'async_trait, Result<BundleApiResult, HostError>>
    where
        'life0: 'async_trait,
    {
        self.invoke_bundle_api_body(_invocation)
    }
}

impl EngineHostRuntime {
    fn session_exists_body<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move { self.adapter.session_exists(session).await })
    }

    fn read_events_body<'a>(
        &'a self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> BoxFuture<'a, Result<Vec<Envelope>, HostError>> {
        Box::pin(async move { self.adapter.read_events(session, after_seq, limit).await })
    }

    fn append_events_body<'a>(
        &'a self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<Vec<Envelope>, HostError>> {
        Box::pin(async move {
            let envelopes = self.adapter.append_events(session, claim, events).await?;
            self.engine.publish_envelopes(envelopes.clone());
            Ok(envelopes)
        })
    }

    fn append_extension_event_body<'a>(
        &'a self,
        session: SessionId,
        bundle: &'a str,
        kind: &'a str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> BoxFuture<'a, Result<Envelope, HostError>> {
        Box::pin(async move {
            let envelope = self
                .adapter
                .append_extension_event(session, bundle, kind, payload, claim)
                .await?;
            self.engine.publish_envelopes(vec![envelope.clone()]);
            Ok(envelope)
        })
    }

    fn read_projection_body<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, HostError>> {
        Box::pin(async move { self.adapter.read_projection(session).await })
    }

    fn session_metadata_body<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Option<SessionSummaryMeta>, HostError>> {
        Box::pin(async move { self.adapter.session_metadata(session).await })
    }

    fn find_sessions_with_extension_body<'a>(
        &'a self,
        bundle: &'a str,
        kind: &'a str,
    ) -> BoxFuture<'a, Result<Vec<SessionId>, HostError>> {
        Box::pin(async move {
            self.adapter
                .find_sessions_with_extension(bundle, kind)
                .await
        })
    }

    fn project_changes_body<'a>(
        &'a self,
        project: ProjectId,
        since_ms: i64,
        limit: usize,
        exclude: Option<SessionId>,
    ) -> BoxFuture<'a, Result<ProjectChanges, HostError>> {
        Box::pin(async move {
            self.adapter
                .project_changes(project, since_ms, limit, exclude)
                .await
        })
    }

    fn append_batch_body<'a>(
        &'a self,
        batch: AppendBatch,
    ) -> BoxFuture<'a, Result<AppendedBatch, HostError>> {
        Box::pin(async move {
            let result = self.adapter.append_batch(batch).await?;
            self.engine.publish_envelopes(result.envelopes.clone());
            Ok(result)
        })
    }

    fn allowed_workspace_roots_body<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<Vec<std::path::PathBuf>, HostError>> {
        Box::pin(async move { self.adapter.allowed_workspace_roots().await })
    }

    fn get_state_body<'a>(
        &'a self,
        bundle: &'a str,
        scope: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<BundleStateEntry>, HostError>> {
        Box::pin(async move { self.adapter.get_state(bundle, scope, key).await })
    }

    fn put_state_body<'a>(
        &'a self,
        bundle: &'a str,
        scope: &'a str,
        key: &'a str,
        value: Value,
        expected_version: Option<u64>,
    ) -> BoxFuture<'a, Result<BundleStateEntry, HostError>> {
        Box::pin(async move {
            self.adapter
                .put_state(bundle, scope, key, value, expected_version)
                .await
        })
    }

    fn acquire_claim_body<'a>(
        &'a self,
        request: BundleClaimRequest,
    ) -> BoxFuture<'a, Result<BundleClaimLease, HostError>> {
        Box::pin(async move { self.adapter.acquire_claim(request).await })
    }

    fn renew_claim_body<'a>(
        &'a self,
        lease: &'a BundleClaimLease,
        ttl_millis: u64,
    ) -> BoxFuture<'a, Result<BundleClaimLease, HostError>> {
        Box::pin(async move { self.adapter.renew_claim(lease, ttl_millis).await })
    }

    fn release_claim_body<'a>(
        &'a self,
        lease: &'a BundleClaimLease,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move { self.adapter.release_claim(lease).await })
    }

    fn read_claim_body<'a>(
        &'a self,
        bundle: &'a str,
        resource_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<BundleClaimLease>, HostError>> {
        Box::pin(async move { self.adapter.read_claim(bundle, resource_key).await })
    }

    fn list_claims_body<'a>(
        &'a self,
        bundle: &'a str,
    ) -> BoxFuture<'a, Result<Vec<BundleClaimLease>, HostError>> {
        Box::pin(async move { self.adapter.list_claims(bundle).await })
    }

    fn run_turn_body<'a>(
        &'a self,
        _request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnOutcome, HostError>> {
        Box::pin(async move { Err(HostError::Unavailable("engine host runtime".into())) })
    }

    fn spawn_session_and_run_body<'a>(
        &'a self,
        _request: TurnSpawnRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnOutcome, HostError>> {
        Box::pin(async move { Err(HostError::Unavailable("engine host runtime".into())) })
    }

    fn cancel_turn_body<'a>(
        &'a self,
        session: SessionId,
        reason: Option<String>,
    ) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            Ok(self
                .turn_gate
                .cancel(session, finish_cause(reason.as_deref())))
        })
    }

    fn turn_status_body<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<TurnStatus, HostError>> {
        Box::pin(async move {
            if self.turn_gate.is_active(session) {
                Ok(TurnStatus::Running)
            } else {
                Ok(TurnStatus::Idle)
            }
        })
    }

    fn complete_body<'a>(
        &'a self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<ModelCallResponse, HostError>> {
        Box::pin(async move { Err(HostError::Unavailable("engine host runtime".into())) })
    }

    fn stream_body<'a>(
        &'a self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError>> {
        Box::pin(async move { Err(HostError::Unavailable("engine host runtime".into())) })
    }

    fn compact_window_body<'a>(
        &'a self,
        _model: &'a ModelRef,
        _messages: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, HostError>> {
        Box::pin(async move { Ok(None) })
    }

    fn publish_extension_body<'a>(
        &'a self,
        session: SessionId,
        bundle: &'a str,
        kind: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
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
        })
    }

    fn get_agent_body<'a>(
        &'a self,
        _name: &'a AgentName,
        _session: Option<SessionId>,
    ) -> BoxFuture<'a, Result<Option<PreparedAgent>, HostError>> {
        Box::pin(async move { Ok(None) })
    }

    fn get_bundle_body<'a>(
        &'a self,
        _id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Bundle>, HostError>> {
        Box::pin(async move { Ok(None) })
    }

    fn bundle_config_body<'a>(
        &'a self,
        _bundle_id: &'a str,
    ) -> BoxFuture<'a, Result<Value, HostError>> {
        Box::pin(async move { Ok(Value::Null) })
    }

    fn global_config_body<'a>(&'a self) -> BoxFuture<'a, Result<Value, HostError>> {
        Box::pin(async move { Ok(Value::Null) })
    }

    fn authorize_permission_body<'a>(
        &'a self,
        action: hya_tool::Action,
        resource: hya_tool::Resource,
        tool: Option<&'a str>,
        read_only: bool,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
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
        })
    }

    fn has_bundle_body<'a>(
        &'a self,
        _bundle_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move { Ok(false) })
    }

    fn invoke_bundle_api_body<'a>(
        &'a self,
        _invocation: BundleApiInvocation,
    ) -> BoxFuture<'a, Result<BundleApiResult, HostError>> {
        Box::pin(async move { Err(HostError::Unavailable("engine host runtime".into())) })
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
