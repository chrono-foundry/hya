//! A [`HostRuntime`] over [`SessionEngine`](crate::engine::SessionEngine)'s
//! shared handles for engine tests.

use super::*;
use futures::future::BoxFuture;
pub(crate) use std::sync::Arc;

pub(crate) use crate::bundle::{Bundle, PreparedAgent};
pub(crate) use crate::tool::host_runtime::{
    AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult, BundleClaimLease,
    BundleClaimRequest, BundleStateEntry, HostError, HostRuntime, ModelCallRequest,
    ModelCallResponse, ModelStreamChunk, SessionSummaryMeta, TurnOutcome, TurnSpawnRequest,
    TurnStartRequest, TurnStatus,
};
pub(crate) use hya_native_v3_wire::domain::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, Message, ModelRef, OwnerRunId,
    ProjectChanges, ProjectId, Projection, SessionId, now_millis,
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
    pub(crate) permission: crate::tool::PermissionPlane,
}

impl HostRuntime for EngineHostRuntime {
    fn session_exists<'a>(&'a self, session: SessionId) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move { self.adapter.session_exists(session).await })
    }

    fn read_events<'a>(
        &'a self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> BoxFuture<'a, Result<Vec<Envelope>, HostError>> {
        Box::pin(async move { self.adapter.read_events(session, after_seq, limit).await })
    }

    fn append_events<'a>(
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

    fn append_extension_event<'a>(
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

    fn read_projection<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, HostError>> {
        Box::pin(async move { self.adapter.read_projection(session).await })
    }

    fn session_metadata<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Option<SessionSummaryMeta>, HostError>> {
        Box::pin(async move { self.adapter.session_metadata(session).await })
    }

    fn find_sessions_with_extension<'a>(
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

    fn project_changes<'a>(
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

    fn append_batch<'a>(
        &'a self,
        batch: AppendBatch,
    ) -> BoxFuture<'a, Result<AppendedBatch, HostError>> {
        Box::pin(async move {
            let result = self.adapter.append_batch(batch).await?;
            self.engine.publish_envelopes(result.envelopes.clone());
            Ok(result)
        })
    }

    fn runtime_owner_id(&self) -> Option<OwnerRunId> {
        Some(self.adapter.runtime_owner())
    }

    fn allowed_workspace_roots<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<Vec<std::path::PathBuf>, HostError>> {
        Box::pin(async move { self.adapter.allowed_workspace_roots().await })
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

    fn get_state<'a>(
        &'a self,
        bundle: &'a str,
        scope: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<BundleStateEntry>, HostError>> {
        Box::pin(async move { self.adapter.get_state(bundle, scope, key).await })
    }

    fn put_state<'a>(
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

    fn acquire_claim<'a>(
        &'a self,
        request: BundleClaimRequest,
    ) -> BoxFuture<'a, Result<BundleClaimLease, HostError>> {
        Box::pin(async move { self.adapter.acquire_claim(request).await })
    }

    fn renew_claim<'a>(
        &'a self,
        lease: &'a BundleClaimLease,
        ttl_millis: u64,
    ) -> BoxFuture<'a, Result<BundleClaimLease, HostError>> {
        Box::pin(async move { self.adapter.renew_claim(lease, ttl_millis).await })
    }

    fn release_claim<'a>(
        &'a self,
        lease: &'a BundleClaimLease,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move { self.adapter.release_claim(lease).await })
    }

    fn read_claim<'a>(
        &'a self,
        bundle: &'a str,
        resource_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<BundleClaimLease>, HostError>> {
        Box::pin(async move { self.adapter.read_claim(bundle, resource_key).await })
    }

    fn list_claims<'a>(
        &'a self,
        bundle: &'a str,
    ) -> BoxFuture<'a, Result<Vec<BundleClaimLease>, HostError>> {
        Box::pin(async move { self.adapter.list_claims(bundle).await })
    }

    fn run_turn<'a>(
        &'a self,
        _request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnOutcome, HostError>> {
        Box::pin(async move { Err(HostError::Unavailable("engine host runtime".into())) })
    }

    fn spawn_session_and_run<'a>(
        &'a self,
        _request: TurnSpawnRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnOutcome, HostError>> {
        Box::pin(async move { Err(HostError::Unavailable("engine host runtime".into())) })
    }

    fn cancel_turn<'a>(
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

    fn turn_status<'a>(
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

    fn complete<'a>(
        &'a self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<ModelCallResponse, HostError>> {
        Box::pin(async move { Err(HostError::Unavailable("engine host runtime".into())) })
    }

    fn stream<'a>(
        &'a self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError>> {
        Box::pin(async move { Err(HostError::Unavailable("engine host runtime".into())) })
    }

    fn compact_window<'a>(
        &'a self,
        _model: &'a ModelRef,
        _messages: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, HostError>> {
        Box::pin(async move { Ok(None) })
    }

    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.bus.subscribe())
    }

    fn publish_extension<'a>(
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

    fn get_agent<'a>(
        &'a self,
        _name: &'a AgentName,
        _session: Option<SessionId>,
    ) -> BoxFuture<'a, Result<Option<PreparedAgent>, HostError>> {
        Box::pin(async move { Ok(None) })
    }

    fn get_bundle<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<Option<Bundle>, HostError>> {
        Box::pin(async move { Ok(None) })
    }

    fn bundle_config<'a>(&'a self, _bundle_id: &'a str) -> BoxFuture<'a, Result<Value, HostError>> {
        Box::pin(async move { Ok(Value::Null) })
    }

    fn global_config<'a>(&'a self) -> BoxFuture<'a, Result<Value, HostError>> {
        Box::pin(async move { Ok(Value::Null) })
    }

    fn authorize_permission<'a>(
        &'a self,
        action: crate::tool::Action,
        resource: crate::tool::Resource,
        tool: Option<&'a str>,
        read_only: bool,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let fallback = if read_only {
                crate::tool::Mode::Allow
            } else {
                crate::tool::Mode::Ask
            };
            let invocation = tool.map(|name| crate::tool::Invocation::tool(name, fallback));
            self.permission
                .check_non_interactive(action, &resource, invocation.as_ref())
                .await
                .map_err(|error| HostError::PermissionDenied(error.to_string()))
        })
    }

    fn has_bundle<'a>(&'a self, _bundle_id: &'a str) -> BoxFuture<'a, Result<bool, HostError>> {
        Box::pin(async move { Ok(false) })
    }

    fn invoke_bundle_api<'a>(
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
