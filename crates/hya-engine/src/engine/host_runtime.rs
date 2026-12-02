//! Shared store-backed [`HostRuntime`] storage adapter ([`StoreHostAdapter`])
//! and lightweight [`EngineHostRuntime`] backed by [`SessionEngine`]'s shared
//! store, bus, and turn-gate handles.
//!
//! Both `hya-engine` and `hya-app` delegate their session-store, `bundle_state`,
//! and `bundle_claim` operations to [`StoreHostAdapter`] so storage encoding,
//! paged event reads, indexed child-session lookups, optimistic-concurrency CAS,
//! and batch validation live in one place.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use hya_bundle::{Bundle, PreparedAgent};
use hya_proto::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, Message, ModelRef, OwnerRunId,
    ProjectChanges, ProjectId, ProjectSessionChange, Projection, SessionId, now_millis,
};
use hya_runtime_abi::{
    AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult, BundleCatalogSummary,
    BundleClaimLease, BundleClaimRequest, BundleStateEntry, ExtensionEntry, ExtensionKind,
    HostBundleStorage, HostCatalogReader, HostError, HostEventBus, HostExtensionRegistry,
    HostModelCaller, HostRuntime, HostSessionStore, HostTurnRunner, ModelCallRequest,
    ModelCallResponse, ModelStreamChunk, ModelWindowInfo, SessionListFilter, SessionSummaryMeta,
    TurnOutcome, TurnSpawnRequest, TurnStartRequest, TurnStatus,
};
use hya_store::{BundleClaim, SessionStore, StoreError};
use hya_tool::{AgentDef, SkillCatalogEntry};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::turn_gate::TurnGate;
use crate::bus::EventBus;
use crate::store_bridge::SessionStoreExt as _;

type TransientKey = (SessionId, String, String);
pub(super) type TransientState = Arc<RwLock<HashMap<TransientKey, watch::Sender<Option<Value>>>>>;

/// An extension event an after-hook staged for the tool result being committed.
pub(crate) struct StagedEvent {
    pub(crate) event: Event,
    pub(crate) on_commit: Option<Box<dyn FnOnce() + Send>>,
}

/// Staged events per session; a session has an entry only while its tool
/// result runs its after-hooks.
pub(super) type StagedEvents = Arc<Mutex<HashMap<SessionId, Vec<StagedEvent>>>>;

pub(super) fn stage_event(
    staged: &StagedEvents,
    during: SessionId,
    target: SessionId,
    bundle: &str,
    kind: &str,
    payload: Value,
    on_commit: Option<Box<dyn FnOnce() + Send>>,
) -> Result<(), HostError> {
    staged
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_mut(&during)
        .ok_or_else(|| {
            HostError::InvalidInput(format!(
                "session `{during}` has no tool result in its after-hooks"
            ))
        })?
        .push(StagedEvent {
            event: Event::Extension {
                session: target,
                bundle: bundle.to_string(),
                kind: kind.to_string(),
                payload,
            },
            on_commit,
        });
    Ok(())
}

pub(super) fn get_transient(
    state: &TransientState,
    bundle: &str,
    session: SessionId,
    key: &str,
) -> Option<Value> {
    state
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(session, bundle.to_owned(), key.to_owned()))
        .and_then(|slot| slot.borrow().clone())
}

pub(super) fn set_transient(
    state: &TransientState,
    bundle: &str,
    session: SessionId,
    key: &str,
    value: Option<Value>,
) {
    let mut entries = state
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (session, bundle.to_owned(), key.to_owned());
    let remove = value.is_none();
    match entries.entry(key) {
        std::collections::hash_map::Entry::Vacant(entry) if !remove => {
            entry.insert(watch::channel(value).0);
        }
        std::collections::hash_map::Entry::Occupied(entry) => {
            if remove && entry.get().receiver_count() == 0 {
                entry.remove();
            } else {
                entry.get().send_if_modified(|current| {
                    if *current == value {
                        return false;
                    }
                    *current = value;
                    true
                });
            }
        }
        std::collections::hash_map::Entry::Vacant(_) => {}
    }
}

pub(super) fn subscribe_transient(
    state: &TransientState,
    bundle: &str,
    session: SessionId,
    key: &str,
) -> watch::Receiver<Option<Value>> {
    state
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry((session, bundle.to_owned(), key.to_owned()))
        .or_insert_with(|| watch::channel(None).0)
        .subscribe()
}

/// Reclaim all transient-state entries owned by deleted `sessions` and prune
/// dead `None`-valued watch slots with zero active receivers.
pub(super) fn sweep_transient(state: &TransientState, sessions: &[SessionId]) {
    let mut entries = state
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.retain(|(session, _, _), sender| {
        if sessions.contains(session) {
            return false;
        }
        !(sender.receiver_count() == 0 && sender.borrow().is_none())
    });
}

/// Remove any leftover staged-event slots for deleted `sessions`.
pub(super) fn sweep_staged(staged: &StagedEvents, sessions: &[SessionId]) {
    let mut map = staged
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for session in sessions {
        map.remove(session);
    }
}

// ---------------------------------------------------------------------------
// Unified StoreHostAdapter — shared by EngineHostRuntime and AppHostRuntime
// ---------------------------------------------------------------------------

/// Single store-backed storage adapter implementing session log, projection,
/// `bundle_state` (injective `(bundle, scope, key)` + real monotonic CAS),
/// `bundle_claim`, and indexed child-session reads over [`SessionStore`].
#[derive(Clone)]
pub struct StoreHostAdapter {
    store: SessionStore,
    runtime_owner: OwnerRunId,
}

impl StoreHostAdapter {
    /// Construct a store-backed host adapter for `store` and `runtime_owner`.
    #[must_use]
    pub fn new(store: SessionStore, runtime_owner: OwnerRunId) -> Self {
        Self {
            store,
            runtime_owner,
        }
    }

    /// Underlying [`SessionStore`].
    #[must_use]
    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// Stable process-instance owner id.
    #[must_use]
    pub fn runtime_owner(&self) -> OwnerRunId {
        self.runtime_owner
    }

    /// Check whether `session` exists without folding its projection.
    pub async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
        self.store
            .session_exists(session)
            .await
            .map_err(map_store_err)
    }

    /// Read a sequence page using SQLite `replay_page`.
    pub async fn read_events(
        &self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        let after = after_seq.map_or(0, |seq| seq.0);
        let page_limit = match limit {
            Some(max) => u32::try_from(max).unwrap_or(u32::MAX),
            None => 0,
        };
        self.store
            .replay_page(session, after, page_limit)
            .await
            .map_err(map_store_err)
    }

    /// Append events to `session`, optionally fenced by `claim` (enforcing
    /// `claim.actor_id == session`).
    pub async fn append_events(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        match claim {
            Some(claim) => self
                .store
                .commit_fenced(&claim, session, events)
                .await
                .map_err(map_core_err),
            None => {
                if events.iter().any(|event| event.session() != Some(session)) {
                    return Err(HostError::InvalidInput(
                        "append_events event session mismatch".to_string(),
                    ));
                }
                self.store
                    .append_events(session, events)
                    .await
                    .map_err(map_store_err)
            }
        }
    }

    /// Append a single `Event::Extension` to `session`.
    pub async fn append_extension_event(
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

    /// Read the shared folded projection for `session`.
    pub async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        self.store
            .read_projection_shared(session)
            .await
            .map_err(map_store_err)
    }

    /// Read folded extension state for `(session, bundle)`.
    pub async fn read_extension_state(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        let projection = self.read_projection(session).await?;
        Ok(projection.extensions.get(bundle).cloned())
    }

    /// Read summary metadata derived from `session`'s projection.
    pub async fn session_metadata(
        &self,
        session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        let projection = self.read_projection(session).await?;
        if projection.last_seq == 0 {
            return Ok(None);
        }
        let s = &projection.session;
        Ok(Some(SessionSummaryMeta {
            session,
            parent: s.parent,
            agent: s.agent.clone(),
            model: s.model.clone(),
            workdir: s.workdir.clone(),
            title: s.title.clone(),
            project: s.project,
            archived: s.archived.is_some(),
            metadata: Value::Null,
            event_count: projection.last_seq,
        }))
    }

    /// List direct children of `parent` via the indexed `session.parent_id` column.
    pub async fn list_child_sessions(
        &self,
        parent: SessionId,
    ) -> Result<Vec<SessionId>, HostError> {
        self.store
            .list_child_sessions(parent)
            .await
            .map_err(map_store_err)
    }

    /// Find all sessions whose event log contains an `Event::Extension` matching `(bundle, kind)`.
    pub async fn find_sessions_with_extension(
        &self,
        bundle: &str,
        kind: &str,
    ) -> Result<Vec<SessionId>, HostError> {
        let mut tx = self
            .store
            .begin_transaction()
            .await
            .map_err(map_store_err)?;
        let sessions = SessionStore::find_sessions_with_extension_event(&mut tx, bundle, kind)
            .await
            .map_err(map_store_err)?;
        tx.commit().await.map_err(map_store_err)?;
        Ok(sessions)
    }

    /// Read recent project session and file changes.
    pub async fn project_changes(
        &self,
        project: ProjectId,
        since_ms: i64,
        limit: usize,
        exclude: Option<SessionId>,
    ) -> Result<ProjectChanges, HostError> {
        let sessions = self
            .store
            .list_sessions_in_since(project, since_ms, limit, exclude)
            .await
            .map_err(map_store_err)?
            .into_iter()
            .map(|row| ProjectSessionChange {
                session: row.session,
                updated_ms: row.updated_millis,
            })
            .collect();
        let files = self
            .store
            .project_file_changes(project, since_ms, limit, exclude)
            .await
            .map_err(map_store_err)?;
        Ok(ProjectChanges { sessions, files })
    }

    /// Commit `batch` atomically after verifying every `(session, event)` tuple
    /// has `event.session() == Some(session)`.
    pub async fn append_batch(&self, batch: AppendBatch) -> Result<AppendedBatch, HostError> {
        let AppendBatch {
            fence,
            expect,
            events,
            acquire,
            release,
        } = batch;
        for (session, event) in &events {
            if event.session() != Some(*session) {
                return Err(HostError::InvalidInput(format!(
                    "append_batch event session {:?} does not match target session `{session}`",
                    event.session()
                )));
            }
        }
        let mut tx = self
            .store
            .begin_transaction()
            .await
            .map_err(map_store_err)?;
        if let Some(claim) = &fence {
            crate::store_bridge::fence_actor_claim(&mut tx, claim)
                .await
                .map_err(map_store_err)?;
        }
        hya_store::expect_last_seqs_in_transaction(&mut tx, &expect)
            .await
            .map_err(map_store_err)?;
        let now = now_millis();
        let mut acquired = Vec::with_capacity(acquire.len());
        for request in acquire {
            let row = SessionStore::acquire_bundle_claim_in_tx_at(
                &mut tx,
                &request.bundle,
                &request.resource_key,
                &request.owner_id,
                (request.ttl_millis > 0).then_some(request.ttl_millis),
                Some(&request.metadata),
                now,
            )
            .await
            .map_err(map_store_err)?;
            acquired.push(claim_to_lease(row));
        }
        let mut envelopes = Vec::with_capacity(events.len());
        for (session, event) in events {
            envelopes.push(
                hya_store::append_event_in_transaction(&mut tx, session, event)
                    .await
                    .map_err(map_store_err)?,
            );
        }
        for lease in &release {
            SessionStore::release_bundle_claim_in_tx_at(&mut tx, &lease_to_claim(lease), now)
                .await
                .map_err(map_store_err)?;
        }
        tx.commit().await.map_err(map_store_err)?;
        Ok(AppendedBatch {
            envelopes,
            acquired,
        })
    }

    /// Registered project roots and active (non-archived) session working
    /// directories known to the store.
    pub async fn allowed_workspace_roots(&self) -> Result<Vec<std::path::PathBuf>, HostError> {
        let mut roots = std::collections::BTreeSet::new();
        let projects = self
            .store
            .list_projects()
            .await
            .map_err(|error| HostError::Storage(error.to_string()))?;
        for summary in projects {
            for root in summary.project.roots {
                let path = std::path::PathBuf::from(root);
                if path.is_absolute() {
                    roots.insert(path);
                }
            }
        }
        let sessions = self
            .store
            .list_sessions()
            .await
            .map_err(|error| HostError::Storage(error.to_string()))?;
        for info in sessions {
            let Ok(projection) = self.store.read_projection_shared(info.session).await else {
                continue;
            };
            if projection.session.is_archived() {
                continue;
            }
            if let Some(workdir) = projection.session.workdir.as_deref() {
                let path = std::path::PathBuf::from(workdir);
                if path.is_absolute() {
                    roots.insert(path);
                }
            }
        }
        Ok(roots.into_iter().collect())
    }

    /// Read one `bundle_state` entry by injective `(bundle, scope, key)`.
    pub async fn get_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        let row = self
            .store
            .get_scoped_bundle_state_entry(bundle, scope, key)
            .await
            .map_err(map_store_err)?;
        row.map(decode_state_entry).transpose()
    }

    /// Write one `bundle_state` entry enforcing `expected_version` CAS.
    pub async fn put_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: Value,
        expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        let bytes = serde_json::to_vec(&value)
            .map_err(|error| HostError::InvalidInput(error.to_string()))?;
        let row = self
            .store
            .put_scoped_bundle_state(bundle, scope, key, &bytes, expected_version)
            .await
            .map_err(map_store_err)?;
        Ok(BundleStateEntry {
            bundle: row.bundle,
            scope: row.scope,
            key: row.key,
            value,
            version: row.version,
            updated_at_millis: row.updated_at,
        })
    }

    /// Delete one `bundle_state` entry by injective `(bundle, scope, key)`.
    pub async fn delete_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<bool, HostError> {
        self.store
            .delete_scoped_bundle_state(bundle, scope, key)
            .await
            .map_err(map_store_err)
    }

    /// List `bundle_state` entries under injective `(bundle, scope)` matching optional `prefix`.
    pub async fn list_state(
        &self,
        bundle: &str,
        scope: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<BundleStateEntry>, HostError> {
        let rows = self
            .store
            .list_scoped_bundle_state(bundle, scope, prefix)
            .await
            .map_err(map_store_err)?;
        rows.into_iter().map(decode_state_entry).collect()
    }

    /// Acquire a fenced lease in `bundle_claim`.
    pub async fn acquire_claim(
        &self,
        request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        let ttl = (request.ttl_millis > 0).then_some(request.ttl_millis);
        let row = self
            .store
            .acquire_bundle_claim(
                &request.bundle,
                &request.resource_key,
                &request.owner_id,
                ttl,
                Some(&request.metadata),
            )
            .await
            .map_err(map_store_err)?;
        Ok(claim_to_lease(row))
    }

    /// Renew an active fenced lease in `bundle_claim`.
    pub async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        let claim = lease_to_claim(lease);
        let ttl = (ttl_millis > 0).then_some(ttl_millis);
        let row = self
            .store
            .renew_bundle_claim(&claim, ttl, None)
            .await
            .map_err(map_store_err)?;
        Ok(claim_to_lease(row))
    }

    /// Release an active fenced lease in `bundle_claim`.
    pub async fn release_claim(&self, lease: &BundleClaimLease) -> Result<(), HostError> {
        let claim = lease_to_claim(lease);
        self.store
            .release_bundle_claim(&claim)
            .await
            .map_err(map_store_err)
    }

    /// Read the active non-expired claim for `(bundle, resource_key)`, if any.
    pub async fn read_claim(
        &self,
        bundle: &str,
        resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        let row = self
            .store
            .get_bundle_claim_at(bundle, resource_key, now_millis())
            .await
            .map_err(map_store_err)?;
        Ok(row.map(claim_to_lease))
    }

    /// List all active non-expired claims owned by `bundle`.
    pub async fn list_claims(&self, bundle: &str) -> Result<Vec<BundleClaimLease>, HostError> {
        let rows = self
            .store
            .list_active_bundle_claims_at(bundle, now_millis())
            .await
            .map_err(map_store_err)?;
        Ok(rows.into_iter().map(claim_to_lease).collect())
    }
}

fn decode_state_entry(row: hya_store::BundleStateEntry) -> Result<BundleStateEntry, HostError> {
    let value = serde_json::from_slice(&row.value)
        .map_err(|error| HostError::Storage(error.to_string()))?;
    Ok(BundleStateEntry {
        bundle: row.bundle,
        scope: row.scope,
        key: row.key,
        value,
        version: row.version,
        updated_at_millis: row.updated_at,
    })
}

/// Minimal [`HostRuntime`] exposing store, bus, bundle claims, permission
/// checks, and turn-runner mailbox hooks directly from `SessionEngine`'s shared
/// `Arc` fields.
pub(crate) struct EngineHostRuntime {
    pub(crate) engine: super::SessionEngine,
    pub(crate) adapter: StoreHostAdapter,
    pub(crate) bus: EventBus,
    pub(super) transient_state: TransientState,
    pub(super) staged_events: StagedEvents,
    pub(crate) turn_gate: Arc<TurnGate>,
    pub(crate) permission: hya_tool::PermissionPlane,
}

#[async_trait]
impl HostSessionStore for EngineHostRuntime {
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
}

#[async_trait]
impl HostBundleStorage for EngineHostRuntime {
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
}

#[async_trait]
impl HostTurnRunner for EngineHostRuntime {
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
}

#[async_trait]
impl HostModelCaller for EngineHostRuntime {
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
}

#[async_trait]
impl HostEventBus for EngineHostRuntime {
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
}

#[async_trait]
impl HostCatalogReader for EngineHostRuntime {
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
}

#[async_trait]
impl HostExtensionRegistry for EngineHostRuntime {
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

impl HostRuntime for EngineHostRuntime {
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

fn claim_to_lease(row: BundleClaim) -> BundleClaimLease {
    BundleClaimLease {
        bundle: row.bundle,
        resource_key: row.claim_key,
        owner_id: row.owner,
        epoch: row.epoch,
        expires_at_millis: row.expires_at.unwrap_or(i64::MAX),
        metadata: row.metadata,
    }
}

fn lease_to_claim(lease: &BundleClaimLease) -> BundleClaim {
    BundleClaim {
        bundle: lease.bundle.clone(),
        claim_key: lease.resource_key.clone(),
        owner: lease.owner_id.clone(),
        epoch: lease.epoch,
        expires_at: (lease.expires_at_millis != i64::MAX).then_some(lease.expires_at_millis),
        metadata: lease.metadata.clone(),
        acquired_at: 0,
        updated_at: 0,
    }
}

/// The [`FinishCause`](hya_proto::FinishCause) a `cancel_turn` reason names
/// on the wire (`archived`, `leader_failed`, …); other text records `other`
/// and no reason records `user_cancel`.
pub(crate) fn finish_cause(reason: Option<&str>) -> hya_proto::FinishCause {
    reason.map_or(hya_proto::FinishCause::UserCancel, |reason| {
        serde_json::from_value(Value::String(reason.to_string()))
            .unwrap_or(hya_proto::FinishCause::Other)
    })
}

fn map_store_err(error: StoreError) -> HostError {
    match error {
        StoreError::BundleStateConflict { .. }
        | StoreError::StaleSessionSeq { .. }
        | StoreError::BundleClaimConflict { .. } => HostError::Conflict(error.to_string()),
        StoreError::StaleBundleClaim { .. } => HostError::StaleClaim(error.to_string()),
        StoreError::BundleStateData(msg)
        | StoreError::BundleClaimData(msg)
        | StoreError::InvalidEvent(msg) => HostError::InvalidInput(msg),
        other => HostError::Storage(other.to_string()),
    }
}

fn map_core_err(error: crate::CoreError) -> HostError {
    match error {
        crate::CoreError::Store(store) => map_store_err(store),
        crate::CoreError::Invalid(msg) => HostError::InvalidInput(msg),
        crate::CoreError::Tool(error) if matches!(&*error, hya_tool::ToolError::Overloaded(_)) => {
            HostError::Unavailable(error.to_string())
        }
        other => HostError::Internal(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    async fn session_tree_lists_direct_children() {
        let store = SessionStore::connect_memory().await.unwrap();
        let (permission, _rx) =
            hya_tool::PermissionPlane::new(hya_tool::PermissionRules::default());
        let engine = crate::SessionEngine::new(
            store,
            Arc::new(hya_provider::ProviderRouter::new()),
            crate::test_support::runtime(hya_tool::ToolRegistry::default()),
            permission,
            EventBus::default(),
        );
        let create = |parent| {
            engine.create(crate::CreateSession {
                parent,
                agent: AgentName::new("build"),
                model: ModelRef::new("fake"),
                project: None,
                workdir: "/tmp".into(),
                kind: hya_proto::SessionKind::Project,
            })
        };
        let root = create(None).await.unwrap();
        let child = create(Some(root)).await.unwrap();
        let leaf = create(Some(child)).await.unwrap();
        let sibling = create(Some(root)).await.unwrap();
        let host = engine.host_runtime();
        let turns = host.turn_runner();

        assert_eq!(
            turns.list_child_sessions(root).await.unwrap(),
            vec![child, sibling]
        );
        assert_eq!(turns.list_child_sessions(child).await.unwrap(), vec![leaf]);
        assert!(turns.list_child_sessions(leaf).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn transient_state_watches_only_its_bundle_session_and_key() {
        const BUNDLE: &str = "test/bundle";
        const KEY: &str = "key";
        let state = TransientState::default();
        let session = SessionId::new();
        let mut changes = subscribe_transient(&state, BUNDLE, session, KEY);
        assert!(changes.borrow_and_update().is_none());
        set_transient(
            &state,
            "other/bundle",
            session,
            KEY,
            Some(Value::Bool(true)),
        );
        set_transient(
            &state,
            BUNDLE,
            SessionId::new(),
            KEY,
            Some(Value::Bool(true)),
        );
        assert!(!changes.has_changed().unwrap());

        for value in [Some(Value::Bool(true)), None] {
            set_transient(&state, BUNDLE, session, KEY, value.clone());
            assert!(changes.has_changed().unwrap());
            changes.changed().await.unwrap();
            assert_eq!(*changes.borrow(), value);
            assert_eq!(get_transient(&state, BUNDLE, session, KEY), value);
        }
    }

    fn test_engine(store: SessionStore) -> crate::SessionEngine {
        let (permission, _rx) =
            hya_tool::PermissionPlane::new(hya_tool::PermissionRules::default());
        crate::SessionEngine::new(
            store,
            Arc::new(hya_provider::ProviderRouter::new()),
            crate::test_support::runtime(hya_tool::ToolRegistry::default()),
            permission,
            EventBus::default(),
        )
    }

    fn ping(session: SessionId, bundle: &str) -> Event {
        Event::Extension {
            session,
            bundle: bundle.into(),
            kind: "ping".into(),
            payload: Value::Null,
        }
    }

    #[tokio::test]
    async fn append_batch_is_atomic_across_sessions_claims_expect_and_fence() {
        let engine = test_engine(SessionStore::connect_memory().await.unwrap());
        let host = engine.host_runtime();
        let store = host.session_store();
        let claims = host.bundle_storage();
        let (a, b, c) = (SessionId::new(), SessionId::new(), SessionId::new());
        let first = store
            .append_events(a, None, vec![ping(a, "t/x")])
            .await
            .unwrap();
        let a_last = first[0].seq;
        let owner = OwnerRunId::new();
        let request = |session: SessionId| hya_runtime_abi::BundleClaimRequest {
            bundle: hya_proto::SESSION_FENCE_CLAIMS.into(),
            resource_key: session.to_string(),
            owner_id: owner.as_uuid().to_string(),
            ttl_millis: 60_000,
            metadata: Value::Null,
        };

        let stale = store
            .append_batch(AppendBatch {
                expect: vec![(a, a_last), (b, EventSeq(7))],
                events: vec![(a, ping(a, "t/x")), (b, ping(b, "t/x"))],
                acquire: vec![request(c)],
                ..AppendBatch::default()
            })
            .await;
        assert!(matches!(stale, Err(HostError::Conflict(_))), "{stale:?}");
        assert_eq!(store.read_events(b, None, None).await.unwrap().len(), 0);
        assert!(
            claims
                .read_claim(hya_proto::SESSION_FENCE_CLAIMS, &c.to_string())
                .await
                .unwrap()
                .is_none(),
            "a refused batch takes no lease"
        );

        let lease = claims.acquire_claim(request(b)).await.unwrap();
        let fence = ActorClaim {
            actor_id: b,
            epoch: hya_proto::ActorEpoch::from_storage(lease.epoch),
            owner_run_id: owner,
        };
        let superseded = ActorClaim {
            epoch: hya_proto::ActorEpoch::from_storage(lease.epoch + 1),
            ..fence
        };
        let refused = store
            .append_batch(AppendBatch {
                fence: Some(superseded),
                events: vec![(b, ping(b, "t/x"))],
                ..AppendBatch::default()
            })
            .await;
        assert!(
            matches!(refused, Err(HostError::StaleClaim(_))),
            "{refused:?}"
        );

        let appended = store
            .append_batch(AppendBatch {
                fence: Some(fence),
                expect: vec![(a, a_last), (b, EventSeq(0))],
                events: vec![(a, ping(a, "t/x")), (b, ping(b, "t/x"))],
                acquire: vec![request(c)],
                release: vec![lease],
            })
            .await
            .unwrap();
        assert_eq!(appended.envelopes.len(), 2);
        assert_eq!(appended.acquired.len(), 1);
        assert_eq!(appended.acquired[0].resource_key, c.to_string());
        assert_eq!(store.read_events(a, None, None).await.unwrap().len(), 2);
        assert_eq!(store.read_events(b, None, None).await.unwrap().len(), 1);
        let held = |session: SessionId| async move {
            claims
                .read_claim(hya_proto::SESSION_FENCE_CLAIMS, &session.to_string())
                .await
        };
        assert!(held(b).await.unwrap().is_none(), "the fence was released");
        assert_eq!(held(c).await.unwrap(), Some(appended.acquired[0].clone()));
    }

    #[tokio::test]
    async fn turn_control_reports_and_cancels_the_active_turn() {
        let engine = test_engine(SessionStore::connect_memory().await.unwrap());
        let host = engine.host_runtime();
        let session = SessionId::new();
        let runner = host.turn_runner();
        assert_eq!(runner.turn_status(session).await.unwrap(), TurnStatus::Idle);
        assert!(!runner.cancel_turn(session, None).await.unwrap());

        let lease = engine.try_begin_turn(session).unwrap();
        let cancel = lease.bind_cancel(&CancellationToken::new());
        assert_eq!(
            runner.turn_status(session).await.unwrap(),
            TurnStatus::Running
        );
        assert!(
            runner
                .cancel_turn(session, Some("archived".into()))
                .await
                .unwrap()
        );
        assert!(cancel.is_cancelled());
        assert_eq!(
            engine.turn_gate.cancel_cause(session),
            Some(hya_proto::FinishCause::Archived)
        );
        assert_eq!(
            finish_cause(Some("no such cause")),
            hya_proto::FinishCause::Other
        );
    }

    /// Counts the events it folds, by owning bundle.
    struct CountingReducer {
        bundle: &'static str,
        observed: &'static [&'static str],
    }

    impl hya_runtime_abi::ProjectionReducer for CountingReducer {
        fn bundle_id(&self) -> &str {
            self.bundle
        }

        fn initial_state(&self) -> Value {
            serde_json::json!({})
        }

        fn apply(
            &self,
            state: &mut Value,
            event: &hya_runtime_abi::ExtensionEventContext,
        ) -> Result<(), HostError> {
            let count = state[&event.bundle].as_u64().unwrap_or(0);
            state[&event.bundle] = (count + 1).into();
            Ok(())
        }

        fn observed_bundles(&self) -> &[&str] {
            self.observed
        }
    }

    #[tokio::test]
    async fn observed_reducers_fold_other_bundles_events_into_their_own_state() {
        let owner = || -> Arc<dyn hya_runtime_abi::ProjectionReducer> {
            Arc::new(CountingReducer {
                bundle: "t/owner",
                observed: &[],
            })
        };
        let observer = || -> Arc<dyn hya_runtime_abi::ProjectionReducer> {
            Arc::new(CountingReducer {
                bundle: "t/observer",
                observed: &["t/owner", "t/absent"],
            })
        };
        // One call, and two calls in either order, fold the same state.
        for calls in [
            vec![vec![owner(), observer()]],
            vec![vec![owner()], vec![observer()]],
            vec![vec![observer()], vec![owner()]],
        ] {
            let engine = test_engine(SessionStore::connect_memory().await.unwrap());
            for reducers in calls {
                engine
                    .register_native_projection_reducers(reducers)
                    .unwrap();
            }
            let session = SessionId::new();
            let store = engine.host_runtime();
            let store = store.session_store();
            store
                .append_events(
                    session,
                    None,
                    vec![
                        ping(session, "t/owner"),
                        ping(session, "t/absent"),
                        ping(session, "t/observer"),
                    ],
                )
                .await
                .unwrap();
            let projection = store.read_projection(session).await.unwrap();
            assert_eq!(
                projection.extensions["t/owner"],
                serde_json::json!({"t/owner": 1})
            );
            assert_eq!(
                projection.extensions["t/observer"],
                serde_json::json!({"t/owner": 1, "t/absent": 1, "t/observer": 1})
            );
        }
    }

    #[tokio::test]
    async fn engine_host_runtime_authorize_permission_enforces_deny_and_ask_for_lsp() {
        let resource = hya_tool::Resource::Path("/tmp/workspace".into());

        // Deny rule rejects even read-only LanguageServer check.
        let (deny_plane, _rx) =
            hya_tool::PermissionPlane::new(hya_tool::PermissionRules::new(vec![hya_tool::Rule {
                action: hya_tool::Action::custom("lsp"),
                resource_pattern: "*".into(),
                mode: hya_tool::Mode::Deny,
            }]));
        let deny_engine = crate::SessionEngine::new(
            SessionStore::connect_memory().await.unwrap(),
            Arc::new(hya_provider::ProviderRouter::new()),
            crate::test_support::runtime(hya_tool::ToolRegistry::default()),
            deny_plane,
            EventBus::default(),
        );
        let deny_err = deny_engine
            .host_runtime()
            .catalog_reader()
            .authorize_permission(
                hya_tool::Action::custom("lsp"),
                resource.clone(),
                Some("lsp"),
                true,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(deny_err, HostError::PermissionDenied(_)),
            "expected PermissionDenied for Deny rule, got {deny_err:?}"
        );

        // Ask rule without an interactive grant rejects non-interactive callers.
        let (ask_plane, _rx) =
            hya_tool::PermissionPlane::new(hya_tool::PermissionRules::new(vec![hya_tool::Rule {
                action: hya_tool::Action::custom("lsp"),
                resource_pattern: "*".into(),
                mode: hya_tool::Mode::Ask,
            }]));
        let ask_engine = crate::SessionEngine::new(
            SessionStore::connect_memory().await.unwrap(),
            Arc::new(hya_provider::ProviderRouter::new()),
            crate::test_support::runtime(hya_tool::ToolRegistry::default()),
            ask_plane,
            EventBus::default(),
        );
        let ask_err = ask_engine
            .host_runtime()
            .catalog_reader()
            .authorize_permission(
                hya_tool::Action::custom("lsp"),
                resource.clone(),
                Some("lsp"),
                true,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(ask_err, HostError::PermissionDenied(_)),
            "expected PermissionDenied for Ask rule, got {ask_err:?}"
        );

        // Explicit Allow rule passes.
        let (allow_plane, _rx) =
            hya_tool::PermissionPlane::new(hya_tool::PermissionRules::new(vec![hya_tool::Rule {
                action: hya_tool::Action::custom("lsp"),
                resource_pattern: "*".into(),
                mode: hya_tool::Mode::Allow,
            }]));
        let allow_engine = crate::SessionEngine::new(
            SessionStore::connect_memory().await.unwrap(),
            Arc::new(hya_provider::ProviderRouter::new()),
            crate::test_support::runtime(hya_tool::ToolRegistry::default()),
            allow_plane,
            EventBus::default(),
        );
        allow_engine
            .host_runtime()
            .catalog_reader()
            .authorize_permission(hya_tool::Action::custom("lsp"), resource, Some("lsp"), true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn default_catalog_reader_authorize_permission_fails_closed() {
        struct MinimalCatalog;

        #[async_trait]
        impl HostCatalogReader for MinimalCatalog {
            async fn list_agents(
                &self,
                _session: Option<SessionId>,
            ) -> Result<Vec<AgentDef>, HostError> {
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

        let err = MinimalCatalog
            .authorize_permission(
                hya_tool::Action::custom("lsp"),
                hya_tool::Resource::Path("/tmp/workspace".into()),
                Some("lsp"),
                true,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, HostError::PermissionDenied(_)),
            "expected default authorize_permission to fail closed, got {err:?}"
        );
    }

    #[tokio::test]
    async fn host_runtime_enforces_cas_fenced_actor_equality_batch_sessions_paging_and_sweeps() {
        let engine = test_engine(SessionStore::connect_memory().await.unwrap());
        let host = engine.host_runtime();

        // 1. Concurrent put_state CAS through HostBundleStorage.
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tasks = Vec::new();
        for idx in [1, 2] {
            let host = Arc::clone(&host);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                host.bundle_storage()
                    .put_state("acme/b", "s", "k", serde_json::json!(idx), Some(0))
                    .await
            }));
        }
        let mut ok_v1 = 0;
        let mut conflict = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(entry) => {
                    assert_eq!(entry.version, 1);
                    ok_v1 += 1;
                }
                Err(HostError::Conflict(_)) => conflict += 1,
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
        assert_eq!((ok_v1, conflict), (1, 1));

        // 2. Session tree: list_child_sessions returns direct children (incl. archived, excl. grandchildren).
        let create = |parent| crate::CreateSession {
            parent,
            agent: hya_proto::AgentName::new("hya-bare"),
            model: hya_proto::ModelRef::new("fake"),
            workdir: ".".into(),
            project: None,
            kind: hya_proto::SessionKind::Project,
        };
        let root = engine.create(create(None)).await.unwrap();
        let child_a = engine.create(create(Some(root))).await.unwrap();
        let child_b = engine.create(create(Some(root))).await.unwrap();
        let grandchild = engine.create(create(Some(child_a))).await.unwrap();
        host.session_store()
            .append_events(
                child_b,
                None,
                vec![Event::SessionArchived {
                    session: child_b,
                    archived: serde_json::Number::from(1u64),
                }],
            )
            .await
            .unwrap();
        assert_eq!(
            host.turn_runner().list_child_sessions(root).await.unwrap(),
            vec![child_a, child_b]
        );
        assert_eq!(
            host.turn_runner()
                .list_child_sessions(child_a)
                .await
                .unwrap(),
            vec![grandchild]
        );

        // 3. Paged read_events uses replay_page semantics.
        for i in 0..4 {
            host.session_store()
                .append_extension_event(root, "acme/b", "tick", serde_json::json!({"i": i}), None)
                .await
                .unwrap();
        }
        assert!(
            host.session_store()
                .read_events(root, None, Some(0))
                .await
                .unwrap()
                .is_empty()
        );
        let page1 = host
            .session_store()
            .read_events(root, None, Some(2))
            .await
            .unwrap();
        assert_eq!(page1.len(), 2);
        let page2 = host
            .session_store()
            .read_events(root, Some(page1[1].seq), Some(2))
            .await
            .unwrap();
        assert_eq!(page2.len(), 2);
        assert!(page2[0].seq > page1[1].seq);

        // 4. commit_fenced rejects claim.actor_id != session.
        let owner = hya_proto::OwnerRunId::new();
        let lease = host
            .bundle_storage()
            .acquire_claim(BundleClaimRequest {
                bundle: hya_proto::SESSION_FENCE_CLAIMS.into(),
                resource_key: child_a.to_string(),
                owner_id: owner.as_uuid().to_string(),
                ttl_millis: 60_000,
                metadata: serde_json::json!({ "root_session_id": root.to_string(), "holder": "acme/b" }),
            })
            .await
            .unwrap();
        let claim_for_a = ActorClaim {
            actor_id: child_a,
            epoch: hya_proto::ActorEpoch::from_storage(lease.epoch),
            owner_run_id: owner,
        };
        let mismatched = host
            .session_store()
            .append_extension_event(
                child_b,
                "acme/b",
                "bad",
                serde_json::json!({}),
                Some(claim_for_a),
            )
            .await;
        assert!(
            matches!(mismatched, Err(HostError::InvalidInput(_))),
            "{mismatched:?}"
        );

        // 5. append_batch rejects any (session, event) tuple where event.session() != Some(session).
        let bad_batch = host
            .session_store()
            .append_batch(AppendBatch {
                events: vec![(
                    child_a,
                    Event::Extension {
                        session: child_b,
                        bundle: "acme/b".into(),
                        kind: "mismatch".into(),
                        payload: serde_json::json!({}),
                    },
                )],
                ..Default::default()
            })
            .await;
        assert!(
            matches!(bad_batch, Err(HostError::InvalidInput(_))),
            "{bad_batch:?}"
        );

        // 6. StagedEventsGuard cleans up staged slots on drop without take().
        {
            let _guard = engine.open_staged_events(root);
            host.session_store()
                .stage_extension_event(root, root, "acme/b", "staged", serde_json::json!({}), None)
                .unwrap();
        }
        assert!(matches!(
            host.session_store().stage_extension_event(
                root,
                root,
                "acme/b",
                "after-drop",
                serde_json::json!({}),
                None
            ),
            Err(HostError::InvalidInput(_))
        ));

        // 7. delete_session sweeps transient_state for root and descendants.
        host.bundle_storage()
            .set_transient_state("acme/b", root, "k", Some(serde_json::json!("r")))
            .unwrap();
        host.bundle_storage()
            .set_transient_state("acme/b", child_a, "k", Some(serde_json::json!("c")))
            .unwrap();
        assert!(engine.delete_session(root).await.unwrap());
        assert_eq!(
            host.bundle_storage()
                .get_transient_state("acme/b", root, "k")
                .unwrap(),
            None
        );
        assert_eq!(
            host.bundle_storage()
                .get_transient_state("acme/b", child_a, "k")
                .unwrap(),
            None
        );
    }
}
