mod group_api;
mod groups;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

// allow: SIZE_OK - pending permission state, HTTP views, and SSE payloads share one owner.
use crate::store::{SessionStore, StoreError};
use crate::tool::permission_batch::{ApprovalGroupKey, EffectClass};
use crate::tool::{Action, AskRequest, Decision, PermissionPlane, RememberScope, Resource};
use hya_native_v3_wire::domain::{
    Envelope, Event, MessageId, PartProjection, SessionId, ToolCallId, ToolPartState,
};
use serde_json::Value;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};

use crate::server::state::ServerHandlers;

use super::PendingEvent;
use super::saved_permission::{SavedPermissions, action_name, install, saved_row};
use crate::server::v2::V2Error;

#[derive(Clone)]
pub(crate) struct PermissionRequests {
    inner: Arc<Mutex<BTreeMap<String, PendingPermission>>>,
    sweeps: Arc<std::sync::Mutex<BTreeMap<SessionId, u64>>>,
    saved: SavedPermissions,
    plane: Option<PermissionPlane>,
    has_control: Arc<AtomicBool>,
    events: broadcast::Sender<PendingEvent>,
    store: SessionStore,
    #[cfg(test)]
    bridge_waiting: Arc<tokio::sync::Notify>,
}

struct PendingPermission {
    session: Option<SessionId>,
    message_id: Option<MessageId>,
    call_id: Option<ToolCallId>,
    /// Name and parsed arguments of the correlated tool call, read from the
    /// session projection when the ask arrived.
    tool: Option<ToolCallArgs>,
    action: Action,
    resource: Resource,
    remember: RememberScope,
    reply: oneshot::Sender<Decision>,
    group: groups::Group,
}

/// The tool call a permission ask is about, as recorded on its tool part.
#[derive(Clone)]
pub(crate) struct ToolCallArgs {
    pub(crate) name: String,
    pub(crate) input: Value,
}

#[derive(Clone)]
pub(crate) struct PermissionRequestView {
    pub(crate) id: String,
    pub(crate) session: Option<SessionId>,
    pub(crate) action: String,
    pub(crate) resource: String,
    pub(crate) always: Vec<String>,
    pub(crate) message_id: Option<MessageId>,
    pub(crate) call_id: Option<ToolCallId>,
    pub(crate) tool: Option<ToolCallArgs>,
    pub(crate) group: Option<hya_api::v2::PermissionGroupInfo>,
}
#[derive(Clone, Copy)]
pub(crate) enum PermissionReply {
    Once,
    Always,
    Reject,
    RejectGroup,
}

impl PermissionRequests {
    #[must_use]
    pub fn new(store: SessionStore) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            inner: Arc::default(),
            sweeps: Arc::default(),
            saved: SavedPermissions::new(store.clone()),
            plane: None,
            has_control: Arc::default(),
            events,
            store,
            #[cfg(test)]
            bridge_waiting: Arc::default(),
        }
    }

    #[must_use]
    pub(crate) fn spawn(
        mut rx: mpsc::UnboundedReceiver<AskRequest>,
        store: SessionStore,
        engine: Option<Arc<crate::engine::SessionEngine>>,
        handlers: &ServerHandlers,
    ) -> Self {
        let mut requests = Self::new(store.clone());
        requests.plane = engine
            .as_ref()
            .map(|engine| engine.permission_plane().clone());
        let mut batches = engine.as_ref().map(|engine| engine.attach_step_approvals());
        let mut turn_events = engine.as_ref().map(|engine| engine.bus().subscribe());
        let bridge = requests.clone();
        handlers.spawn(async move {
            use futures::stream::{FuturesUnordered, StreamExt};
            let mut finished = FuturesUnordered::new();
            let mut legacy_open = true;
            loop {
                let req = tokio::select! {
                    Some(()) = finished.next(), if !finished.is_empty() => {
                        bridge.prune(&mut *bridge.inner.lock().await);
                        continue;
                    }
                    batch = async { batches.as_mut().unwrap_or_else(|| unreachable!("enabled batch receiver")).recv().await }, if batches.is_some() => {
                        if let Some(batch) = batch {
                            finished.push(batch.finished.clone().cancelled_owned());
                            bridge.publish_batch(batch, engine.as_deref().unwrap_or_else(|| unreachable!("batch bridge has an engine"))).await;
                        } else {
                            batches = None;
                        }
                        continue;
                    }
                    event = async { turn_events.as_mut().unwrap_or_else(|| unreachable!("enabled event receiver")).recv().await }, if turn_events.is_some() => {
                        match event {
                            Ok(event) => {
                                if let Event::MessageFinished { session, message, role: hya_native_v3_wire::domain::Role::Assistant, .. } = event.event {
                                    bridge.finish_message(session, message).await;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                bridge.prune(&mut *bridge.inner.lock().await);
                            }
                            Err(broadcast::error::RecvError::Closed) => turn_events = None,
                        }
                        continue;
                    }
                    req = rx.recv(), if legacy_open => match req {
                        Some(req) => req,
                        None => {
                            legacy_open = false;
                            continue;
                        }
                    },
                    else => break,
                };
                let id = req.id.to_string();
                let key = ApprovalGroupKey::exact(&req.action, &req.resource);
                let entry = bridge.entry(req, key, None).await;
                // A racing mode change either follows insertion with its
                // sweep, or is already visible to this evaluation.
                #[cfg(test)]
                bridge.bridge_waiting.notify_one();
                let mut pending = bridge.inner.lock().await;
                if let Some(engine) = &engine
                    && let Some(session) = entry.session
                    && let Some(decision) = store
                        .with_interactive_reads(reevaluate(
                            engine,
                            session,
                            entry.action.clone(),
                            &entry.resource,
                            entry.tool.as_ref().map(|tool| tool.name.as_str()),
                        ))
                        .await
                {
                    let _sent = entry.reply.send(decision);
                    continue;
                }
                bridge.prune(&mut pending);
                if bridge.insert(&mut pending, &id, entry) {
                    bridge.publish_requested(&id, pending.get_mut(&id).unwrap_or_else(|| unreachable!("new permission head")));
                }
            }
        });
        requests
    }

    pub(crate) fn set_permissions_control(&self, configured: bool) {
        self.has_control.store(configured, Ordering::Relaxed);
    }

    fn view(&self, id: &str, entry: &PendingPermission) -> PermissionRequestView {
        permission_view(id, entry, self.has_control.load(Ordering::Relaxed))
    }

    /// Subscribe to live v2 interaction events.
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<PendingEvent> {
        self.events.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn publish_for_test(&self, event: PendingEvent) {
        assert!(self.events.send(event).is_ok());
    }

    #[cfg(test)]
    pub(crate) fn receiver_count(&self) -> usize {
        self.events.receiver_count()
    }

    fn publish_requested(&self, id: &str, entry: &mut PendingPermission) {
        entry.group.published = true;
        let _ = self
            .events
            .send(PendingEvent::PermissionRequested(self.view(id, entry)));
    }

    fn publish_resolved(&self, session: Option<SessionId>, id: &str) {
        let _published = self.events.send(PendingEvent::Resolved {
            session,
            id: id.to_owned(),
        });
    }

    pub(crate) async fn list(&self) -> Vec<PermissionRequestView> {
        let mut pending = self.inner.lock().await;
        self.prune(&mut pending);
        pending
            .iter()
            .filter(|(_, entry)| entry.session.is_some())
            .map(|(id, entry)| self.view(id, entry))
            .collect()
    }

    pub(crate) async fn session_for(&self, id: &str) -> Option<SessionId> {
        let mut pending = self.inner.lock().await;
        self.prune(&mut pending);
        pending.get(id)?.session
    }

    #[cfg(test)]
    pub(crate) async fn count(&self) -> usize {
        let mut pending = self.inner.lock().await;
        self.prune(&mut pending);
        pending
            .values()
            .filter(|entry| entry.session.is_some())
            .count()
    }

    pub(crate) async fn reply(
        &self,
        session: SessionId,
        id: &str,
        reply: PermissionReply,
        message: Option<String>,
        control: Option<&dyn crate::server::PermissionsControl>,
    ) -> Result<bool, V2Error> {
        let mut pending = self.inner.lock().await;
        self.prune(&mut pending);
        self.reply_locked(&mut pending, session, id, reply, message, control)
            .await
    }

    async fn reply_locked(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        session: SessionId,
        id: &str,
        reply: PermissionReply,
        message: Option<String>,
        control: Option<&dyn crate::server::PermissionsControl>,
    ) -> Result<bool, V2Error> {
        let Some(entry) = pending
            .get(id)
            .filter(|entry| entry.session == Some(session))
        else {
            return Ok(false);
        };
        let batch = entry.group.finished.is_some();
        let normalized = batch && entry.group.key.as_ref().is_some_and(|key| !key.is_legacy());
        if matches!(reply, PermissionReply::Always) {
            let pattern = always_pattern(entry, control.is_some()).ok_or_else(|| {
                V2Error::invalid_argument(
                    "this approval cannot be saved as an exact permission rule; choose Allow Once",
                )
            })?;
            let selector = normalized_selector(entry);
            if let Some(control) = control
                .filter(|_| !batch || normalized || entry.action == Action::ExternalDirectory)
            {
                let project = saved_row(&entry.remember)
                    .map(|(project, _)| project)
                    .unwrap_or_else(|| super::saved_permission::GLOBAL_PROJECT.to_string());
                let root = if project == super::saved_permission::GLOBAL_PROJECT {
                    None
                } else {
                    let id = project
                        .parse::<hya_native_v3_wire::domain::ProjectId>()
                        .map_err(|_| V2Error::internal("invalid permission grant project ID"))?;
                    let project = self.store.get_project(id).await?.ok_or_else(|| {
                        V2Error::not_found("permission grant project no longer exists")
                    })?;
                    let projection = self
                        .store
                        .with_projection(session, |p| p.session.workdir.clone())
                        .await?;
                    let workdir = projection.as_deref().and_then(|dir| {
                        crate::engine::catalog_scope::canonical_project_path(std::path::Path::new(
                            dir,
                        ))
                        .ok()
                    });
                    let root = project
                        .roots
                        .iter()
                        .filter_map(|root| {
                            let canonical = crate::engine::catalog_scope::canonical_project_path(
                                std::path::Path::new(root),
                            )
                            .ok()?;
                            workdir.as_ref().filter(|dir| dir.starts_with(&canonical))?;
                            Some((canonical.components().count(), root))
                        })
                        .max_by_key(|(depth, _)| *depth)
                        .map(|(_, root)| root)
                        .or_else(|| project.roots.first())
                        .ok_or_else(|| V2Error::internal("project has no roots"))?;
                    Some(std::path::PathBuf::from(root))
                };
                let key = entry.group.key.as_ref().filter(|_| normalized);
                let display = key.map_or(pattern.as_str(), |key| {
                    if entry.action == Action::Mcp {
                        &key.tool
                    } else {
                        &key.pattern
                    }
                });
                let saved = if entry.action == Action::ExternalDirectory
                    || normalized
                        && (!ordinary_toml_selector(&entry.action)
                            || *display != pattern
                            || entry.action == Action::Mcp)
                {
                    let action = selector.map_or_else(|| entry.action.clone(), Action::custom);
                    let tool = match entry.action {
                        Action::ExternalDirectory => "ExternalDir",
                        Action::Mcp => "Mcp",
                        _ => key
                            .unwrap_or_else(|| unreachable!("normalized group has a key"))
                            .tool
                            .as_str(),
                    };
                    control
                        .add_remembered_grant(
                            root.as_deref(),
                            action,
                            &format!("{tool}({display})"),
                            &pattern,
                        )
                        .await
                } else {
                    control
                        .add_grant(root.as_deref(), entry.action.clone(), &pattern)
                        .await
                };
                saved.map_err(|error| {
                    V2Error::invalid_argument(format!("could not save grant: {error}"))
                })?;
            } else if let Some(kind) = selector {
                self.saved
                    .remember_group(id, &entry.remember, kind, &pattern, self.plane.as_ref())
                    .await?;
            } else if normalized || batch && entry.action == Action::ExternalDirectory {
                self.saved
                    .remember_exact(
                        id,
                        &entry.remember,
                        entry.action.clone(),
                        &pattern,
                        self.plane.as_ref(),
                    )
                    .await?;
            } else {
                self.saved
                    .remember(
                        id,
                        entry.action.clone(),
                        &entry.remember,
                        self.plane.as_ref(),
                    )
                    .await?;
            }
            let event = Event::PermissionGrantIssued {
                session,
                grant: hya_native_v3_wire::domain::permission::PermissionGrant {
                    id: id.to_owned(),
                    source: hya_native_v3_wire::domain::permission::PermissionSource::User,
                    scope: hya_native_v3_wire::domain::permission::PermissionGrantScope::Always,
                    pattern: entry
                        .group
                        .key
                        .as_ref()
                        .filter(|key| normalized && !key.pattern.is_empty())
                        .map_or(pattern, |key| key.pattern.clone()),
                    snapshot_generation: 0,
                    binding: None,
                    budget: None,
                },
            };
            self.store.append_event(session, &event).await?;
        }
        let mut entry = pending
            .remove(id)
            .unwrap_or_else(|| unreachable!("head held under the pending lock"));
        let followers = std::mem::take(&mut entry.group.followers);
        match reply {
            PermissionReply::Always | PermissionReply::RejectGroup => {
                self.publish_resolved(Some(session), id);
                let applied = if matches!(reply, PermissionReply::Always)
                    && !batch
                    && (control.is_some() || self.plane.is_some())
                {
                    PermissionReply::Once
                } else {
                    reply
                };
                let mut rejected = std::collections::HashSet::new();
                for waiter in std::iter::once(entry).chain(followers) {
                    if matches!(reply, PermissionReply::RejectGroup)
                        && let Some(call) = waiter.batch_call()
                    {
                        rejected.insert(call);
                    }
                    let _ = waiter.reply.send(decision(applied, message.clone()));
                }
                self.reject_siblings(pending, &rejected, message);
            }
            PermissionReply::Once | PermissionReply::Reject => {
                if matches!(reply, PermissionReply::Reject)
                    && let Some(call) = entry.batch_call()
                {
                    self.reject_siblings(
                        pending,
                        &std::collections::HashSet::from([call]),
                        message.clone(),
                    );
                }
                self.rotate(pending, id, Some(session), followers);
                let _ = entry.reply.send(decision(reply, message));
            }
        }
        Ok(true)
    }

    /// Resolve asks in the updated tree only when the new policy decides them.
    pub(crate) async fn reevaluate_tree(
        &self,
        engine: &crate::engine::SessionEngine,
        root: SessionId,
    ) {
        self.reevaluate_tree_before_apply(engine, root, std::future::ready(()))
            .await;
    }

    async fn reevaluate_tree_before_apply(
        &self,
        engine: &crate::engine::SessionEngine,
        root: SessionId,
        before_apply: impl Future<Output = ()>,
    ) {
        let pending = self.inner.lock().await;
        let generation = {
            let mut sweeps = self
                .sweeps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let generation = sweeps.entry(root).or_default();
            *generation += 1;
            *generation
        };
        let Some(revision) = engine.permission_mode_revision(root) else {
            return;
        };
        let entries: Vec<_> = pending
            .iter()
            .flat_map(|(id, head)| {
                std::iter::once(head)
                    .chain(&head.group.followers)
                    .filter_map(move |entry| {
                        Some((
                            entry
                                .group
                                .member_id
                                .map_or_else(|| id.clone(), |member| member.to_string()),
                            entry.session?,
                            entry.action.clone(),
                            entry.resource.clone(),
                            entry.tool.as_ref().map(|tool| tool.name.clone()),
                        ))
                    })
            })
            .collect();
        drop(pending);
        let mut decided = Vec::new();
        for (id, session, action, resource, tool) in entries {
            if lineage_root(&self.store, session).await == Some(root)
                && let Some(decision) =
                    reevaluate(engine, session, action, &resource, tool.as_deref()).await
            {
                decided.push((id, decision));
            }
        }
        before_apply.await;
        let mut pending = self.inner.lock().await;
        let sweeps = self
            .sweeps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sweeps.get(&root) != Some(&generation) {
            return;
        }
        engine.with_permission_mode_revision(root, revision, || {
            self.prune(&mut pending);
            self.resolve_members(&mut pending, decided.into_iter().collect());
        });
    }

    pub(crate) async fn list_saved(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<crate::store::SavedPermission>, StoreError> {
        self.saved.list(project_id).await
    }

    /// Delete a saved grant and revoke it on `plane` (shared by every
    /// session plane), so the next matching call asks again.
    pub(crate) async fn remove_saved(
        &self,
        id: &str,
        plane: &crate::tool::PermissionPlane,
    ) -> Result<(), StoreError> {
        self.saved.remove(id, plane).await
    }

    /// Install every saved grant on `plane`; returns how many were restored.
    /// Global rows apply to every session; a Project's rows (ADR-0026) only
    /// to planes scoped to that Project.
    pub(crate) async fn restore_saved(
        &self,
        plane: &crate::tool::PermissionPlane,
        with_control: bool,
    ) -> Result<usize, StoreError> {
        let mut restored = 0;
        for row in self.saved.list(None).await? {
            if (!with_control || super::saved_permission::is_group_rule(&row))
                && install(plane, &row).await
            {
                restored += 1;
            }
        }
        Ok(restored)
    }
}

/// Lineage root of `session` (walks `parent` links), or `None` on a store
/// failure. Bounded like the engine's lineage walk.
async fn lineage_root(store: &SessionStore, session: SessionId) -> Option<SessionId> {
    let mut current = session;
    for _ in 0..1024 {
        let parent = match store.cached_parent(current) {
            Some(parent) => Ok(parent),
            None => {
                store
                    .with_projection(current, |projection| projection.session.parent)
                    .await
            }
        };
        match parent {
            Ok(Some(parent)) => current = parent,
            Ok(None) => return Some(current),
            Err(_) => return None,
        }
    }
    Some(current)
}

async fn reevaluate(
    engine: &crate::engine::SessionEngine,
    session: SessionId,
    action: Action,
    resource: &Resource,
    tool: Option<&str>,
) -> Option<Decision> {
    match engine
        .reevaluate_permission_ask(session, action, resource, tool)
        .await
    {
        Ok(decision) => decision,
        Err(error) => {
            tracing::warn!(%session, %error, "could not reevaluate pending permission request");
            None
        }
    }
}

fn ordinary_toml_selector(action: &Action) -> bool {
    matches!(action, Action::Tool | Action::Skill | Action::Mcp)
}

fn normalized_selector(entry: &PendingPermission) -> Option<&'static str> {
    entry.group.finished.as_ref()?;
    let key = entry.group.key.as_ref().filter(|key| !key.is_legacy())?;
    match entry.action {
        Action::Bash if key.is_shell_prefix() => Some("bash_simple"),
        Action::Bash => Some("bash_exact"),
        Action::WebFetch => Some("webfetch_origin"),
        Action::WebSearch => Some("websearch_exact"),
        _ => None,
    }
}

fn always_pattern(entry: &PendingPermission, has_control: bool) -> Option<String> {
    if entry.group.finished.is_some()
        && let Some(key) = &entry.group.key
    {
        if key.is_file_directory() {
            return None;
        }
        // Saved external-directory rules do not distinguish reads from writes.
        if entry.action == Action::ExternalDirectory
            && (key.effect() == EffectClass::ReadOnly
                || key
                    .canonical_directory()?
                    .to_str()
                    .is_none_or(|path| path.contains('\\')))
        {
            return None;
        }
        match normalized_selector(entry) {
            Some("bash_simple") => return Some(key.pattern.clone()),
            Some("webfetch_origin") => return key.is_web_origin().then(|| key.pattern.clone()),
            Some(_) => {
                validate_savable_grant(&entry.action, &key.pattern).ok()?;
                return Some(key.pattern.clone());
            }
            None if !key.is_legacy() && !ordinary_toml_selector(&entry.action) => {
                validate_savable_grant(&entry.action, &key.pattern).ok()?;
                return Some(key.pattern.clone());
            }
            None => {}
        }
    }
    let pattern = entry.remember.pattern();
    if entry.group.finished.is_none()
        && !has_control
        && entry.action != Action::ExternalDirectory
        && entry.remember == RememberScope::LegacyAction
    {
        return Some(pattern.to_owned());
    }
    validate_savable_grant(&entry.action, pattern).ok()?;
    Some(pattern.to_owned())
}

fn permission_view(
    id: &str,
    entry: &PendingPermission,
    has_control: bool,
) -> PermissionRequestView {
    let always = always_pattern(entry, has_control);
    PermissionRequestView {
        id: id.to_owned(),
        session: entry.session,
        action: action_name(entry.action.clone()),
        resource: entry.resource.pattern(),
        group: group_api::group_info(entry, always.is_some()),
        always: always.into_iter().collect(),
        message_id: entry.message_id,
        call_id: entry.call_id,
        tool: entry.tool.clone(),
    }
}

/// Name and arguments of tool call `call` from `session`'s projection: the
/// same input the transcript's tool part carries (no new data is exposed).
async fn tool_call_args(
    store: &SessionStore,
    session: SessionId,
    call: ToolCallId,
) -> Option<ToolCallArgs> {
    store
        .with_projection(session, |projection| {
            projection
                .session
                .messages
                .iter()
                .rev()
                .flat_map(|message| message.parts.iter())
                .find_map(|part| match part {
                    PartProjection::Tool {
                        call: part_call,
                        name,
                        state,
                        ..
                    } if *part_call == call => Some(ToolCallArgs {
                        name: name.to_string(),
                        input: tool_input(state).clone(),
                    }),
                    _ => None,
                })
        })
        .await
        .ok()
        .flatten()
}

fn tool_input(state: &ToolPartState) -> &Value {
    match state {
        ToolPartState::Pending { input }
        | ToolPartState::Running { input }
        | ToolPartState::Completed { input, .. }
        | ToolPartState::Error { input, .. } => input,
    }
}

async fn tool_correlation(
    store: &SessionStore,
    req: &AskRequest,
) -> (Option<MessageId>, Option<ToolCallId>) {
    if req.message_id.is_some() && req.call_id.is_some() {
        return (req.message_id, req.call_id);
    }
    let Some(session) = req.session else {
        return (req.message_id, req.call_id);
    };
    match store.replay(session).await {
        Ok(events) => fill_tool_correlation(req, &events),
        Err(_) => (req.message_id, req.call_id),
    }
}

fn fill_tool_correlation(
    req: &AskRequest,
    events: &[Envelope],
) -> (Option<MessageId>, Option<ToolCallId>) {
    let resource = req.resource.pattern();
    let matched = newest_tool_request(req, events, |input| {
        input_mentions_resource(input, &resource)
    });
    let fallback = matched.or_else(|| newest_tool_request(req, events, |_| true));
    (
        req.message_id
            .or_else(|| fallback.map(|(message, _)| message)),
        req.call_id.or_else(|| fallback.map(|(_, call)| call)),
    )
}

fn matches_correlation_filter(req: &AskRequest, message: &MessageId, call: &ToolCallId) -> bool {
    req.message_id.is_none_or(|id| id == *message) && req.call_id.is_none_or(|id| id == *call)
}

fn newest_tool_request<F>(
    req: &AskRequest,
    events: &[Envelope],
    accepts_input: F,
) -> Option<(MessageId, ToolCallId)>
where
    F: Fn(&Value) -> bool,
{
    events.iter().rev().find_map(|env| match &env.event {
        Event::ToolCallRequested {
            message,
            call,
            input,
            ..
        } if matches_correlation_filter(req, message, call) && accepts_input(input) => {
            Some((*message, *call))
        }
        _ => None,
    })
}

fn input_mentions_resource(input: &Value, resource: &str) -> bool {
    match input {
        Value::String(value) => {
            value == resource
                || resource.ends_with(&format!("/{value}"))
                || value.contains(resource)
        }
        Value::Array(values) => values
            .iter()
            .any(|value| input_mentions_resource(value, resource)),
        Value::Object(values) => values
            .values()
            .any(|value| input_mentions_resource(value, resource)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn validate_savable_grant(action: &Action, pattern: &str) -> Result<(), V2Error> {
    let subject = if *action == Action::ExternalDirectory {
        pattern.strip_suffix("/*").unwrap_or(pattern)
    } else {
        pattern
    };
    if (subject.is_empty() && *action != Action::ExternalDirectory)
        || subject.contains('*')
        || subject.trim() != subject
        || (*action == Action::Bash && subject.starts_with("re:"))
        || (*action == Action::WebFetch && subject.starts_with("domain:"))
    {
        return Err(V2Error::invalid_argument(
            "this subject cannot be saved as an exact permission rule; choose Allow Once",
        ));
    }
    let rule = crate::tool::format_rule_for_grant(action.clone(), pattern);
    crate::tool::ParsedRule::parse(&rule).map_err(|error| {
        V2Error::invalid_argument(format!(
            "this subject cannot be saved as a permission rule; choose Allow Once ({error})"
        ))
    })?;
    Ok(())
}

fn decision(reply: PermissionReply, message: Option<String>) -> Decision {
    match reply {
        PermissionReply::Once => Decision::AllowOnce,
        PermissionReply::Always => Decision::AllowAlways,
        PermissionReply::Reject | PermissionReply::RejectGroup => {
            Decision::Reject { feedback: message }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{ExactSubject, PermissionTarget, RememberScope};
    use futures::future::BoxFuture;
    use hya_native_v3_wire::domain::PermissionRequestId;

    #[tokio::test]
    async fn switching_to_manual_discards_a_delayed_yolo_sweep()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::engine::{
            AgentCatalog, CreateSession, EventBus, RuntimeRegistry, SessionEngine,
        };
        use crate::tool::{PermissionPlane, PermissionRules, ToolRegistry};
        use hya_native_v3_wire::domain::{AgentName, ModelRef, SessionKind};

        let store = SessionStore::connect_memory().await?;
        let catalog = Arc::new(AgentCatalog::new(Arc::new(
            crate::bundle::BundleCatalog::from_prepared(&[])?,
        ))?);
        let engine = SessionEngine::new(
            store.clone(),
            Arc::new(crate::provider::ProviderRouter::new()),
            Arc::new(RuntimeRegistry::from_snapshot(
                ToolRegistry::default().snapshot(),
                catalog,
            )),
            PermissionPlane::new(PermissionRules::default()).0,
            EventBus::default(),
        );
        let root = engine
            .create(CreateSession {
                parent: None,
                agent: AgentName::new(crate::engine::BARE_AGENT_ID),
                model: ModelRef::new("hya/offline"),
                workdir: ".".into(),
                project: None,
                kind: SessionKind::Project,
            })
            .await?;
        let requests = PermissionRequests::new(store);
        for start_new_sweep in [false, true] {
            engine.set_permission_mode(root, "yolo").await?;
            let resource = Resource::Command("pwd".into());
            assert!(matches!(
                engine
                    .reevaluate_permission_ask(root, Action::Bash, &resource, None)
                    .await?,
                Some(Decision::AllowOnce)
            ));
            let id = PermissionRequestId::new().to_string();
            let (reply, mut response) = oneshot::channel();
            requests.inner.lock().await.insert(
                id.clone(),
                PendingPermission {
                    session: Some(root),
                    message_id: None,
                    call_id: None,
                    tool: None,
                    action: Action::Bash,
                    resource,
                    remember: RememberScope::LegacyAction,
                    reply,
                    group: groups::Group::default(),
                },
            );

            requests
                .reevaluate_tree_before_apply(&engine, root, async {
                    assert!(engine.set_permission_mode(root, "manual").await.is_ok());
                    if start_new_sweep {
                        requests.reevaluate_tree(&engine, root).await;
                    }
                })
                .await;
            assert_eq!(engine.permission_mode(root).await?, "manual");
            assert!(matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            assert!(requests.inner.lock().await.remove(&id).is_some());
        }
        Ok(())
    }

    #[test]
    fn permission_view_includes_tool_correlation_when_available() {
        let message = MessageId::new();
        let call = ToolCallId::new();
        let (reply, _rx) = tokio::sync::oneshot::channel();
        let request_id = PermissionRequestId::new().to_string();
        let entry = PendingPermission {
            session: Some(SessionId::new()),
            message_id: Some(message),
            call_id: Some(call),
            tool: None,
            action: Action::Bash,
            resource: Resource::Command("pwd".to_string()),
            remember: RememberScope::LegacyAction,
            reply,
            group: groups::Group::default(),
        };

        let view = permission_view(&request_id, &entry, false);
        assert_eq!(view.message_id, Some(message));
        assert_eq!(view.call_id, Some(call));
    }

    struct StubPermissionsControl {
        fail_save: bool,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl crate::server::PermissionsControl for StubPermissionsControl {
        fn get_project_trust(
            &self,
            _path: &std::path::Path,
        ) -> Result<crate::server::ProjectTrustView, String> {
            Err("unused".into())
        }

        fn set_project_trust<'a>(
            &'a self,
            _path: &'a std::path::Path,
            _trust: crate::tool::ProjectTrust,
        ) -> BoxFuture<'a, Result<std::path::PathBuf, String>> {
            Box::pin(async { Err("unused".into()) })
        }

        fn list_rules(&self) -> Result<Vec<crate::server::StoredRuleView>, String> {
            Ok(Vec::new())
        }

        fn add_grant<'a>(
            &'a self,
            _project_root: Option<&'a std::path::Path>,
            _action: Action,
            _pattern: &'a str,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self.fail_save {
                    Err("disk full".into())
                } else {
                    Ok(())
                }
            })
        }

        fn add_remembered_grant<'a>(
            &'a self,
            _project_root: Option<&'a std::path::Path>,
            _action: crate::tool::Action,
            _rule: &'a str,
            _pattern: &'a str,
        ) -> BoxFuture<'a, Result<(), String>> {
            unreachable!("this test does not save grouped selectors")
        }

        fn delete_rule<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<bool, String>> {
            Box::pin(async { Ok(false) })
        }
    }

    #[tokio::test]
    async fn always_allow_validates_and_saves_grant_before_resolving_ask()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = SessionStore::connect_memory().await?;
        let requests = PermissionRequests::new(store);
        let session = SessionId::new();

        // 1. Literal `*` (unsavable) must reject with 400 WITHOUT resolving or removing the ask.
        let (reply_tx, mut reply_rx) = oneshot::channel();
        requests.inner.lock().await.insert(
            "wild".to_string(),
            PendingPermission {
                session: Some(session),
                message_id: None,
                call_id: None,
                tool: None,
                action: Action::Bash,
                resource: Resource::Command("*".to_string()),
                remember: RememberScope::LegacyAction,
                reply: reply_tx,
                group: groups::Group::default(),
            },
        );
        let ok_control = StubPermissionsControl {
            fail_save: false,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let Err(err) = requests
            .reply(
                session,
                "wild",
                PermissionReply::Always,
                None,
                Some(&ok_control),
            )
            .await
        else {
            panic!("unsavable wildcard grant must fail");
        };
        assert!(err.text().contains("cannot be saved"));
        assert_eq!(
            ok_control.calls.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(requests.count().await, 1);
        assert!(matches!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        // 2. Failing `add_grant` must also leave the ask pending so the caller can retry with Once.
        let (reply_tx2, mut reply_rx2) = oneshot::channel();
        requests.inner.lock().await.insert(
            "exact".to_string(),
            PendingPermission {
                session: Some(session),
                message_id: None,
                call_id: None,
                tool: None,
                action: Action::Bash,
                resource: Resource::Command("git status".to_string()),
                remember: RememberScope::Exact(ExactSubject::new(
                    PermissionTarget::Command,
                    "git status",
                )),
                reply: reply_tx2,
                group: groups::Group::default(),
            },
        );
        let failing_control = StubPermissionsControl {
            fail_save: true,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let Err(err) = requests
            .reply(
                session,
                "exact",
                PermissionReply::Always,
                None,
                Some(&failing_control),
            )
            .await
        else {
            panic!("failing add_grant must fail");
        };
        assert!(err.text().contains("disk full"));
        assert_eq!(
            failing_control
                .calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(requests.inner.lock().await.contains_key("exact"));
        assert!(matches!(
            reply_rx2.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        // Following up with AllowOnce resolves the still-pending ask cleanly.
        assert!(
            requests
                .reply(
                    session,
                    "exact",
                    PermissionReply::Once,
                    None,
                    Some(&failing_control),
                )
                .await
                .map_err(|error| error.text().to_owned())?
        );
        assert!(matches!(reply_rx2.await?, Decision::AllowOnce));
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod shutdown_order_tests {
    use super::*;
    use crate::engine::{AgentSpec, CreateSession, EventBus, SessionEngine};
    use crate::provider::ProviderRouter;
    use crate::provider::{Capabilities, CompletionRequest, EventStream, Provider, ProviderError};
    use crate::provider_test_support::{FakeProvider, FakeStep};
    use crate::tool::{Mode, PermissionPlane, PermissionRules, Rule};
    use axum::{body::Body, http::Request};
    use hya_native_v3_wire::domain::{AgentName, FinishCause, FinishReason, ModelRef, Role};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tower::ServiceExt;

    struct CountingProvider {
        inner: FakeProvider,
        rounds: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Provider for CountingProvider {
        fn id(&self) -> &str {
            self.inner.id()
        }
        fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
            self.inner.capabilities(model)
        }
        async fn stream(
            &self,
            request: CompletionRequest,
            session: SessionId,
            message: MessageId,
        ) -> Result<EventStream, ProviderError> {
            self.rounds.fetch_add(1, Ordering::SeqCst);
            self.inner.stream(request, session, message).await
        }
    }

    #[tokio::test]
    async fn restart_cancels_permission_wait_before_stopping_bridge() {
        for restart in [true, false] {
            let (permission, asks) = PermissionPlane::new(PermissionRules::new(vec![Rule::new(
                Action::Bash,
                "*",
                Mode::Ask,
            )]));
            let provider = FakeProvider::scripted_turns(vec![
                vec![
                    FakeStep::ToolCall {
                        name: "bash".into(),
                        input: serde_json::json!({"command":"true"}),
                    },
                    FakeStep::Finish(FinishReason::ToolCalls),
                ],
                vec![
                    FakeStep::Text("unexpected next provider round".into()),
                    FakeStep::Finish(FinishReason::Stop),
                ],
            ]);
            let provider = Arc::new(CountingProvider {
                inner: provider,
                rounds: AtomicUsize::new(0),
            });
            let engine = Arc::new(SessionEngine::new(
                SessionStore::connect_memory().await.unwrap(),
                Arc::new(ProviderRouter::new().with(provider.clone())),
                crate::server::test_support::test_runtime(Arc::new(
                    crate::tool::ToolRegistry::default(),
                )),
                permission,
                EventBus::default(),
            ));
            let agent = Arc::new(AgentSpec {
                name: AgentName::new("build"),
                model: ModelRef::new("fake"),
                system_prompt: String::new(),
                workdir: std::env::temp_dir(),
                reasoning: None,
            });
            let session = engine
                .create(CreateSession {
                    parent: None,
                    project: None,
                    kind: hya_native_v3_wire::domain::SessionKind::Project,
                    agent: agent.name.clone(),
                    model: agent.model.clone(),
                    workdir: agent.workdir.to_string_lossy().into_owned(),
                })
                .await
                .unwrap();
            let app = crate::server::AppState::builder(engine.clone(), agent)
                .with_permission_requests(asks)
                .build();
            let router = crate::server::router(app.clone());
            let st = app.server_state();
            // Hold the bridge at its pending-map await, with the ask reply still
            // owned by the bridge future rather than inserted into the map.
            let pending = st.permission_requests.inner.lock().await;
            let mut events = engine.bus().subscribe();
            let response = router
                .oneshot(
                    Request::post(format!("/v2/sessions/{session}/turns"))
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"prompt":{"text":"run"}}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(response.status().is_success());
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if matches!(
                        events.recv().await.unwrap().event,
                        Event::ToolCallRequested { .. }
                    ) {
                        break;
                    }
                }
            })
            .await
            .unwrap();
            // All work is on this runtime thread: let the tool submit its ask and
            // the bridge reach the held lock before starting the stop.
            tokio::time::timeout(
                Duration::from_secs(5),
                st.permission_requests.bridge_waiting.notified(),
            )
            .await
            .unwrap();
            let tracked = st.tasks.token();
            let stopping = tokio::spawn(async move {
                if restart {
                    app.stop_for_restart(Duration::from_secs(5)).await.unwrap();
                } else {
                    app.shutdown().await;
                }
            });
            // Model another server service that joins only after the turn ends.
            // This exposes bridge failure before the old shutdown reaches drain.
            let finish = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let event = events.recv().await.unwrap().event;
                    if let Event::MessageFinished {
                        role: Role::Assistant,
                        finish,
                        cause,
                        ..
                    } = event
                    {
                        break (finish, cause);
                    }
                }
            })
            .await;
            drop(tracked);
            drop(pending);
            stopping.await.unwrap();
            assert_eq!(
                finish.unwrap(),
                (FinishReason::Cancelled, Some(FinishCause::Shutdown))
            );
            assert_eq!(
                provider.rounds.load(Ordering::SeqCst),
                1,
                "provider reopened during stop"
            );
            let log = engine.store().replay(session).await.unwrap();
            assert!(
                !log.iter()
                    .any(|e| matches!(&e.event, Event::ToolError { message_text, .. }
                if message_text.contains("unavailable")))
            );
            assert!(
                !log.iter()
                    .any(|e| matches!(&e.event, Event::TextDelta { delta, .. }
                if delta.contains("unexpected next provider round")))
            );
        }
    }
}

#[cfg(test)]
mod approval_tests;
