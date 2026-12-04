//! Bundle-identity-bound [`HostRuntime`] wrapper.
//!
//! Every native bundle receives a [`ScopedHostRuntime`] pinned to its own
//! canonical `bundle_id` so writes to `bundle_state`, `transient_state`,
//! `stage_extension_event`, `append_extension_event`, `publish_extension`, and
//! `bundle_claim` (including `append_batch` claim mutations) cannot spoof
//! another bundle's namespace. Legitimate cross-bundle reads and observations
//! remain open.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hya_native_v3_wire::domain::{
    ActorClaim, Envelope, Event, EventSeq, FinishCause, OwnerRunId, ProjectChanges, ProjectId,
    Projection, SESSION_FENCE_CLAIMS, SessionId,
};
use serde_json::Value;
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

use super::error::HostError;
use super::host::{
    AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult, BundleClaimLease,
    BundleClaimRequest, BundleStateEntry, ExtensionEntry, ExtensionKind, HostBundleStorage,
    HostCatalogReader, HostEventBus, HostExtensionRegistry, HostModelCaller, HostRuntime,
    HostSessionStore, HostTurnRunner, SessionListFilter, SessionSummaryMeta, TurnAdmission,
    TurnOutcome, TurnSpawnRequest, TurnStartRequest, TurnStatus,
};

/// Metadata key naming the owning bundle of a shared [`SESSION_FENCE_CLAIMS`] lease.
const FENCE_HOLDER_KEY: &str = "holder";

/// Upper bound on tracked single-use prepared foreign events per bundle handle.
const MAX_PREPARED_EVENTS: usize = 4096;

/// A [`HostRuntime`] handle bound to one owning bundle's canonical identity.
///
/// Write operations that carry a bundle namespace argument verify that the
/// caller targets its own `bundle_id` (or, for [`SESSION_FENCE_CLAIMS`] leases,
/// carries `metadata.holder == bundle_id`). In [`HostSessionStore::append_batch`],
/// a foreign-bundle [`Event::Extension`] is permitted only when it matches and
/// consumes a single-use grant recorded when that exact target bundle returned
/// the event in a 2xx [`HostExtensionRegistry::invoke_bundle_api`] reply.
/// Mismatches fail with [`HostError::PermissionDenied`]. Read and observation
/// methods delegate transparently to the underlying host runtime.
#[derive(Clone)]
pub struct ScopedHostRuntime {
    bundle_id: String,
    inner: Arc<dyn HostRuntime>,
    prepared_events: Arc<Mutex<HashMap<Vec<u8>, usize>>>,
}

impl ScopedHostRuntime {
    /// Wrap `inner` in a bundle-scoped handle bound to `bundle_id`.
    #[must_use]
    pub fn new(bundle_id: impl Into<String>, inner: Arc<dyn HostRuntime>) -> Self {
        Self {
            bundle_id: bundle_id.into(),
            inner,
            prepared_events: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn record_prepared_events(&self, target_bundle: &str, body: &Value) {
        let Some(items) = body.get("events").and_then(Value::as_array) else {
            return;
        };
        let mut keys = Vec::new();
        for item in items {
            let Ok(event) = serde_json::from_value::<Event>(item.clone()) else {
                continue;
            };
            if let Event::Extension { bundle, .. } = &event
                && bundle == target_bundle
                && let Ok(key) = serde_json::to_vec(&event)
            {
                keys.push(key);
            }
        }
        if keys.is_empty() {
            return;
        }
        let mut grants = self
            .prepared_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if grants.len() >= MAX_PREPARED_EVENTS {
            grants.clear();
        }
        for key in keys {
            *grants.entry(key).or_insert(0) += 1;
        }
    }

    /// Construct an `Arc<dyn HostRuntime>` scoped to `bundle_id`.
    #[must_use]
    pub fn for_bundle(
        bundle_id: impl Into<String>,
        inner: Arc<dyn HostRuntime>,
    ) -> Arc<dyn HostRuntime> {
        Arc::new(Self::new(bundle_id, inner))
    }

    /// Owning bundle identity bound to this handle.
    #[must_use]
    pub fn bundle_id(&self) -> &str {
        &self.bundle_id
    }

    fn require_own_bundle(&self, target: &str, op: &str) -> Result<(), HostError> {
        if target == self.bundle_id {
            Ok(())
        } else {
            Err(HostError::PermissionDenied(format!(
                "bundle `{}` cannot perform `{op}` in namespace `{target}`",
                self.bundle_id
            )))
        }
    }

    fn require_claim_write(
        &self,
        bundle: &str,
        metadata: &Value,
        op: &str,
    ) -> Result<(), HostError> {
        if bundle == self.bundle_id {
            return Ok(());
        }
        if bundle == SESSION_FENCE_CLAIMS {
            let holder = metadata.get(FENCE_HOLDER_KEY).and_then(Value::as_str);
            if holder == Some(self.bundle_id.as_str()) {
                return Ok(());
            }
            return Err(HostError::PermissionDenied(format!(
                "bundle `{}` cannot perform `{op}` on `{SESSION_FENCE_CLAIMS}` lease with holder `{}`",
                self.bundle_id,
                holder.unwrap_or("<missing>")
            )));
        }
        Err(HostError::PermissionDenied(format!(
            "bundle `{}` cannot perform `{op}` in claim namespace `{bundle}`",
            self.bundle_id
        )))
    }

    /// For shared [`SESSION_FENCE_CLAIMS`] operations targeting `resource_key`,
    /// verify that any stored active lease's `metadata.holder` matches
    /// `self.bundle_id`.
    async fn require_session_fence_owner(
        &self,
        resource_key: &str,
        op: &str,
    ) -> Result<(), HostError> {
        if let Some(existing) = self
            .inner
            .bundle_storage()
            .read_claim(SESSION_FENCE_CLAIMS, resource_key)
            .await?
        {
            let stored_holder = existing
                .metadata
                .get(FENCE_HOLDER_KEY)
                .and_then(Value::as_str);
            if stored_holder != Some(self.bundle_id.as_str()) {
                return Err(HostError::PermissionDenied(format!(
                    "bundle `{}` cannot perform `{op}` on `{SESSION_FENCE_CLAIMS}` lease owned by `{}`",
                    self.bundle_id,
                    stored_holder.unwrap_or("<missing>")
                )));
            }
        }
        Ok(())
    }

    /// Validate both the caller-supplied lease metadata and, for shared
    /// [`SESSION_FENCE_CLAIMS`] leases, the stored active lease's `holder` so a
    /// foreign bundle cannot forge `lease.metadata["holder"]` to renew or
    /// release another bundle's active fence.
    async fn require_claim_lease_owner(
        &self,
        lease: &BundleClaimLease,
        op: &str,
    ) -> Result<(), HostError> {
        self.require_claim_write(&lease.bundle, &lease.metadata, op)?;
        if lease.bundle == SESSION_FENCE_CLAIMS {
            self.require_session_fence_owner(&lease.resource_key, op)
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl HostSessionStore for ScopedHostRuntime {
    async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
        self.inner.session_store().session_exists(session).await
    }

    async fn read_events(
        &self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        self.inner
            .session_store()
            .read_events(session, after_seq, limit)
            .await
    }

    async fn append_events(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        for event in &events {
            if let Event::Extension { bundle, .. } = event {
                self.require_own_bundle(bundle, "append_events")?;
            }
        }
        self.inner
            .session_store()
            .append_events(session, claim, events)
            .await
    }

    async fn append_extension_event(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        self.require_own_bundle(bundle, "append_extension_event")?;
        self.inner
            .session_store()
            .append_extension_event(session, bundle, kind, payload, claim)
            .await
    }

    async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        self.inner.session_store().read_projection(session).await
    }

    async fn read_extension_state(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        self.inner
            .session_store()
            .read_extension_state(session, bundle)
            .await
    }

    async fn session_metadata(
        &self,
        session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        self.inner.session_store().session_metadata(session).await
    }

    async fn list_sessions(
        &self,
        filter: SessionListFilter,
    ) -> Result<Vec<SessionSummaryMeta>, HostError> {
        self.inner.session_store().list_sessions(filter).await
    }

    fn runtime_owner_id(&self) -> Option<OwnerRunId> {
        self.inner.session_store().runtime_owner_id()
    }

    async fn find_sessions_with_extension(
        &self,
        bundle: &str,
        kind: &str,
    ) -> Result<Vec<SessionId>, HostError> {
        self.inner
            .session_store()
            .find_sessions_with_extension(bundle, kind)
            .await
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
        self.require_own_bundle(bundle, "stage_extension_event")?;
        self.inner
            .session_store()
            .stage_extension_event(during, target, bundle, kind, payload, on_commit)
    }

    async fn append_batch(&self, batch: AppendBatch) -> Result<AppendedBatch, HostError> {
        let mut needed_grants: HashMap<Vec<u8>, usize> = HashMap::new();
        for (_, event) in &batch.events {
            if let Event::Extension { bundle, .. } = event
                && bundle != &self.bundle_id
            {
                let key = serde_json::to_vec(event)
                    .map_err(|error| HostError::InvalidInput(error.to_string()))?;
                *needed_grants.entry(key).or_insert(0) += 1;
            }
        }
        for req in &batch.acquire {
            self.require_claim_write(&req.bundle, &req.metadata, "append_batch.acquire")?;
        }
        for lease in &batch.release {
            self.require_claim_lease_owner(lease, "append_batch.release")
                .await?;
        }
        if !needed_grants.is_empty() {
            let mut grants = self
                .prepared_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (key, need) in &needed_grants {
                if grants.get(key).copied().unwrap_or(0) < *need {
                    let target = batch
                        .events
                        .iter()
                        .find_map(|(_, ev)| match ev {
                            Event::Extension { bundle, .. } if bundle != &self.bundle_id => {
                                Some(bundle.as_str())
                            }
                            _ => None,
                        })
                        .unwrap_or("<foreign>");
                    return Err(HostError::PermissionDenied(format!(
                        "bundle `{}` cannot perform `append_batch.events` in namespace `{target}`",
                        self.bundle_id
                    )));
                }
            }
            for (key, need) in needed_grants {
                if let Some(count) = grants.get_mut(&key) {
                    *count -= need;
                    if *count == 0 {
                        grants.remove(&key);
                    }
                }
            }
        }
        self.inner.session_store().append_batch(batch).await
    }

    async fn project_changes(
        &self,
        project: ProjectId,
        since_ms: i64,
        limit: usize,
        exclude: Option<SessionId>,
    ) -> Result<ProjectChanges, HostError> {
        self.inner
            .session_store()
            .project_changes(project, since_ms, limit, exclude)
            .await
    }

    async fn allowed_workspace_roots(&self) -> Result<Vec<std::path::PathBuf>, HostError> {
        self.inner.session_store().allowed_workspace_roots().await
    }
}

#[async_trait]
impl HostBundleStorage for ScopedHostRuntime {
    fn get_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<Option<Value>, HostError> {
        self.inner
            .bundle_storage()
            .get_transient_state(bundle, session, key)
    }

    fn set_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
        value: Option<Value>,
    ) -> Result<(), HostError> {
        self.require_own_bundle(bundle, "set_transient_state")?;
        self.inner
            .bundle_storage()
            .set_transient_state(bundle, session, key, value)
    }

    fn subscribe_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<watch::Receiver<Option<Value>>, HostError> {
        self.inner
            .bundle_storage()
            .subscribe_transient_state(bundle, session, key)
    }

    async fn get_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        self.inner
            .bundle_storage()
            .get_state(bundle, scope, key)
            .await
    }

    async fn put_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: Value,
        expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        self.require_own_bundle(bundle, "put_state")?;
        self.inner
            .bundle_storage()
            .put_state(bundle, scope, key, value, expected_version)
            .await
    }

    async fn delete_state(&self, bundle: &str, scope: &str, key: &str) -> Result<bool, HostError> {
        self.require_own_bundle(bundle, "delete_state")?;
        self.inner
            .bundle_storage()
            .delete_state(bundle, scope, key)
            .await
    }

    async fn list_state(
        &self,
        bundle: &str,
        scope: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<BundleStateEntry>, HostError> {
        self.inner
            .bundle_storage()
            .list_state(bundle, scope, prefix)
            .await
    }

    async fn acquire_claim(
        &self,
        request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        self.require_claim_write(&request.bundle, &request.metadata, "acquire_claim")?;
        self.inner.bundle_storage().acquire_claim(request).await
    }

    async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        self.require_claim_lease_owner(lease, "renew_claim").await?;
        self.inner
            .bundle_storage()
            .renew_claim(lease, ttl_millis)
            .await
    }

    async fn release_claim(&self, lease: &BundleClaimLease) -> Result<(), HostError> {
        self.require_claim_lease_owner(lease, "release_claim")
            .await?;
        self.inner.bundle_storage().release_claim(lease).await
    }

    async fn read_claim(
        &self,
        bundle: &str,
        resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        self.inner
            .bundle_storage()
            .read_claim(bundle, resource_key)
            .await
    }

    async fn list_claims(&self, bundle: &str) -> Result<Vec<BundleClaimLease>, HostError> {
        self.inner.bundle_storage().list_claims(bundle).await
    }
}

#[async_trait]
impl HostEventBus for ScopedHostRuntime {
    fn publish(&self, envelope: Envelope) -> Result<(), HostError> {
        if let Event::Extension { bundle, .. } = &envelope.event {
            self.require_own_bundle(bundle, "publish")?;
        }
        self.inner.event_bus().publish(envelope)
    }

    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        self.inner.event_bus().subscribe()
    }

    async fn publish_extension(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
    ) -> Result<(), HostError> {
        self.require_own_bundle(bundle, "publish_extension")?;
        self.inner
            .event_bus()
            .publish_extension(session, bundle, kind, payload)
            .await
    }
}

#[async_trait]
impl HostExtensionRegistry for ScopedHostRuntime {
    async fn list_extensions(
        &self,
        kind: Option<ExtensionKind>,
    ) -> Result<Vec<ExtensionEntry>, HostError> {
        self.inner.extension_registry().list_extensions(kind).await
    }

    async fn has_bundle(&self, bundle_id: &str) -> Result<bool, HostError> {
        self.inner.extension_registry().has_bundle(bundle_id).await
    }

    async fn invoke_bundle_api(
        &self,
        call: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        let target_bundle = call.bundle.clone();
        let reply = self
            .inner
            .extension_registry()
            .invoke_bundle_api(call)
            .await?;
        if (200..300).contains(&reply.status) {
            self.record_prepared_events(&target_bundle, &reply.body);
        }
        Ok(reply)
    }

    async fn invoke_tool(
        &self,
        session: Option<SessionId>,
        tool_name: &str,
        input: Value,
        cancel: CancellationToken,
    ) -> Result<Value, HostError> {
        self.inner
            .extension_registry()
            .invoke_tool(session, tool_name, input, cancel)
            .await
    }

    async fn has_hook(&self, session: Option<SessionId>, point: &str) -> Result<bool, HostError> {
        self.inner
            .extension_registry()
            .has_hook(session, point)
            .await
    }

    async fn invoke_hook(
        &self,
        session: Option<SessionId>,
        point: &str,
        input: Value,
    ) -> Result<Option<Value>, HostError> {
        self.inner
            .extension_registry()
            .invoke_hook(session, point, input)
            .await
    }
}

#[async_trait]
impl HostTurnRunner for ScopedHostRuntime {
    async fn spawn_session(&self, request: TurnSpawnRequest) -> Result<SessionId, HostError> {
        self.inner.turn_runner().spawn_session(request).await
    }

    async fn list_child_sessions(&self, parent: SessionId) -> Result<Vec<SessionId>, HostError> {
        self.inner.turn_runner().list_child_sessions(parent).await
    }

    async fn run_turn(
        &self,
        request: TurnStartRequest,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        self.inner.turn_runner().run_turn(request, cancel).await
    }

    async fn run_turn_with_admission(
        &self,
        request: TurnStartRequest,
        admission: Arc<dyn TurnAdmission>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        self.inner
            .turn_runner()
            .run_turn_with_admission(request, admission, cancel)
            .await
    }

    async fn stop_fenced_sidecar(&self, claim: ActorClaim) -> Result<(), HostError> {
        self.require_session_fence_owner(&claim.actor_id.to_string(), "stop_fenced_sidecar")
            .await?;
        self.inner.turn_runner().stop_fenced_sidecar(claim).await
    }

    async fn spawn_session_and_run(
        &self,
        request: TurnSpawnRequest,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        self.inner
            .turn_runner()
            .spawn_session_and_run(request, cancel)
            .await
    }

    async fn steer_turn(&self, session: SessionId, message: String) -> Result<(), HostError> {
        self.inner.turn_runner().steer_turn(session, message).await
    }

    async fn cancel_turn(
        &self,
        session: SessionId,
        reason: Option<String>,
    ) -> Result<bool, HostError> {
        self.inner.turn_runner().cancel_turn(session, reason).await
    }

    async fn turn_status(&self, session: SessionId) -> Result<TurnStatus, HostError> {
        self.inner.turn_runner().turn_status(session).await
    }

    async fn user_text(&self, session: SessionId, text: String) -> Result<String, HostError> {
        self.inner.turn_runner().user_text(session, text).await
    }

    fn drain_cause(&self) -> Option<FinishCause> {
        self.inner.turn_runner().drain_cause()
    }
}

impl HostRuntime for ScopedHostRuntime {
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
        self.inner.model_caller()
    }

    fn event_bus(&self) -> &dyn HostEventBus {
        self
    }

    fn catalog_reader(&self) -> &dyn HostCatalogReader {
        self.inner.catalog_reader()
    }

    fn extension_registry(&self) -> &dyn HostExtensionRegistry {
        self
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::super::host::{
        BundleCatalogSummary, ExtensionEntry, ExtensionKind, ModelCallRequest, ModelCallResponse,
        ModelStreamChunk, ModelWindowInfo, ScopeCatalogSnapshot, SessionListFilter,
        SessionSummaryMeta, TurnOutcome, TurnSpawnRequest, TurnStartRequest, TurnStatus,
    };
    use super::*;
    use crate::{AgentDef, SkillCatalogEntry};
    use hya_native_v3_wire::domain::bundle::{Bundle, PreparedAgent};
    use hya_native_v3_wire::domain::{AgentName, EventSeq, ModelRef};
    use serde_json::json;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct StubHost {
        claims: Mutex<HashMap<(String, String), BundleClaimLease>>,
    }

    #[async_trait]
    impl HostSessionStore for StubHost {
        async fn session_exists(&self, _: SessionId) -> Result<bool, HostError> {
            Ok(true)
        }
        async fn read_events(
            &self,
            _: SessionId,
            _: Option<EventSeq>,
            _: Option<usize>,
        ) -> Result<Vec<Envelope>, HostError> {
            Ok(Vec::new())
        }
        async fn append_events(
            &self,
            _: SessionId,
            _: Option<ActorClaim>,
            events: Vec<Event>,
        ) -> Result<Vec<Envelope>, HostError> {
            Ok(events
                .into_iter()
                .enumerate()
                .map(|(idx, event)| Envelope {
                    seq: EventSeq((idx + 1) as u64),
                    ts_millis: 1,
                    event,
                })
                .collect())
        }
        async fn append_extension_event(
            &self,
            session: SessionId,
            bundle: &str,
            kind: &str,
            payload: Value,
            _: Option<ActorClaim>,
        ) -> Result<Envelope, HostError> {
            Ok(Envelope {
                seq: EventSeq(1),
                ts_millis: 1,
                event: Event::Extension {
                    session,
                    bundle: bundle.to_string(),
                    kind: kind.to_string(),
                    payload,
                },
            })
        }
        async fn read_projection(&self, _: SessionId) -> Result<Arc<Projection>, HostError> {
            Ok(Arc::new(Projection::default()))
        }
        async fn read_extension_state(
            &self,
            _: SessionId,
            _: &str,
        ) -> Result<Option<Value>, HostError> {
            Ok(None)
        }
        async fn session_metadata(
            &self,
            _: SessionId,
        ) -> Result<Option<SessionSummaryMeta>, HostError> {
            Ok(None)
        }
        async fn list_sessions(
            &self,
            _: SessionListFilter,
        ) -> Result<Vec<SessionSummaryMeta>, HostError> {
            Ok(Vec::new())
        }
        fn stage_extension_event(
            &self,
            _: SessionId,
            _: SessionId,
            _: &str,
            _: &str,
            _: Value,
            _: Option<Box<dyn FnOnce() + Send>>,
        ) -> Result<(), HostError> {
            Ok(())
        }
        async fn append_batch(&self, _: AppendBatch) -> Result<AppendedBatch, HostError> {
            Ok(AppendedBatch {
                envelopes: Vec::new(),
                acquired: Vec::new(),
            })
        }
        async fn allowed_workspace_roots(&self) -> Result<Vec<std::path::PathBuf>, HostError> {
            Ok(vec![std::path::PathBuf::from("/workspace/alpha")])
        }
    }

    #[async_trait]
    impl HostBundleStorage for StubHost {
        async fn get_state(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Option<BundleStateEntry>, HostError> {
            Ok(None)
        }
        async fn put_state(
            &self,
            bundle: &str,
            scope: &str,
            key: &str,
            value: Value,
            _: Option<u64>,
        ) -> Result<BundleStateEntry, HostError> {
            Ok(BundleStateEntry {
                bundle: bundle.to_string(),
                scope: scope.to_string(),
                key: key.to_string(),
                value,
                version: 1,
                updated_at_millis: 1,
            })
        }
        async fn delete_state(&self, _: &str, _: &str, _: &str) -> Result<bool, HostError> {
            Ok(true)
        }
        async fn list_state(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
        ) -> Result<Vec<BundleStateEntry>, HostError> {
            Ok(Vec::new())
        }
        fn get_transient_state(
            &self,
            _: &str,
            _: SessionId,
            _: &str,
        ) -> Result<Option<Value>, HostError> {
            Ok(None)
        }
        fn set_transient_state(
            &self,
            _: &str,
            _: SessionId,
            _: &str,
            _: Option<Value>,
        ) -> Result<(), HostError> {
            Ok(())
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
                expires_at_millis: 0,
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
            _: u64,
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
        async fn list_claims(&self, bundle: &str) -> Result<Vec<BundleClaimLease>, HostError> {
            Ok(self
                .claims
                .lock()
                .unwrap()
                .iter()
                .filter(|((b, _), _)| b == bundle)
                .map(|(_, lease)| lease.clone())
                .collect())
        }
    }

    #[async_trait]
    impl HostTurnRunner for StubHost {
        async fn run_turn(
            &self,
            _: TurnStartRequest,
            _: CancellationToken,
        ) -> Result<TurnOutcome, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn spawn_session(&self, _: TurnSpawnRequest) -> Result<SessionId, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn spawn_session_and_run(
            &self,
            _: TurnSpawnRequest,
            _: CancellationToken,
        ) -> Result<TurnOutcome, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn steer_turn(&self, _: SessionId, _: String) -> Result<(), HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn cancel_turn(&self, _: SessionId, _: Option<String>) -> Result<bool, HostError> {
            Ok(false)
        }
        async fn turn_status(&self, _: SessionId) -> Result<TurnStatus, HostError> {
            Ok(TurnStatus::Idle)
        }
    }

    #[async_trait]
    impl HostModelCaller for StubHost {
        async fn complete(
            &self,
            _: ModelCallRequest,
            _: CancellationToken,
        ) -> Result<ModelCallResponse, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn stream(
            &self,
            _: ModelCallRequest,
            _: CancellationToken,
        ) -> Result<mpsc::Receiver<Result<ModelStreamChunk, HostError>>, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn compact_window(
            &self,
            _: &ModelRef,
            _: &[hya_native_v3_wire::domain::Message],
        ) -> Result<Option<String>, HostError> {
            Ok(None)
        }
        async fn model_window(&self, _: &ModelRef) -> Result<Option<ModelWindowInfo>, HostError> {
            Ok(None)
        }
        async fn model_catalog(
            &self,
        ) -> Result<super::super::host::ModelCatalogSnapshot, HostError> {
            Ok(super::super::host::ModelCatalogSnapshot {
                default_model: ModelRef::new("hya/offline"),
                providers: vec!["hya".into()],
                models: Vec::new(),
                categories: std::collections::BTreeMap::new(),
            })
        }
    }

    #[async_trait]
    impl HostEventBus for StubHost {
        fn publish(&self, _: Envelope) -> Result<(), HostError> {
            Ok(())
        }
        fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
            let (tx, rx) = broadcast::channel(4);
            drop(tx);
            Ok(rx)
        }
        async fn publish_extension(
            &self,
            _: SessionId,
            _: &str,
            _: &str,
            _: Value,
        ) -> Result<(), HostError> {
            Ok(())
        }
    }

    #[async_trait]
    impl HostCatalogReader for StubHost {
        async fn list_agents(&self, _: Option<SessionId>) -> Result<Vec<AgentDef>, HostError> {
            Ok(Vec::new())
        }
        async fn get_agent(
            &self,
            _: &AgentName,
            _: Option<SessionId>,
        ) -> Result<Option<PreparedAgent>, HostError> {
            Ok(None)
        }
        async fn list_skills(
            &self,
            _: Option<SessionId>,
        ) -> Result<Vec<SkillCatalogEntry>, HostError> {
            Ok(Vec::new())
        }
        async fn list_bundles(&self) -> Result<Vec<BundleCatalogSummary>, HostError> {
            Ok(Vec::new())
        }
        async fn get_bundle(&self, _: &str) -> Result<Option<Bundle>, HostError> {
            Ok(None)
        }
        async fn bundle_config(&self, _: &str) -> Result<Value, HostError> {
            Ok(Value::Null)
        }
        async fn global_config(&self) -> Result<Value, HostError> {
            Ok(Value::Null)
        }
        async fn resolve_scope_catalog(
            &self,
            _: Option<SessionId>,
            _: Option<&std::path::Path>,
        ) -> Result<ScopeCatalogSnapshot, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
        async fn authorize_permission(
            &self,
            _: crate::Action,
            _: crate::Resource,
            _: Option<&str>,
            _: bool,
        ) -> Result<(), HostError> {
            Ok(())
        }
    }

    #[async_trait]
    impl HostExtensionRegistry for StubHost {
        async fn list_extensions(
            &self,
            _: Option<ExtensionKind>,
        ) -> Result<Vec<ExtensionEntry>, HostError> {
            Ok(Vec::new())
        }
        async fn has_bundle(&self, _: &str) -> Result<bool, HostError> {
            Ok(false)
        }
        async fn invoke_bundle_api(
            &self,
            call: super::super::host::BundleApiInvocation,
        ) -> Result<super::super::host::BundleApiResult, HostError> {
            if call.path == "/prepare" {
                let session = call.session.unwrap_or_default();
                let prepared = Event::Extension {
                    session,
                    bundle: call.bundle.clone(),
                    kind: "prepared".into(),
                    payload: call.body.clone(),
                };
                // Also include a spoofed third-party event to verify ScopedHostRuntime ignores it.
                let spoof = Event::Extension {
                    session,
                    bundle: "acme/gamma".into(),
                    kind: "spoof".into(),
                    payload: json!({}),
                };
                return Ok(super::super::host::BundleApiResult {
                    status: 200,
                    body: json!({ "events": [prepared, spoof] }),
                });
            }
            Err(HostError::Unavailable("stub".into()))
        }
        async fn invoke_tool(
            &self,
            _: Option<SessionId>,
            _: &str,
            _: Value,
            _: CancellationToken,
        ) -> Result<Value, HostError> {
            Err(HostError::Unavailable("stub".into()))
        }
    }

    impl HostRuntime for StubHost {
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

    #[tokio::test]
    async fn scoped_host_runtime_blocks_cross_bundle_writes_and_allows_reads() {
        let host: Arc<dyn HostRuntime> = Arc::new(StubHost::default());
        let scoped = ScopedHostRuntime::for_bundle("acme/alpha", Arc::clone(&host));
        let scoped_beta = ScopedHostRuntime::for_bundle("acme/beta", host);
        let session = SessionId::new();

        // Cross-bundle reads stay open.
        assert!(
            scoped
                .bundle_storage()
                .get_state("acme/beta", "s", "k")
                .await
                .is_ok()
        );
        assert!(
            scoped
                .bundle_storage()
                .list_state("acme/beta", "s", None)
                .await
                .is_ok()
        );
        assert!(
            scoped
                .bundle_storage()
                .get_transient_state("acme/beta", session, "k")
                .is_ok()
        );
        assert!(
            scoped
                .bundle_storage()
                .read_claim("acme/beta", "k")
                .await
                .is_ok()
        );
        assert!(
            scoped
                .bundle_storage()
                .list_claims("acme/beta")
                .await
                .is_ok()
        );

        // Own-bundle writes succeed.
        assert!(
            scoped
                .bundle_storage()
                .put_state("acme/alpha", "s", "k", json!(1), None)
                .await
                .is_ok()
        );
        assert!(
            scoped
                .bundle_storage()
                .delete_state("acme/alpha", "s", "k")
                .await
                .is_ok()
        );
        assert!(
            scoped
                .bundle_storage()
                .set_transient_state("acme/alpha", session, "k", Some(json!(true)))
                .is_ok()
        );
        assert!(
            scoped
                .session_store()
                .append_extension_event(session, "acme/alpha", "ping", json!({}), None)
                .await
                .is_ok()
        );
        assert!(
            scoped
                .session_store()
                .stage_extension_event(session, session, "acme/alpha", "ping", json!({}), None)
                .is_ok()
        );
        assert!(
            scoped
                .event_bus()
                .publish_extension(session, "acme/alpha", "ping", json!({}))
                .await
                .is_ok()
        );

        // Cross-bundle writes are rejected with PermissionDenied.
        assert!(matches!(
            scoped
                .bundle_storage()
                .put_state("acme/beta", "s", "k", json!(1), None)
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped
                .bundle_storage()
                .delete_state("acme/beta", "s", "k")
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped.bundle_storage().set_transient_state(
                "acme/beta",
                session,
                "k",
                Some(json!(true))
            ),
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped
                .session_store()
                .append_extension_event(session, "acme/beta", "ping", json!({}), None)
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped
                .session_store()
                .append_events(
                    session,
                    None,
                    vec![Event::Extension {
                        session,
                        bundle: "acme/beta".into(),
                        kind: "spoof".into(),
                        payload: json!({}),
                    }],
                )
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped.session_store().stage_extension_event(
                session,
                session,
                "acme/beta",
                "spoof",
                json!({}),
                None
            ),
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped
                .event_bus()
                .publish_extension(session, "acme/beta", "spoof", json!({}))
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped.event_bus().publish(Envelope {
                seq: EventSeq(1),
                ts_millis: 1,
                event: Event::Extension {
                    session,
                    bundle: "acme/beta".into(),
                    kind: "spoof".into(),
                    payload: json!({}),
                },
            }),
            Err(HostError::PermissionDenied(_))
        ));

        // Claims: foreign bundle rejected; SESSION_FENCE_CLAIMS requires matching holder.
        assert!(matches!(
            scoped
                .bundle_storage()
                .acquire_claim(BundleClaimRequest {
                    bundle: "acme/beta".into(),
                    resource_key: "r".into(),
                    owner_id: "o".into(),
                    ttl_millis: 1000,
                    metadata: json!({}),
                })
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped
                .bundle_storage()
                .acquire_claim(BundleClaimRequest {
                    bundle: hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS.into(),
                    resource_key: session.to_string(),
                    owner_id: "o".into(),
                    ttl_millis: 1000,
                    metadata: json!({ "holder": "acme/beta" }),
                })
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        let fence_lease = scoped
            .bundle_storage()
            .acquire_claim(BundleClaimRequest {
                bundle: hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS.into(),
                resource_key: session.to_string(),
                owner_id: "o".into(),
                ttl_millis: 1000,
                metadata: json!({ "holder": "acme/alpha" }),
            })
            .await
            .expect("matching holder in SESSION_FENCE_CLAIMS is allowed");
        assert!(
            scoped
                .bundle_storage()
                .renew_claim(&fence_lease, 1000)
                .await
                .is_ok()
        );
        assert!(
            scoped
                .bundle_storage()
                .release_claim(&fence_lease)
                .await
                .is_ok()
        );

        // append_batch enforces namespace on events, acquire, and release.
        assert!(matches!(
            scoped
                .session_store()
                .append_batch(AppendBatch {
                    events: vec![(
                        session,
                        Event::Extension {
                            session,
                            bundle: "acme/beta".into(),
                            kind: "spoof".into(),
                            payload: json!({}),
                        }
                    )],
                    ..Default::default()
                })
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped
                .session_store()
                .append_batch(AppendBatch {
                    acquire: vec![BundleClaimRequest {
                        bundle: "acme/beta".into(),
                        resource_key: "r".into(),
                        owner_id: "o".into(),
                        ttl_millis: 1000,
                        metadata: json!({}),
                    }],
                    ..Default::default()
                })
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped
                .session_store()
                .append_batch(AppendBatch {
                    release: vec![BundleClaimLease {
                        bundle: hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS.into(),
                        resource_key: session.to_string(),
                        owner_id: "o".into(),
                        epoch: 1,
                        expires_at_millis: 0,
                        metadata: json!({ "holder": "acme/beta" }),
                    }],
                    ..Default::default()
                })
                .await,
            Err(HostError::PermissionDenied(_))
        ));

        // Single-use prepared foreign event from invoke_bundle_api:
        // exact match allowed ONCE; tampered, replayed, or third-party spoof rejected.
        let reply = scoped
            .extension_registry()
            .invoke_bundle_api(BundleApiInvocation {
                bundle: "acme/beta".into(),
                method: hya_native_v3_wire::domain::bundle::ApiMethod::Post,
                session: Some(session),
                path: "/prepare".into(),
                query: Default::default(),
                body: json!({ "n": 7 }),
            })
            .await
            .unwrap();
        let events: Vec<Event> = serde_json::from_value(reply.body["events"].clone()).unwrap();
        let beta_event = events[0].clone();
        let gamma_spoof = events[1].clone();

        // Third-party event bundled in beta's reply is NOT granted.
        assert!(matches!(
            scoped
                .session_store()
                .append_batch(AppendBatch {
                    events: vec![(session, gamma_spoof)],
                    ..Default::default()
                })
                .await,
            Err(HostError::PermissionDenied(_))
        ));

        // Tampered payload is NOT granted.
        let tampered = Event::Extension {
            session,
            bundle: "acme/beta".into(),
            kind: "prepared".into(),
            payload: json!({ "n": 8 }),
        };
        assert!(matches!(
            scoped
                .session_store()
                .append_batch(AppendBatch {
                    events: vec![(session, tampered)],
                    ..Default::default()
                })
                .await,
            Err(HostError::PermissionDenied(_))
        ));

        // Exact prepared event succeeds once, then replay is rejected.
        assert!(
            scoped
                .session_store()
                .append_batch(AppendBatch {
                    events: vec![(session, beta_event.clone())],
                    ..Default::default()
                })
                .await
                .is_ok()
        );
        assert!(matches!(
            scoped
                .session_store()
                .append_batch(AppendBatch {
                    events: vec![(session, beta_event)],
                    ..Default::default()
                })
                .await,
            Err(HostError::PermissionDenied(_))
        ));

        // Stored-holder enforcement on SESSION_FENCE_CLAIMS:
        // bundle B reads A's active fence lease, forges `metadata.holder = "acme/beta"`,
        // and tries to renew/release/append_batch.release it -> MUST be rejected!
        let active_alpha = scoped
            .bundle_storage()
            .acquire_claim(BundleClaimRequest {
                bundle: SESSION_FENCE_CLAIMS.into(),
                resource_key: session.to_string(),
                owner_id: "alpha-owner".into(),
                ttl_millis: 60_000,
                metadata: json!({ "holder": "acme/alpha" }),
            })
            .await
            .unwrap();
        let mut forged = scoped_beta
            .bundle_storage()
            .read_claim(SESSION_FENCE_CLAIMS, &session.to_string())
            .await
            .unwrap()
            .expect("cross-bundle read_claim sees active fence");
        assert_eq!(forged.owner_id, active_alpha.owner_id);
        forged.metadata = json!({ "holder": "acme/beta" });
        assert!(matches!(
            scoped_beta
                .bundle_storage()
                .renew_claim(&forged, 60_000)
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped_beta.bundle_storage().release_claim(&forged).await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(matches!(
            scoped_beta
                .session_store()
                .append_batch(AppendBatch {
                    release: vec![forged],
                    ..Default::default()
                })
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        // Foreign bundle B cannot stop A's fenced sidecar via `stop_fenced_sidecar`
        // while A owns the active `SESSION_FENCE_CLAIMS` lease; owning bundle A can,
        // and once released a stale stop call delegates as a harmless no-op.
        let alpha_claim = ActorClaim {
            actor_id: session,
            owner_run_id: OwnerRunId::new(),
            epoch: hya_native_v3_wire::domain::ActorEpoch::from_storage(active_alpha.epoch),
        };
        assert!(matches!(
            scoped_beta
                .turn_runner()
                .stop_fenced_sidecar(alpha_claim)
                .await,
            Err(HostError::PermissionDenied(_))
        ));
        assert!(
            scoped
                .turn_runner()
                .stop_fenced_sidecar(alpha_claim)
                .await
                .is_ok()
        );
        // Owning bundle A can still renew and release its own active fence.
        assert!(
            scoped
                .bundle_storage()
                .renew_claim(&active_alpha, 60_000)
                .await
                .is_ok()
        );
        assert!(
            scoped
                .bundle_storage()
                .release_claim(&active_alpha)
                .await
                .is_ok()
        );
        // After release (`read_claim` returns `Ok(None)`), stop_fenced_sidecar is a no-op.
        assert!(
            scoped
                .turn_runner()
                .stop_fenced_sidecar(alpha_claim)
                .await
                .is_ok()
        );
        // Workspace roots and permission authorization forward through ScopedHostRuntime.
        assert_eq!(
            scoped
                .session_store()
                .allowed_workspace_roots()
                .await
                .unwrap(),
            vec![std::path::PathBuf::from("/workspace/alpha")]
        );
        assert!(
            scoped
                .catalog_reader()
                .authorize_permission(
                    crate::Action::custom("lsp"),
                    crate::Resource::Path("/workspace/alpha".into()),
                    Some("lsp"),
                    true,
                )
                .await
                .is_ok()
        );
        assert_eq!(
            scoped
                .model_caller()
                .model_catalog()
                .await
                .unwrap()
                .default_model,
            ModelRef::new("hya/offline")
        );
    }
}
