use futures::future::BoxFuture;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::tool::{Action, GrantScope, Mode, PermissionModel, PermissionPlane, Rule};
use hya_native_v3_wire::domain::{ActorClaim, AgentName, Event, SessionId, ToolCallId};

use crate::tool::permission_batch::{
    BatchSnapshot, CallApproval, CallConsent, GrantId, GroupedAsk, ScopedGrant,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::engine::hooks::HookChain;
use crate::engine::permission_mode::{ModeApprover, SessionPermissionMode, derive_plane};
use crate::engine::store_bridge::commit_permission_change;

use super::SessionEngine;
use crate::core_kernel::CoreError;
use crate::engine::TurnBinding;

type PolicyView = Arc<dyn Fn() -> (u64, PermissionPlane) + Send + Sync>;
type StepView = (u64, PermissionPlane, Option<Arc<dyn BatchSnapshot>>);
type ScanView = Arc<dyn Fn() -> Arc<dyn BatchSnapshot> + Send + Sync>;
type SessionPolicyCell = Arc<RwLock<SessionPolicy>>;

#[derive(Default)]
pub(super) struct SessionPermissions {
    modes: RwLock<HashMap<SessionId, RecordedMode>>,
    changes: AtomicU64,
    sessions: Mutex<HashMap<SessionId, SessionPolicyCell>>,
    pub(super) grants: Arc<super::scoped_grants::ScopedGrants>,
    step_approvals: RwLock<Option<mpsc::UnboundedSender<StepApprovalBatch>>>,
}

/// A model step's pending checks. The bridge acknowledges once the prompt
/// heads are visible to legacy interaction clients.
pub struct StepApprovalBatch {
    /// Concrete checks with group identities.
    pub asks: Vec<GroupedAsk>,
    /// Cancels when the step or its owning turn ends.
    pub finished: CancellationToken,
    /// Notification that registration and publication have completed.
    pub published: oneshot::Sender<()>,
    /// Whether the decisions still reflect the session’s live policy.
    pub policy_current: Box<dyn Fn() -> bool + Send>,
}

struct RecordedMode {
    seq: u64,
    revision: u64,
    value: Option<SessionPermissionMode>,
}

#[derive(Default)]
struct CanonicalPathCache {
    watched: HashMap<OsString, (u64, u64)>,
}

impl CanonicalPathCache {
    fn resolve(
        &mut self,
        path: &Path,
        watches: &crate::core_kernel::kernel::WorkspaceWatches,
    ) -> Result<PathBuf, crate::tool::project_scope::Unresolved> {
        let raw = path.as_os_str();
        let revision = watches.path_revision(path);
        if revision.is_some() && self.watched.get(raw).copied() == revision {
            return Ok(path.to_owned());
        }
        let canonical = crate::tool::project_scope::resolve_path(path);
        // Symlink targets can depend on directories outside the native watch.
        // Only reuse canonical spellings inside the watched tree.
        if let Some(revision) = revision
            && canonical.as_ref().ok().map(|path| path.as_os_str()) == Some(raw)
            && !path.components().any(|part| part == Component::ParentDir)
        {
            if self.watched.len() == 1024 {
                self.watched.clear();
            }
            self.watched.insert(raw.to_owned(), revision);
        } else {
            self.watched.remove(raw);
        }
        canonical
    }
}

struct SessionPolicy {
    root: SessionId,
    binding: TurnBinding,
    workdir: PathBuf,
    roots: Vec<PathBuf>,
    scope: crate::tool::ProjectScope,
    external_dirs: Vec<PathBuf>,
    grant_scope: GrantScope,
    view: Arc<dyn Fn() -> StepView + Send + Sync>,
    scan: Option<ScanView>,
    ask_hooks: Option<Arc<HookChain>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct LiveParentRoots {
    pub(super) project: hya_native_v3_wire::domain::ProjectId,
    pub(super) roots: Vec<PathBuf>,
}

pub(super) struct ToolPermission {
    current: PolicyView,
    step: Arc<dyn Fn() -> StepView + Send + Sync>,
    approver: Arc<LiveModeApprover>,
    store: crate::store::SessionStore,
}

pub(super) struct PermissionBudgetCheckpoint {
    pub(super) events: Vec<Event>,
    pub(super) on_commit: Box<dyn FnOnce() + Send>,
}

impl ToolPermission {
    pub(super) fn generation(&self) -> u64 {
        (self.current)().0
    }

    pub(super) fn view(&self) -> (u64, PermissionPlane) {
        let (generation, plane, _) = self.step_view();
        (generation, plane)
    }

    pub(super) fn step_view(&self) -> StepView {
        let (generation, plane, snapshot) = (self.step)();
        let plane = plane
            .append_interceptor(self.approver.clone())
            .prepend_interceptor(Arc::new(LivePermissionAsk(Arc::clone(
                &self.approver.policy,
            ))));
        (generation, plane, snapshot)
    }

    pub(super) async fn execute_tool(
        &self,
        tool: &dyn crate::tool::Tool,
        ctx: &crate::tool::ToolCtx,
        input: serde_json::Value,
    ) -> Result<serde_json::Value, crate::tool::ToolError> {
        if tool.name() == "grep" {
            let cell = self.approver.policy.clone();
            crate::core_kernel::kernel::tools::with_grep_policy(
                move || {
                    let scan = cell
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .scan
                        .clone();
                    scan.map(|read| read())
                },
                tool.execute(ctx, input),
            )
            .await
        } else {
            tool.execute(ctx, input).await
        }
    }

    pub(super) fn plane(&self) -> PermissionPlane {
        self.view().1
    }

    /// Fence the execution handoff in the first poll, including when the
    /// executor defers that poll. Once admitted, the call can finish under
    /// later generations, with each late resource check using its live policy.
    pub(super) async fn dispatch<T>(
        &self,
        generation: u64,
        execution: impl Future<Output = T>,
    ) -> Option<T> {
        let mut execution = std::pin::pin!(execution);
        let mut admitted = false;
        std::future::poll_fn(|cx| {
            if !admitted {
                if self.generation() != generation {
                    return std::task::Poll::Ready(None);
                }
                admitted = true;
            }
            execution.as_mut().poll(cx).map(Some)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn approve_step_call(
        &self,
        approval: &mut CallApproval,
        plane: PermissionPlane,
        invocation: &crate::tool::Invocation,
        model: PermissionModel,
        generation: u64,
        consent: &mut CallConsent,
        parked: bool,
    ) -> Result<Option<PermissionPlane>, crate::tool::PermissionError> {
        approval
            .authorize_next(
                plane,
                invocation,
                model,
                generation,
                self.current.clone(),
                consent,
                parked,
            )
            .await
    }

    pub(super) async fn live_parent_roots(&self) -> Option<LiveParentRoots> {
        let root = self.approver.root;
        if self.approver.session == root {
            return None;
        }
        let project = self.approver.modes.grants.inherited_project(root)?;
        // A missing or unreadable project cannot provide inherited authority.
        let roots = match self.store.get_project(project).await {
            Ok(Some(found)) if !found.archived => found
                .roots
                .into_iter()
                .map(PathBuf::from)
                .map(|root| crate::tool::project_scope::resolve_path(&root).unwrap_or(root))
                .collect(),
            Ok(_) => Vec::new(),
            Err(error) => {
                tracing::warn!(%project, %error, "could not refresh inherited grant roots");
                Vec::new()
            }
        };
        Some(LiveParentRoots { project, roots })
    }

    pub(super) fn apply_grants(
        &self,
        call: ToolCallId,
        approval: &mut CallApproval,
        parent_roots: Option<&LiveParentRoots>,
    ) {
        let policy = self
            .approver
            .policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.approver.modes.grants.apply(
            self.approver.session,
            self.approver.root,
            &policy.scope,
            call,
            approval,
            parent_roots,
        );
    }

    pub(super) fn grant_audit_refs(
        &self,
        ids: impl Iterator<Item = GrantId>,
    ) -> Vec<hya_native_v3_wire::domain::permission::PermissionGrantRef> {
        self.approver
            .modes
            .grants
            .audit_refs(ids, self.approver.session, self.approver.root)
    }

    pub(super) async fn dispatch_granted<T>(
        &self,
        engine: &SessionEngine,
        actor_claim: Option<&ActorClaim>,
        generation: u64,
        grants: &[GrantId],
        parent_roots: Option<&LiveParentRoots>,
        execution: impl Future<Output = T>,
    ) -> Result<Option<T>, CoreError> {
        if grants.is_empty() {
            return Ok(self.dispatch(generation, execution).await);
        }
        let ledger = &self.approver.modes.grants;
        let lock = ledger.mutation.clone().lock_owned().await;
        if self.live_parent_roots().await.as_ref() != parent_roots
            || self.generation() != generation
        {
            return Ok(None);
        }
        let session = self.approver.session;
        let root = self.approver.root;
        let Some(staged) = ledger.charge_plan(grants, session, root) else {
            return Ok(None);
        };
        let charged = if staged.is_empty() {
            let charged = ledger.charge(grants, session, root);
            drop(lock);
            charged
        } else {
            let ids = grants.to_vec();
            let modes = self.approver.modes.clone();
            let publish = engine.clone();
            commit_permission_change(
                &engine.store,
                actor_claim,
                session,
                staged,
                move |envelopes| {
                    let charged = modes.grants.charge(&ids, session, root);
                    drop(lock);
                    publish.publish_envelopes(envelopes);
                    charged
                },
            )
            .await?
        };
        if charged {
            Ok(self.dispatch(generation, execution).await)
        } else {
            Ok(None)
        }
    }

    pub(super) fn follow_approval(
        &self,
        plane: PermissionPlane,
        generation: u64,
    ) -> PermissionPlane {
        plane.follow_session_approval(generation, self.current.clone())
    }
}

impl SessionPermissions {
    pub(super) fn record_mode(&self, session: SessionId, seq: u64, value: Option<&str>) {
        let mut modes = self
            .modes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if modes.get(&session).is_none_or(|mode| mode.seq < seq) {
            modes.insert(
                session,
                RecordedMode {
                    seq,
                    revision: self.changes.fetch_add(1, Ordering::Relaxed) + 1,
                    value: value.map(|mode| {
                        SessionPermissionMode::parse(mode).unwrap_or(SessionPermissionMode::Manual)
                    }),
                },
            );
        }
    }

    fn mode(&self, session: SessionId, root: SessionId) -> (u64, Option<SessionPermissionMode>) {
        let modes = self
            .modes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let own = modes.get(&session);
        let inherited = modes.get(&root);
        let revision = own
            .map_or(0, |mode| mode.revision)
            .max(inherited.map_or(0, |mode| mode.revision));
        let value = inherited
            .and_then(|mode| mode.value.as_ref())
            .or_else(|| own.and_then(|mode| mode.value.as_ref()))
            .cloned();
        (revision, value)
    }

    pub(super) fn remove(&self, sessions: &[SessionId]) {
        self.grants.remove(sessions);
        let mut cached = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut modes = self
            .modes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for session in sessions {
            cached.remove(session);
            modes.remove(session);
        }
    }
}

fn effective_model(
    process: PermissionModel,
    mode: Option<&SessionPermissionMode>,
) -> PermissionModel {
    match mode {
        Some(SessionPermissionMode::Yolo) => PermissionModel::Bypass,
        Some(SessionPermissionMode::Policy(model)) => *model,
        Some(SessionPermissionMode::Manual | SessionPermissionMode::Bundle { .. })
            if matches!(process, PermissionModel::Danger | PermissionModel::Bypass) =>
        {
            PermissionModel::Default
        }
        _ => process,
    }
}

struct LivePermissionAsk(SessionPolicyCell);

impl LivePermissionAsk {
    fn interceptor(&self) -> Option<crate::engine::bundle_hooks::BundlePermissionInterceptor> {
        let hooks = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ask_hooks
            .clone()?;
        Some(crate::engine::bundle_hooks::BundlePermissionInterceptor::new(hooks))
    }
}

impl crate::tool::PermissionInterceptor for LivePermissionAsk {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        self.interceptor()?.semantic_identity_v1()
    }

    fn intercept<'a>(
        &'a self,
        session: Option<SessionId>,
        action: Action,
        resource: &'a crate::tool::Resource,
    ) -> BoxFuture<'a, Option<crate::tool::Decision>> {
        Box::pin(async move {
            self.interceptor()?
                .intercept(session, action, resource)
                .await
        })
    }
}

struct LiveModeApprover {
    modes: Arc<SessionPermissions>,
    session: SessionId,
    root: SessionId,
    policy: SessionPolicyCell,
    agent: AgentName,
}

impl crate::tool::PermissionInterceptor for LiveModeApprover {
    fn intercept<'a>(
        &'a self,
        _session: Option<SessionId>,
        action: Action,
        resource: &'a crate::tool::Resource,
    ) -> BoxFuture<'a, Option<crate::tool::Decision>> {
        Box::pin(async move {
            let (_, Some(SessionPermissionMode::Bundle { bundle, mode })) =
                self.modes.mode(self.session, self.root)
            else {
                return None;
            };
            let hooks = self
                .policy
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .binding
                .permission_mode_hooks(&bundle, &mode)?;
            ModeApprover::new(hooks, self.root, Some(self.agent.clone()), bundle, mode)
                .intercept(Some(self.session), action, resource)
                .await
        })
    }
}

#[derive(Clone, Default)]
pub(super) struct ModeRevisions(Arc<Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<u64>>>>>);

impl ModeRevisions {
    fn for_root(&self, root: SessionId) -> Arc<tokio::sync::Mutex<u64>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(root)
            .or_default()
            .clone()
    }
}

impl SessionEngine {
    /// Read the root mode revision, or return `None` while a mode write is pending.
    pub fn permission_mode_revision(&self, root: SessionId) -> Option<u64> {
        self.permission_mode_revisions
            .for_root(root)
            .try_lock()
            .ok()
            .map(|guard| *guard)
    }

    /// Apply a decision synchronously if the mode revision still matches.
    pub fn with_permission_mode_revision(
        &self,
        root: SessionId,
        revision: u64,
        apply: impl FnOnce(),
    ) {
        let state = self.permission_mode_revisions.for_root(root);
        if let Ok(current) = state.try_lock()
            && *current == revision
        {
            apply();
        }
    }

    /// The lineage root of `session` and the permission mode it records
    /// (`None` when the tree uses the process default).
    async fn recorded_permission_mode(
        &self,
        session: SessionId,
    ) -> Result<(SessionId, Option<String>), CoreError> {
        let (root, _) = self.session_lineage(session).await?;
        let mode = self
            .store
            .with_projection(root, |projection| {
                projection.session.permission_mode.clone()
            })
            .await?;
        Ok((root, mode))
    }

    /// Effective permission mode of a session tree, including its scoped default.
    ///
    /// # Errors
    /// Returns lineage store errors or failures to bind the inherited scope.
    pub async fn permission_mode(&self, session: SessionId) -> Result<String, CoreError> {
        self.permission_mode_for_binding(session, None).await
    }

    /// Report the session tree's mode using an existing session binding when supplied.
    ///
    /// # Errors
    /// Returns lineage store errors or failures to bind the inherited scope.
    pub async fn permission_mode_for_binding(
        &self,
        session: SessionId,
        binding: Option<&TurnBinding>,
    ) -> Result<String, CoreError> {
        let (_, recorded) = self.recorded_permission_mode(session).await?;
        if let Some(mode) = recorded {
            return Ok(mode);
        }
        let refreshed = if binding.is_none()
            && self
                .catalog_refresh
                .as_ref()
                .is_some_and(|refresh| refresh.enforces_project_trust())
        {
            Some(self.acquire_session_catalog(session).await?)
        } else {
            None
        };
        let plane = binding
            .or(refreshed.as_ref())
            .and_then(TurnBinding::scoped_permission)
            .unwrap_or(&self.permission);
        Ok(
            crate::engine::permission_mode::SessionPermissionMode::process_default(
                plane.invocation_model(),
            )
            .as_wire(),
        )
    }

    /// Determine whether an outstanding ask is now allowed under an explicitly
    /// selected auto-approval mode, using the session's current scoped policy.
    ///
    /// # Errors
    /// Returns store or session binding failures.
    pub async fn reevaluate_permission_ask(
        &self,
        session: SessionId,
        action: crate::tool::Action,
        resource: &crate::tool::Resource,
        tool: Option<&str>,
    ) -> Result<Option<crate::tool::Decision>, CoreError> {
        use crate::tool::{Action, Decision, Invocation, Mode, PermissionModel, Resource};
        let (_, recorded) = self.recorded_permission_mode(session).await?;
        if !matches!(
            recorded.as_deref(),
            Some("yolo" | "bypass" | "accept_edits" | "dont_ask")
        ) {
            return Ok(None);
        }
        let binding = self.acquire_session_catalog(session).await?;
        let plane = self.mode_permission_plane(&binding, session, None).await?;
        let model = plane.invocation_model();
        if !matches!(
            model,
            Some(
                PermissionModel::Bypass
                    | PermissionModel::Danger
                    | PermissionModel::AcceptEdits
                    | PermissionModel::DontAsk
            )
        ) {
            return Ok(None);
        }
        let plane = if model == Some(PermissionModel::AcceptEdits)
            && plane.has_policy()
            && (action == Action::Edit || action.as_str() == "write")
            && let Resource::Path(path) = resource
            && !path.contains("://")
        {
            let projection = self.store.read_projection_shared(session).await?;
            let workdir = binding.workdir();
            let workspace = self.session_workspace(session, &projection, workdir).await;
            let scope = crate::tool::ProjectScope::new(workdir, &workspace.roots);
            let target = crate::tool::path::resolve_file(workdir, path);
            if scope.contains(&target) {
                plane
            } else {
                plane.with_invocation_model(PermissionModel::Default)
            }
        } else {
            plane
        };
        let invocation = match (&action, resource) {
            (Action::Tool, Resource::Tool(name)) => Some(Invocation::tool(name, Mode::Ask)),
            (Action::Mcp, Resource::Command(name)) => Some(Invocation::mcp(name)),
            (Action::Bash, Resource::Command(command)) => {
                Some(Invocation::command(tool.unwrap_or("bash"), command))
            }
            _ => tool.map(|name| {
                Invocation::tool(name, Mode::Ask).with_resource(action.clone(), resource.clone())
            }),
        };
        let outcome = match invocation {
            Some(invocation) => plane.evaluate_invocation(&invocation).mode,
            None if plane
                .check_non_interactive(action, resource, None)
                .await
                .is_ok() =>
            {
                Mode::Allow
            }
            None if matches!(
                model,
                Some(PermissionModel::Bypass | PermissionModel::DontAsk)
            ) =>
            {
                Mode::Deny
            }
            None => Mode::Ask,
        };
        Ok(match outcome {
            Mode::Allow => Some(Decision::AllowOnce),
            Mode::Ask => None,
            Mode::Deny => Some(Decision::Reject { feedback: None }),
        })
    }

    /// Every selectable permission mode in the global view: the built-in
    /// `manual` and `yolo`, then each base-published bundle's declared modes
    /// (after refreshing the runtime catalog so newly installed bundles
    /// appear). Project bundles' modes are not listed (see
    /// [`Self::session_permission_modes`]).
    pub async fn permission_modes(
        &self,
    ) -> Vec<crate::engine::permission_mode::PublishedPermissionMode> {
        self.refresh_catalog_for_bundle_api().await;
        let mut modes = crate::engine::permission_mode::builtin_permission_modes();
        modes.extend(self.runtime.published_permission_modes());
        modes
    }

    /// Every permission mode selectable in `session`: the built-ins, then
    /// each bundle mode published in the session's catalog scope (a Project
    /// session also sees its Project bundles' modes).
    ///
    /// # Errors
    /// [`CoreError::Invalid`] for an unknown session; bind failures.
    pub async fn session_permission_modes(
        &self,
        session: SessionId,
    ) -> Result<Vec<crate::engine::permission_mode::PublishedPermissionMode>, CoreError> {
        let binding = self.acquire_session_catalog(session).await?;
        let mut modes = crate::engine::permission_mode::builtin_permission_modes();
        modes.extend(binding.published_permission_modes());
        Ok(modes)
    }

    /// Set the permission mode of `session`'s tree.
    ///
    /// The event is appended to the lineage root, so every descendant
    /// (subagent) session uses the same mode. `mode` must be `manual`,
    /// `yolo`, or a `<bundle-id>/<mode-id>` published by an installed
    /// bundle. The change applies to the next permission check of every
    /// session in the tree, including turns already running. Returns the
    /// root session.
    ///
    /// # Errors
    /// Returns [`CoreError::Invalid`] for an absent session or an unknown or
    /// unavailable mode, plus store errors from event emission.
    pub async fn set_permission_mode(
        &self,
        session: SessionId,
        mode: &str,
    ) -> Result<SessionId, CoreError> {
        let parsed = crate::engine::permission_mode::SessionPermissionMode::parse(mode)
            .ok_or_else(|| CoreError::Invalid(format!("unknown permission mode: {mode:?}")))?;
        if let crate::engine::permission_mode::SessionPermissionMode::Bundle { .. } = &parsed {
            let wire = parsed.as_wire();
            // Validate in the session's scope; an unknown session falls back
            // to the global view and fails the existence check below.
            let available = match self.session_permission_modes(session).await {
                Ok(modes) => modes,
                Err(_) => self.permission_modes().await,
            };
            if !available.iter().any(|published| published.id == wire) {
                return Err(CoreError::Invalid(format!(
                    "permission mode is not available: {mode:?}"
                )));
            }
        }
        if !self.session_exists(session).await? {
            return Err(CoreError::Invalid(format!("session not found: {session}")));
        }
        let (root, _) = self.session_lineage(session).await?;
        if !self.session_exists(root).await? {
            return Err(CoreError::Invalid(format!(
                "session root not found: {root}"
            )));
        }
        let state = self.permission_mode_revisions.for_root(root);
        let store = self.store.clone();
        // The write queue can commit after its caller is dropped. Keep the
        // revision guarded in the task that observes the write acknowledge.
        let envelopes = tokio::spawn(async move {
            let mut revision = state.lock().await;
            *revision += 1;
            store
                .append_interactive_event(
                    root,
                    Event::SessionPermissionModeSet {
                        session: root,
                        mode: parsed.as_wire(),
                    },
                )
                .await
        })
        .await
        .map_err(CoreError::runtime_refresh)??;
        self.emit_committed(envelopes).await;
        Ok(root)
    }

    /// Find the lineage once for a session. Sequence-aware mode publication
    /// prevents a concurrent fold from overwriting a newer committed switch.
    async fn permission_root(&self, session: SessionId) -> Result<SessionId, CoreError> {
        if let Some(root) = self
            .session_permissions
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&session)
            .map(|entry| {
                entry
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .root
            })
        {
            return Ok(root);
        }
        let (root, _) = self.session_lineage(session).await?;
        for id in [root, session]
            .into_iter()
            .take(if root == session { 1 } else { 2 })
        {
            let (seq, mode) = self
                .store
                .with_projection(id, |projection| {
                    (
                        projection.last_seq,
                        projection.session.permission_mode.clone(),
                    )
                })
                .await?;
            self.session_permissions
                .record_mode(id, seq, mode.as_deref());
        }
        Ok(root)
    }

    /// Derive the current permission plane for a control-plane reevaluation.
    async fn mode_permission_plane(
        &self,
        binding: &TurnBinding,
        session: SessionId,
        agent: Option<&AgentName>,
    ) -> Result<PermissionPlane, CoreError> {
        let (root, recorded) = self.recorded_permission_mode(session).await?;
        let scoped = binding.scoped_permission();
        let plane = scoped
            .unwrap_or(&self.permission)
            .with_permission_workdir(binding.workdir().to_path_buf());
        let Some(recorded) = recorded else {
            return Ok(plane);
        };
        let mode = SessionPermissionMode::parse(&recorded).unwrap_or(SessionPermissionMode::Manual);
        let approver = match &mode {
            SessionPermissionMode::Bundle { bundle, mode } => {
                binding.permission_mode_hooks(bundle, mode).map(|hooks| {
                    Arc::new(ModeApprover::new(
                        hooks,
                        root,
                        agent.cloned(),
                        bundle.clone(),
                        mode.clone(),
                    )) as Arc<dyn crate::tool::PermissionInterceptor>
                })
            }
            _ => None,
        };
        Ok(derive_plane(&plane, &mode, approver))
    }

    /// Install the host bridge for a server that owns legacy interaction views.
    pub fn attach_step_approvals(&self) -> mpsc::UnboundedReceiver<StepApprovalBatch> {
        let (send, receive) = mpsc::unbounded_channel();
        *self
            .session_permissions
            .step_approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(send);
        receive
    }

    pub(super) async fn publish_step_approvals(
        &self,
        permission: &ToolPermission,
        plane: &PermissionPlane,
        generation: u64,
        asks: Vec<GroupedAsk>,
        finished: CancellationToken,
    ) {
        let send = self
            .session_permissions
            .step_approvals
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(send) = send {
            let (published, ack) = oneshot::channel();
            let current = permission.current.clone();
            if send
                .send(StepApprovalBatch {
                    asks,
                    finished: finished.clone(),
                    published,
                    policy_current: Box::new(move || current().0 == generation),
                })
                .is_ok()
            {
                tokio::select! {
                    _ = finished.cancelled() => {}
                    _ = ack => {}
                }
            }
        } else {
            for ask in asks {
                plane.send_grouped_ask(ask);
            }
        }
    }

    /// Issue and record a grant against a bound session. A Call grant requires
    /// a call id. Step and Turn grants require a live scope.
    pub async fn issue_scoped_grant(
        &self,
        session: SessionId,
        mut grant: ScopedGrant,
        call: Option<ToolCallId>,
    ) -> Result<Option<GrantId>, CoreError> {
        use crate::tool::permission_batch::ApprovalScope;
        if (grant.scope == ApprovalScope::Call) != call.is_some() {
            return Ok(None);
        }
        // Serialize scope issuance with the terminal message write so replay
        // cannot see a Step or Turn grant issued after the scope closed.
        let message_guard = self.turn_gate.message_guard(session).await;
        let turn = if grant.scope != ApprovalScope::Session {
            let Some((message, lifetime)) = message_guard
                .as_ref()
                .and_then(|guard| self.turn_gate.grant_turn(session, guard))
            else {
                return Ok(None);
            };
            if !self
                .store
                .with_projection(session, |projection| {
                    projection.session.messages.iter().any(|row| {
                        row.id == message
                            && row.role == hya_native_v3_wire::domain::Role::Assistant
                            && row.finish.is_none()
                    })
                })
                .await?
            {
                return Ok(None);
            }
            lifetime
        } else {
            std::sync::Weak::new()
        };
        self.load_session_grants(session).await?;
        let ledger = &self.session_permissions.grants;
        let lock = ledger.mutation.clone().lock_owned().await;
        let entry = {
            let sessions = self
                .session_permissions
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(policy) = sessions.get(&session) else {
                return Ok(None);
            };
            let policy = policy
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            grant.issued_at_generation = (policy.view)().0;
            ledger.prepare_issue(
                session,
                grant,
                call,
                turn,
                policy.scope.roots().to_vec(),
                match &policy.grant_scope {
                    GrantScope::Project(project) => project.parse().ok(),
                    GrantScope::Session(_) => None,
                },
            )
        };
        let Some(entry) = entry else {
            return Ok(None);
        };
        let id = entry.id;
        let publish = self.clone();
        let event = Event::PermissionGrantIssued {
            session,
            grant: entry.issued(),
        };
        commit_permission_change(&self.store, None, session, vec![event], move |envelopes| {
            publish
                .session_permissions
                .grants
                .commit_issue(session, entry);
            drop(lock);
            drop(message_guard);
            publish.publish_envelopes(envelopes);
        })
        .await?;
        Ok(Some(id))
    }

    /// Revoke one grant issued by this session.
    #[cfg(test)]
    pub(crate) async fn revoke_scoped_grant(
        &self,
        session: SessionId,
        id: GrantId,
    ) -> Result<bool, CoreError> {
        self.revoke_grant(session, id, false).await
    }

    /// Revoke an active step, turn, or session grant issued by this session.
    pub async fn revoke_session_grant(
        &self,
        session: SessionId,
        id: GrantId,
    ) -> Result<bool, CoreError> {
        self.revoke_grant(session, id, false).await
    }

    async fn revoke_grant(
        &self,
        session: SessionId,
        id: GrantId,
        session_only: bool,
    ) -> Result<bool, CoreError> {
        self.load_session_grants(session).await?;
        let ledger = &self.session_permissions.grants;
        let lock = ledger.mutation.clone().lock_owned().await;
        let Some(grant) = ledger.revocation(session, id, session_only) else {
            return Ok(false);
        };
        let publish = self.clone();
        let event = Event::PermissionGrantRevoked {
            session,
            grant,
            reason: hya_native_v3_wire::domain::permission::PermissionRevocation::Revoked,
        };
        commit_permission_change(&self.store, None, session, vec![event], move |envelopes| {
            let revoked = publish
                .session_permissions
                .grants
                .revoke(session, id, session_only);
            drop(lock);
            publish.publish_envelopes(envelopes);
            revoked
        })
        .await
    }

    pub(super) async fn permission_budget_checkpoint(
        &self,
        session: SessionId,
    ) -> Option<PermissionBudgetCheckpoint> {
        let modes = self.session_permissions.clone();
        let ledger = &modes.grants;
        if !ledger.has_pending_budget(session) {
            return None;
        }
        let lock = ledger.mutation.clone().lock_owned().await;
        let (root, events) = ledger.budget_checkpoint(session);
        if events.is_empty() {
            ledger.finish_budget_checkpoint(session, root);
            return None;
        }
        Some(PermissionBudgetCheckpoint {
            events,
            on_commit: Box::new(move || {
                modes.grants.finish_budget_checkpoint(session, root);
                drop(lock);
            }),
        })
    }

    pub(super) async fn flush_permission_budget(
        &self,
        session: SessionId,
        actor_claim: Option<&ActorClaim>,
    ) -> Result<(), CoreError> {
        if let Some(checkpoint) = self.permission_budget_checkpoint(session).await {
            let engine = self.clone();
            commit_permission_change(
                &self.store,
                actor_claim,
                session,
                checkpoint.events,
                move |envelopes| {
                    (checkpoint.on_commit)();
                    engine.publish_envelopes(envelopes);
                },
            )
            .await?;
        }
        Ok(())
    }

    async fn load_session_grants(&self, session: SessionId) -> Result<(), CoreError> {
        let ledger = &self.session_permissions.grants;
        if !ledger.loaded(session) {
            let _lock = ledger.mutation.lock().await;
            if !ledger.loaded(session) {
                let grants = self
                    .store
                    .with_projection(session, |projection| {
                        projection.session.active_grants.clone()
                    })
                    .await?;
                ledger.restore(session, grants.into_values())?;
            }
        }
        Ok(())
    }

    /// List active step, turn, and session grants issued by this session.
    pub async fn list_session_grants(
        &self,
        session: SessionId,
    ) -> Result<Vec<(GrantId, ScopedGrant)>, CoreError> {
        self.load_session_grants(session).await?;
        Ok(self.session_permissions.grants.list(session))
    }

    /// Subscribe to temporary grant changes.
    pub fn subscribe_session_grants(
        &self,
    ) -> tokio::sync::broadcast::Receiver<super::SessionGrantChange> {
        self.session_permissions.grants.subscribe()
    }

    pub(super) async fn tool_call_permission(
        &self,
        binding: &TurnBinding,
        session: SessionId,
        agent: &AgentName,
        external_dirs: &[PathBuf],
        workspace: &super::roots::SessionWorkspace,
        activation_hooks: Option<&Arc<HookChain>>,
    ) -> Result<ToolPermission, CoreError> {
        let root = self.permission_root(session).await?;
        self.load_session_grants(session).await?;
        if root != session {
            self.load_session_grants(root).await?;
        }
        let source = binding.scoped_permission().unwrap_or(&self.permission);
        let mut sessions = self
            .session_permissions
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = sessions.entry(session);
        let make_policy = || {
            let source = source
                .with_permission_workdir(binding.workdir().to_path_buf())
                .for_session(session)
                .with_grant_scope(workspace.grant_scope.clone());
            let modes = Arc::downgrade(&self.session_permissions);
            let watches = self.workspace_watches.clone();
            let paths = Mutex::new(CanonicalPathCache::default());
            let resolve = move |path: &Path| {
                paths
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .resolve(path, &watches)
            };
            let (view, scan): (Arc<dyn Fn() -> StepView + Send + Sync>, Option<ScanView>) =
                if source.has_policy() {
                    let (compiled, scan) = source.compile_batch_with_scan(
                        &workspace.roots,
                        external_dirs,
                        move |process| {
                            let (revision, mode) = modes
                                .upgrade()
                                .map_or((0, None), |modes| modes.mode(session, root));
                            let model = effective_model(process, mode.as_ref());
                            let approver = match mode {
                                Some(SessionPermissionMode::Bundle { bundle, mode }) => {
                                    Some((bundle, mode))
                                }
                                _ => None,
                            };
                            (revision, model, approver)
                        },
                        resolve,
                    );
                    (
                        Arc::new(move || {
                            let (snapshot, plane) = compiled();
                            (snapshot.generation(), plane, Some(snapshot))
                        }),
                        Some(scan),
                    )
                } else {
                    let base = source.clone();
                    let attachments = external_dirs.to_vec();
                    let legacy = source.track_legacy_grants(move || {
                        let (revision, mode) = modes
                            .upgrade()
                            .map_or((0, None), |modes| modes.mode(session, root));
                        let canonical: Vec<_> = attachments
                            .iter()
                            .filter_map(|dir| resolve(dir).ok())
                            .collect();
                        let rules = canonical
                            .iter()
                            .map(|dir| {
                                Rule::new(
                                    Action::ExternalDirectory,
                                    dir.join("*").to_string_lossy().replace('\\', "/"),
                                    Mode::Allow,
                                )
                            })
                            .collect();
                        let plane = base.with_snapshot_rules(rules);
                        let plane = mode.map_or_else(
                            || plane.clone(),
                            |mode| derive_plane(&plane, &mode, None),
                        );
                        (revision, canonical, plane)
                    });
                    (
                        Arc::new(move || {
                            let (generation, plane) = legacy();
                            (generation, plane, None)
                        }),
                        None,
                    )
                };
            SessionPolicy {
                root,
                binding: binding.clone(),
                workdir: binding.workdir().to_path_buf(),
                roots: workspace.roots.clone(),
                scope: crate::tool::ProjectScope::new(binding.workdir(), &workspace.roots),
                external_dirs: external_dirs.to_vec(),
                grant_scope: workspace.grant_scope.clone(),
                view,
                scan,
                ask_hooks: activation_hooks.cloned(),
            }
        };
        let cell = match entry {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let cell = entry.get();
                let mut current = cell
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if current.binding.generation() <= binding.generation()
                    && (current.binding.generation() != binding.generation()
                        || current.workdir != binding.workdir()
                        || current.roots != workspace.roots
                        || current.external_dirs != external_dirs
                        || current.grant_scope != workspace.grant_scope)
                {
                    *current = make_policy();
                } else if current.binding.generation() == binding.generation() {
                    current.ask_hooks = activation_hooks.cloned();
                }
                cell.clone()
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Arc::new(RwLock::new(make_policy()))).clone()
            }
        };
        drop(sessions);
        let step = {
            let cell = Arc::clone(&cell);
            Arc::new(move || {
                let state = cell
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (state.view)()
            })
        };
        let current = {
            let step = Arc::clone(&step);
            Arc::new(move || {
                let (generation, plane, _) = step();
                (generation, plane)
            })
        };
        Ok(ToolPermission {
            store: self.store.clone(),
            current,
            step,
            approver: Arc::new(LiveModeApprover {
                modes: Arc::clone(&self.session_permissions),
                session,
                root,
                policy: cell,
                agent: agent.clone(),
            }),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::provider::ProviderRouter;
    use crate::tool::PermissionPolicy;
    use crate::tool::{Invocation, PermissionRuleSpec, PermissionRules, ToolRegistry};
    use hya_native_v3_wire::domain::{ModelRef, SessionKind};

    use super::*;
    use crate::engine::engine::roots::SessionWorkspace;
    use crate::engine::{CreateSession, EventBus};

    #[tokio::test]
    async fn concurrent_lineage_checks_see_modes_rules_and_rebind_without_folding_again() {
        let workdir = std::env::current_dir().unwrap();
        let runtime = crate::engine::test_support::runtime(ToolRegistry::default());
        let base = PermissionPlane::new(PermissionRules::default())
            .0
            .with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap());
        let engine = SessionEngine::new(
            crate::store::SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new()),
            runtime.clone(),
            base.clone(),
            EventBus::default(),
        );
        let agent = AgentName::new("hya-main");
        let create = |parent| {
            engine.create(CreateSession {
                parent,
                agent: agent.clone(),
                model: ModelRef::new("fake"),
                workdir: workdir.to_string_lossy().into_owned(),
                project: None,
                kind: SessionKind::Project,
            })
        };
        let root = create(None).await.unwrap();
        let child = create(Some(root)).await.unwrap();
        let bound = runtime.bind_turn(&workdir).unwrap();
        let workspace = SessionWorkspace {
            roots: vec![workdir.clone()],
            grant_scope: GrantScope::Session(root),
        };
        let check = |binding, session| {
            engine.tool_call_permission(binding, session, &agent, &[], &workspace, None)
        };
        let ((root_policy, child_policy), reads) = crate::store::count_projection_reads(async {
            tokio::join!(check(&bound, root), check(&bound, child))
        })
        .await;
        let root_policy = root_policy.unwrap();
        let child_policy = child_policy.unwrap();
        let initial = [root_policy.generation(), child_policy.generation()];
        assert!(reads > 0);

        let command = Invocation::command("bash", "git status");
        assert_eq!(
            child_policy.plane().evaluate_invocation(&command).mode,
            Mode::Ask
        );
        engine.set_permission_mode(child, "yolo").await.unwrap();
        let ((), reads) = crate::store::count_projection_reads(async {
            let (next_root, next_child) = tokio::join!(check(&bound, root), check(&bound, child));
            assert!(next_root.unwrap().generation() > initial[0]);
            assert!(next_child.unwrap().generation() > initial[1]);
            assert_eq!(
                child_policy.plane().evaluate_invocation(&command).mode,
                Mode::Allow
            );
        })
        .await;
        assert_eq!(reads, 0);

        let before_rebind = child_policy.generation();
        runtime
            .publish_catalog(Arc::new(
                crate::engine::AgentCatalog::new(Arc::new(
                    crate::bundle::BundleCatalog::from_prepared(&[]).unwrap(),
                ))
                .unwrap(),
            ))
            .unwrap();
        let rebound = runtime.bind_turn(&workdir).unwrap();
        assert_ne!(bound.generation(), rebound.generation());
        let deny = PermissionPolicy::compile(PermissionRuleSpec {
            deny: vec!["Bash(git *)".into()],
            ..PermissionRuleSpec::default()
        })
        .unwrap();
        let rebound = std::thread::scope(|scope| {
            let race = Arc::new(std::sync::Barrier::new(2));
            let writer = Arc::clone(&race);
            let writer = scope.spawn(move || {
                writer.wait();
                base.replace_policy(deny);
            });
            race.wait();
            let rebound = futures::FutureExt::now_or_never(check(&rebound, child))
                .unwrap()
                .unwrap();
            writer.join().unwrap();
            rebound
        });
        let live_binding =
            |handle: &ToolPermission| handle.approver.policy.read().unwrap().binding.generation();
        assert_eq!(live_binding(&child_policy), live_binding(&rebound));
        assert_ne!(live_binding(&child_policy), bound.generation());
        assert!(child_policy.generation() > before_rebind);
        assert_eq!(child_policy.generation(), rebound.generation());
        let ((), reads) = crate::store::count_projection_reads(async {
            for handle in [&child_policy, &rebound] {
                assert_eq!(
                    handle.plane().evaluate_invocation(&command).mode,
                    Mode::Deny
                );
                assert_eq!(
                    handle
                        .dispatch(before_rebind, async { panic!("stale handle dispatched") })
                        .await,
                    None::<()>
                );
            }
        })
        .await;
        assert_eq!(reads, 0);
    }

    #[tokio::test]
    async fn standalone_saved_grant_revocation_fences_an_authorized_dispatch() {
        let store = crate::store::SessionStore::connect_memory().await.unwrap();
        let (base, mut asks) = PermissionPlane::new_with_policy(
            PermissionRules::default(),
            crate::tool::InvocationPolicy::default().with_model(PermissionModel::Default),
        );
        let runtime = crate::engine::test_support::runtime(ToolRegistry::default());
        let engine = SessionEngine::new(
            store.clone(),
            Arc::new(ProviderRouter::new()),
            runtime.clone(),
            base.clone(),
            EventBus::default(),
        );
        let workdir = std::env::current_dir().unwrap();
        let agent = AgentName::new("hya-main");
        let session = engine
            .create(CreateSession {
                parent: None,
                agent: agent.clone(),
                model: ModelRef::new("fake"),
                workdir: workdir.to_string_lossy().into_owned(),
                project: None,
                kind: SessionKind::Project,
            })
            .await
            .unwrap();
        let binding = runtime.bind_turn(&workdir).unwrap();
        let workspace = SessionWorkspace {
            roots: vec![workdir],
            grant_scope: GrantScope::Session(session),
        };
        let handle = engine
            .tool_call_permission(&binding, session, &agent, &[], &workspace, None)
            .await
            .unwrap();
        let command = "git status";
        let row = crate::store::SavedPermission {
            id: "row".into(),
            project_id: "global".into(),
            action: "bash".into(),
            resource: command.into(),
            time_created_ms: None,
        };
        store.save_permission(&row).await.unwrap();
        base.grant_saved(Action::Bash, &row.resource).await;
        let invocation = Invocation::command("bash", command);
        let (generation, plane) = handle.view();
        assert!(plane.authorize(&invocation).await.is_ok());
        let dispatch = handle.dispatch(generation, async { panic!("revoked grant dispatched") });
        store.remove_saved_permission(&row.id).await.unwrap();
        base.revoke_saved(Action::Bash, &row.resource).await;
        assert_eq!(dispatch.await, None::<()>);
        assert!(handle.generation() > generation);
        let plane = handle.plane();
        let (result, ()) = tokio::join!(plane.authorize(&invocation), async {
            asks.recv()
                .await
                .unwrap()
                .reply
                .send(crate::tool::Decision::Reject { feedback: None })
                .unwrap();
        });
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn running_standalone_tool_uses_live_mode_for_late_external_directory() {
        let (base, mut asks) = PermissionPlane::new_with_policy(
            PermissionRules::default(),
            crate::tool::InvocationPolicy::default().with_model(PermissionModel::Default),
        );
        let (engine, binding, session, agent, workspace) = permission_fixture(base).await;
        engine.set_permission_mode(session, "yolo").await.unwrap();
        let handle = engine
            .tool_call_permission(&binding, session, &agent, &[], &workspace, None)
            .await
            .unwrap();
        let (generation, plane) = handle.view();
        let authorized = plane
            .authorize(&Invocation::command("bash", "pwd"))
            .await
            .unwrap();
        let approved = handle.follow_approval(authorized, generation);
        let started = tokio::sync::Notify::new();
        let changed = tokio::sync::Notify::new();
        let execution = handle.dispatch(generation, async {
            assert_eq!(approved.invocation_model(), Some(PermissionModel::Danger));
            started.notify_one();
            changed.notified().await;
            approved
                .assert(
                    Action::ExternalDirectory,
                    crate::tool::Resource::Path("/outside/*".into()),
                )
                .await
        });
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(execution, async {
                started.notified().await;
                engine.set_permission_mode(session, "manual").await.unwrap();
                changed.notify_one();
                let ask = asks.recv().await.unwrap();
                assert_eq!(ask.action, Action::ExternalDirectory);
                ask.reply
                    .send(crate::tool::Decision::Reject { feedback: None })
                    .unwrap();
            })
        })
        .await
        .unwrap();
        assert!(result.unwrap().is_err());
    }

    struct AllowPermissionAsk;

    impl crate::tool::host_runtime::NativeHook for AllowPermissionAsk {
        fn id(&self) -> &str {
            "allow-before-rebind"
        }
        fn hook_points(&self) -> &[crate::tool::host_runtime::HookPoint] {
            &[crate::tool::host_runtime::HookPoint::PermissionAsk]
        }
        fn permission_ask<'a>(
            &'a self,
            _: Option<SessionId>,
            _: Action,
            _: &'a crate::tool::Resource,
        ) -> BoxFuture<
            'a,
            Result<Option<crate::tool::Decision>, crate::tool::host_runtime::HostError>,
        > {
            Box::pin(async move { Ok(Some(crate::tool::Decision::AllowOnce)) })
        }
    }

    #[tokio::test]
    async fn rebind_removes_permission_ask_hook_from_acquired_handle_and_running_plane() {
        let (base, mut asks) = PermissionPlane::new(PermissionRules::default());
        let base =
            base.with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap());
        let (engine, binding, session, agent, workspace) = permission_fixture(base).await;
        let hooks = Arc::new(HookChain::new(vec![
            crate::engine::hooks::HookEntry::scoped(
                Arc::new(AllowPermissionAsk),
                &["test/hook/permission.ask".into()],
            ),
        ]));
        let old = engine
            .tool_call_permission(&binding, session, &agent, &[], &workspace, Some(&hooks))
            .await
            .unwrap();
        let (generation, plane) = old.view();
        let invocation = Invocation::command("bash", "pwd");
        let authorized = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            plane.authorize(&invocation),
        )
        .await
        .unwrap()
        .unwrap();
        let running = old.follow_approval(authorized, generation);
        let runtime = engine.runtime_registry();
        runtime
            .publish_catalog(Arc::new(
                crate::engine::AgentCatalog::new(Arc::new(
                    crate::bundle::BundleCatalog::from_prepared(&[]).unwrap(),
                ))
                .unwrap(),
            ))
            .unwrap();
        let fresh = runtime.bind_turn(binding.workdir()).unwrap();
        assert_ne!(fresh.generation(), binding.generation());
        engine
            .tool_call_permission(&fresh, session, &agent, &[], &workspace, None)
            .await
            .unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let post_rebind = old.plane();
            let (fresh_result, late_result, ()) = tokio::join!(
                post_rebind.authorize(&invocation),
                running.assert(
                    Action::ExternalDirectory,
                    crate::tool::Resource::Path("/outside/*".into())
                ),
                async {
                    let mut actions = Vec::new();
                    for _ in 0..2 {
                        let ask = asks.recv().await.unwrap();
                        actions.push(ask.action);
                        ask.reply
                            .send(crate::tool::Decision::Reject { feedback: None })
                            .unwrap();
                    }
                    assert!(
                        actions.contains(&Action::Bash)
                            && actions.contains(&Action::ExternalDirectory)
                    );
                }
            );
            (fresh_result, late_result)
        })
        .await
        .unwrap();
        assert!(result.0.is_err());
        assert!(result.1.is_err());
    }

    #[tokio::test]
    async fn inherited_grants_stop_covering_a_child_after_project_roots_shrink() {
        inherited_grants_follow_project_roots(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inherited_grants_follow_symlinked_project_roots() {
        inherited_grants_follow_project_roots(true).await;
    }

    async fn inherited_grants_follow_project_roots(symlinked: bool) {
        use crate::tool::permission_batch::{ApprovalScope, BatchInvocation, ScopedGrant};

        let base_dir = std::env::temp_dir().join(SessionId::new().to_string());
        let kept = base_dir.join("kept");
        let removed = base_dir.join("removed");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::create_dir_all(&removed).unwrap();

        let (base, _) = PermissionPlane::new(PermissionRules::default());
        let base =
            base.with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap());
        let (engine, _, _, agent, _) = permission_fixture(base).await;
        let workdirs =
            [kept.clone(), removed.clone()].map(|root| root.to_str().unwrap().to_owned());
        let mut registered_roots = workdirs.clone();
        #[cfg(unix)]
        if symlinked {
            let link = base_dir.join("linked");
            std::os::unix::fs::symlink(&removed, &link).unwrap();
            registered_roots[1] = link.to_str().unwrap().to_owned();
        }
        #[cfg(not(unix))]
        let _ = symlinked;
        let project = engine
            .store
            .create_project("test", &registered_roots)
            .await
            .unwrap();
        let create = |parent, workdir: String| {
            engine.create(crate::engine::CreateSession {
                parent,
                project: Some(project.id),
                kind: SessionKind::Project,
                agent: agent.clone(),
                model: ModelRef::new("fake"),
                workdir,
            })
        };
        let root = create(None, workdirs[0].clone()).await.unwrap();
        let child = create(Some(root), workdirs[1].clone()).await.unwrap();
        let runtime = engine.runtime_registry();
        let root_binding = runtime.bind_turn(&kept).unwrap();
        let child_binding = runtime.bind_turn(&removed).unwrap();
        let scope = GrantScope::Project(project.id.to_string());
        let root_workspace = SessionWorkspace {
            roots: vec![kept.clone(), removed.clone()],
            grant_scope: scope.clone(),
        };
        let child_workspace = SessionWorkspace {
            roots: vec![removed.clone()],
            grant_scope: scope,
        };
        engine
            .tool_call_permission(&root_binding, root, &agent, &[], &root_workspace, None)
            .await
            .unwrap();
        let handle = engine
            .tool_call_permission(&child_binding, child, &agent, &[], &child_workspace, None)
            .await
            .unwrap();
        let (_, _, snapshot) = handle.step_view();
        let snapshot = snapshot.unwrap();
        let invocation = Invocation::command("bash", "git status");
        let call = ToolCallId::new();
        let mut batch = snapshot.batch_decide(snapshot.resolve_step(
            &[BatchInvocation {
                call,
                invocation: &invocation,
                tool: "bash",
                permission: crate::tool::ToolPermission::Command,
                own_call: false,
                input: None,
            }],
            &removed,
        ));
        let key = batch.groups.pop().unwrap().key;
        let approval = batch.needs_approval.pop().unwrap().approval;
        let id = engine
            .issue_scoped_grant(
                root,
                ScopedGrant::new(key, ApprovalScope::Session, Some(1), 0),
                None,
            )
            .await
            .unwrap()
            .unwrap();

        let selected = |roots: Option<LiveParentRoots>| {
            let mut decision = approval.clone();
            handle.apply_grants(call, &mut decision, roots.as_ref());
            decision.grants().collect::<Vec<_>>()
        };
        let before = handle.live_parent_roots().await;
        assert_eq!(selected(before.clone()), [id]);

        if symlinked {
            assert_eq!(
                handle
                    .dispatch_granted(
                        &engine,
                        None,
                        handle.generation(),
                        &[id],
                        before.as_ref(),
                        async { true }
                    )
                    .await
                    .unwrap(),
                Some(true),
            );
            std::fs::remove_dir_all(base_dir).unwrap();
            return;
        }

        engine
            .store
            .update_project(project.id, None, Some(&workdirs[..1]))
            .await
            .unwrap();
        assert_eq!(
            handle
                .dispatch_granted(
                    &engine,
                    None,
                    handle.generation(),
                    &[id],
                    before.as_ref(),
                    async { true }
                )
                .await
                .unwrap(),
            None,
            "a launch admitted under the removed roots was fenced",
        );
        let after = handle.live_parent_roots().await;
        assert_ne!(
            before, after,
            "dispatch must invalidate the previous authorization"
        );
        assert!(selected(after).is_empty());
        assert!(
            engine.revoke_scoped_grant(root, id).await.unwrap(),
            "the rejected start did not charge the grant"
        );
        std::fs::remove_dir_all(base_dir).unwrap();
    }

    fn test_grant(
        handle: &ToolPermission,
        workdir: &Path,
        scope: crate::tool::permission_batch::ApprovalScope,
    ) -> ScopedGrant {
        use crate::tool::permission_batch::BatchInvocation;
        let snapshot = handle.step_view().2.unwrap();
        let invocation = Invocation::command("bash", "git status");
        let mut batch = snapshot.batch_decide(snapshot.resolve_step(
            &[BatchInvocation {
                call: ToolCallId::new(),
                invocation: &invocation,
                tool: "bash",
                permission: crate::tool::ToolPermission::Command,
                own_call: false,
                input: None,
            }],
            workdir,
        ));
        ScopedGrant::new(batch.groups.pop().unwrap().key, scope, Some(1), 0)
    }

    #[tokio::test]
    async fn last_use_rechecks_generation_after_the_durable_budget_write() {
        use crate::tool::permission_batch::ApprovalScope;
        let base = PermissionPlane::new(PermissionRules::default())
            .0
            .with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap());
        let (engine, binding, session, agent, workspace) = permission_fixture(base.clone()).await;
        let handle = engine
            .tool_call_permission(&binding, session, &agent, &[], &workspace, None)
            .await
            .unwrap();
        let grant = test_grant(&handle, binding.workdir(), ApprovalScope::Session);
        let id = engine
            .issue_scoped_grant(session, grant, None)
            .await
            .unwrap()
            .unwrap();
        let write = engine.store.begin_transaction().await.unwrap();
        let generation = handle.generation();
        let ids = [id];
        let mut dispatch =
            Box::pin(
                handle.dispatch_granted(&engine, None, generation, &ids, None, async {
                    panic!("stale last-use grant launched a tool");
                }),
            );
        assert!(futures::poll!(&mut dispatch).is_pending());
        base.replace_policy(
            PermissionPolicy::compile(PermissionRuleSpec {
                deny: vec!["Bash(git *)".into()],
                ..PermissionRuleSpec::default()
            })
            .unwrap(),
        );
        assert_ne!(handle.generation(), generation);
        write.commit().await.unwrap();
        assert_eq!(dispatch.await.unwrap(), None::<()>);
        assert!(
            engine
                .store
                .replay(session)
                .await
                .unwrap()
                .iter()
                .any(|entry| matches!(
                    entry.event,
                    Event::PermissionGrantRevoked {
                        reason:
                            hya_native_v3_wire::domain::permission::PermissionRevocation::Exhausted,
                        ..
                    }
                ))
        );
    }

    #[tokio::test]
    async fn turn_grant_waiting_on_terminalization_cannot_be_issued_after_finish() {
        use crate::tool::permission_batch::ApprovalScope;
        use hya_native_v3_wire::domain::{FinishReason, MessageId, Role};
        let base = PermissionPlane::new(PermissionRules::default())
            .0
            .with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap());
        let (engine, binding, session, agent, workspace) = permission_fixture(base).await;
        let handle = engine
            .tool_call_permission(&binding, session, &agent, &[], &workspace, None)
            .await
            .unwrap();
        let grant = test_grant(&handle, binding.workdir(), ApprovalScope::Turn);
        let lease = engine.try_begin_turn(session).unwrap();
        let message = MessageId::new();
        lease.set_message(message, false);
        engine
            .store
            .append_events(
                session,
                vec![Event::MessageStarted {
                    session,
                    message,
                    role: Role::Assistant,
                    agent: None,
                    model: None,
                }],
            )
            .await
            .unwrap();
        let finish_guard = engine.turn_gate.message_guard(session).await.unwrap();
        let mut issue = Box::pin(engine.issue_scoped_grant(session, grant, None));
        assert!(futures::poll!(&mut issue).is_pending());
        engine
            .store
            .append_events(
                session,
                vec![Event::MessageFinished {
                    session,
                    message,
                    role: Role::Assistant,
                    finish: FinishReason::Stop,
                    tokens: None,
                    cause: None,
                }],
            )
            .await
            .unwrap();
        drop(finish_guard);
        assert_eq!(issue.await.unwrap(), None);
        assert!(
            engine
                .store
                .read_projection(session)
                .await
                .unwrap()
                .session
                .active_grants
                .is_empty()
        );
    }

    async fn permission_fixture(
        base: PermissionPlane,
    ) -> (
        SessionEngine,
        TurnBinding,
        SessionId,
        AgentName,
        SessionWorkspace,
    ) {
        let runtime = crate::engine::test_support::runtime(ToolRegistry::default());
        let engine = SessionEngine::new(
            crate::store::SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new()),
            runtime.clone(),
            base,
            EventBus::default(),
        );
        let workdir = std::env::current_dir().unwrap();
        let agent = AgentName::new("hya-main");
        let session = engine
            .create(CreateSession {
                parent: None,
                agent: agent.clone(),
                model: ModelRef::new("fake"),
                workdir: workdir.to_string_lossy().into_owned(),
                project: None,
                kind: SessionKind::Project,
            })
            .await
            .unwrap();
        let binding = runtime.bind_turn(&workdir).unwrap();
        let workspace = SessionWorkspace {
            roots: vec![workdir],
            grant_scope: GrantScope::Session(session),
        };
        (engine, binding, session, agent, workspace)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn watched_cache_rechecks_a_path_replaced_by_a_symlink() {
        let dir = std::env::temp_dir().join(format!("hya-policy-watch-{}", SessionId::new()));
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        let dir = dir.canonicalize().unwrap();
        let workdir = dir.join("repo");
        let path = workdir.join("cached");
        let target = dir.join("outside");
        std::fs::write(&path, "").unwrap();
        std::fs::write(&target, "").unwrap();
        let store = crate::store::SessionStore::connect_memory().await.unwrap();
        let engine = SessionEngine::new(
            store.clone(),
            Arc::new(ProviderRouter::new()),
            crate::engine::test_support::runtime(ToolRegistry::default()),
            PermissionPlane::new(PermissionRules::default()).0,
            EventBus::default(),
        );
        let session = engine
            .create(CreateSession {
                parent: None,
                agent: AgentName::new("hya-main"),
                model: ModelRef::new("fake"),
                workdir: workdir.to_string_lossy().into_owned(),
                project: None,
                kind: SessionKind::Project,
            })
            .await
            .unwrap();
        let emit = super::super::stream_round::TurnEmit::new(&engine, None, session);
        let watches = &engine.workspace_watches;
        assert!(
            watches
                .reconcile(&store, &emit, session, Default::default())
                .await
                .unwrap()
                .is_some()
        );
        let mut cache = CanonicalPathCache::default();
        assert_eq!(cache.resolve(&path, watches).as_ref(), Ok(&path));
        assert!(cache.watched.contains_key(path.as_os_str()));
        assert_eq!(cache.resolve(&path, watches).as_ref(), Ok(&path));
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(cache.resolve(&path, watches), Ok(target));
        assert!(!cache.watched.contains_key(path.as_os_str()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
