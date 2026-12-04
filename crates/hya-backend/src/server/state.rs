//! Shared application state for the v2 HTTP and gRPC bindings.

use std::path::PathBuf;
use std::sync::Arc;

use crate::engine::{AgentSpec, SessionEngine};
use hya_tool::{AskRequest, QuestionRequest};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::server::agent_model_control::{AgentModelControl, EmptyAgentModelControl};
use crate::server::bundle_control::{BundleControl, EmptyBundleControl};
use crate::server::host::HostPolicy;
use crate::server::mcp_control::{EmptyMcpControl, McpControl};
use crate::server::provider_control::{EmptyProviderControl, ProviderControl};
use crate::server::relay_host::RelayHost;
use crate::server::session_list::{BusyUpdate, SessionListHub};
use crate::server::streams::StreamShutdown;
use crate::server::support;
use crate::server::{pending, runs};

#[cfg(test)]
mod restart_tests;

/// The public handle of one server: its state plus the owner of its
/// background services. Every router, gRPC binding, and [`crate::server::Server`]
/// built from one `AppState` (or a clone) shares its [`ServerState`], whose
/// background drivers start once, on first use. Dereferences to the state.
#[derive(Clone)]
pub struct AppState {
    pub(crate) handlers: Arc<ServerHandlers>,
    /// Taken by the first router or binding, which starts the drivers.
    drivers: Arc<std::sync::Mutex<Option<mpsc::UnboundedReceiver<BusyUpdate>>>>,
    state: ServerState,
}

impl std::ops::Deref for AppState {
    type Target = ServerState;

    fn deref(&self) -> &ServerState {
        &self.state
    }
}

/// Routers retain the owner. A running handler only retains its tracking and
/// cancellation handles, so it cannot keep its own owner alive.
#[derive(Default)]
pub(crate) struct ServerHandlers {
    stop: CancellationToken,
    tasks: TaskTracker,
}

impl ServerHandlers {
    pub(crate) fn spawn(&self, future: impl std::future::Future<Output = ()> + Send + 'static) {
        crate::server::runtime_tasks::spawn_cancellable(&self.tasks, &self.stop, future);
    }
}

impl Drop for ServerHandlers {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl AppState {
    /// Stop for a restart: refuse new server runs, drain engine turns, then
    /// wait for the server runs already reserved, all against one deadline. A
    /// reserved run that has not admitted its prompt yet admits nothing.
    pub async fn stop_for_restart(
        &self,
        deadline: std::time::Duration,
    ) -> Result<crate::engine::TurnDrainReport, crate::core::CoreError> {
        self.streams.close(crate::server::ShutdownReason::Restart);
        Ok(self.drain_server(deadline).await)
    }

    /// End live streams and fence server admission before draining composition.
    /// Interaction bridges remain available until [`Self::shutdown`] joins them.
    pub(crate) fn begin_shutdown(&self) {
        self.streams.close(crate::server::ShutdownReason::Stop);
        self.runs.begin_drain();
    }

    /// Drain turns and reserved runs before cancelling and joining server
    /// services. Embedders drain their composition/resident owner first.
    pub async fn shutdown(&self) {
        self.drain_server(crate::engine::DRAIN_DEADLINE).await;
    }

    async fn drain_server(&self, deadline: std::time::Duration) -> crate::engine::TurnDrainReport {
        let until = tokio::time::Instant::now() + deadline;
        self.begin_shutdown();
        let report = self
            .engine
            .drain_turns(hya_native_v3_wire::domain::FinishCause::Shutdown, deadline)
            .await;
        if !self.runs.wait_idle(until).await {
            tracing::warn!("server runs did not settle before the drain deadline");
        }
        crate::server::runtime_tasks::cancel_and_join(&self.handlers.stop, &self.handlers.tasks)
            .await;
        report
    }

    /// Pause a reserved run before its turn task spawns (nothing admitted
    /// yet), for lifecycle regression tests.
    #[cfg(test)]
    pub(crate) fn with_turn_spawn_barrier(
        mut self,
        session: hya_native_v3_wire::domain::SessionId,
        barrier: Arc<tokio::sync::Barrier>,
    ) -> Self {
        self.state.turn_spawn_barrier = Some((session, barrier));
        self
    }

    /// Create state with empty pending queues and no application controls.
    #[must_use]
    pub fn new(engine: Arc<SessionEngine>, agent: Arc<AgentSpec>) -> Self {
        let handlers = Arc::<ServerHandlers>::default();
        let (busy_updates, updates) = mpsc::unbounded_channel();
        let store = engine.store().clone();
        let state = ServerState {
            #[cfg(test)]
            admission_reply_hook: None,
            tasks: handlers.tasks.clone(),
            stop: handlers.stop.clone(),
            #[cfg(test)]
            stream_conversions: Arc::default(),
            frames: crate::server::v2::events::FrameHub::new(engine.bus().capacity()),
            runs: runs::RunRegistry::default(),
            interactive: Arc::new(tokio::sync::Semaphore::new(32)),
            #[cfg(test)]
            turn_spawn_barrier: None,
            permission_requests: pending::PermissionRequests::new(store),
            question_requests: pending::QuestionRequests::new(),
            global: support::global_state::GlobalState::new(),
            mcp_control: Arc::new(EmptyMcpControl),
            agent_model_control: Arc::new(EmptyAgentModelControl),
            permissions_control: None,
            provider_control: Arc::new(EmptyProviderControl),
            bundle_control: Arc::new(EmptyBundleControl),
            pty: support::pty_state::PtyState::new(),
            default_agent: None,
            catalog_updates: broadcast::channel(16).0,
            projects_updates: broadcast::channel(16).0,
            scratch_root: hya_store::user_cache_dir().map(|dir| dir.join("scratch")),
            streams: StreamShutdown::default(),
            pure_guidance: false,
            session_list: SessionListHub::default(),
            busy_updates,
            relay: RelayHost::default(),
            hosts: Arc::new(HostPolicy::loopback()),
            ephemeral_grace: crate::server::EphemeralGrace::default(),
            watchers: crate::server::ephemeral::SessionWatchers::default(),
            engine,
            agent,
        };
        Self {
            handlers,
            drivers: Arc::new(std::sync::Mutex::new(Some(updates))),
            state,
        }
    }

    /// The server state, with its background drivers started on first use.
    /// Configure the state (`with_*`) before building a router or binding.
    pub(crate) fn server_state(&self) -> ServerState {
        let updates = self
            .drivers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(updates) = updates {
            crate::server::spawn_background_drivers(&self.state, updates);
        }
        self.state.clone()
    }

    /// Number of resync frames emitted to SSE and gRPC clients after lag.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn gap_fill_requests(&self) -> u64 {
        self.frames.gap_fill_requests()
    }

    /// The Host names the router accepts besides loopback (`--allow-host`,
    /// a non-wildcard bind host; docs/protocol/README.md "Allowed Host
    /// names"). The default accepts only `localhost`, `127.0.0.1`, and
    /// `[::1]`.
    #[must_use]
    pub fn with_allowed_hosts(mut self, hosts: HostPolicy) -> Self {
        self.state.hosts = Arc::new(hosts);
        self
    }

    /// Install the relay host connector (ADR-0025) the `RelayControl` rpcs
    /// drive. The default is a disconnected connector with an ephemeral
    /// identity; the backend installs one with the database's identity
    /// file.
    #[must_use]
    pub fn with_relay_host(mut self, relay: RelayHost) -> Self {
        self.state.relay = relay;
        self
    }

    /// Directory under which temporary sessions get their scratch
    /// directory (`<root>/<session id>`, ADR-0024). Defaults to
    /// `$XDG_CACHE_HOME/hya/scratch` (fallback `$HOME/.cache/hya/scratch`);
    /// without either variable temporary sessions are `unavailable`.
    #[must_use]
    pub fn with_scratch_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.state.scratch_root = Some(root.into());
        self
    }

    /// How long the server waits before it drops an unused ephemeral
    /// session (tests shorten it).
    #[must_use]
    pub fn with_ephemeral_grace(mut self, grace: crate::server::EphemeralGrace) -> Self {
        self.state.ephemeral_grace = grace;
        self
    }

    /// `--pure`: skip optional project reference guidance.
    #[must_use]
    pub(crate) fn with_pure_guidance(mut self, pure: bool) -> Self {
        self.state.pure_guidance = pure;
        self
    }

    /// Set the agent selected by default when a workdir does not configure one.
    #[must_use]
    pub(crate) fn with_default_agent(mut self, agent: Option<String>) -> Self {
        self.state.default_agent = agent;
        self
    }

    /// Attach the permission-ask receiver and start the pending-request bridge.
    #[must_use]
    pub fn with_permission_requests(mut self, rx: mpsc::UnboundedReceiver<AskRequest>) -> Self {
        self.state.permission_requests = pending::PermissionRequests::spawn(
            rx,
            self.engine.store().clone(),
            Some(self.engine.clone()),
            &self.handlers,
        );
        self.permission_requests
            .set_permissions_control(self.permissions_control.is_some());
        self
    }

    /// Reload saved "allow always" grants from the store into the engine's
    /// process permission plane, so remembered approvals survive a restart.
    /// Call once at startup before serving; returns how many grants were
    /// restored.
    ///
    /// # Errors
    /// Returns the store error when the saved rows cannot be read.
    pub async fn restore_saved_permissions(&self) -> Result<usize, hya_store::StoreError> {
        self.permission_requests
            .restore_saved(
                self.engine.permission_plane(),
                self.permissions_control.is_some(),
            )
            .await
    }

    /// Attach the user-question receiver and start the pending-question bridge.
    #[must_use]
    pub fn with_question_requests(mut self, rx: mpsc::UnboundedReceiver<QuestionRequest>) -> Self {
        self.state.question_requests = pending::QuestionRequests::spawn(rx, &self.handlers);
        self
    }

    /// Install the app-owned MCP control handle for v2 MCP routes.
    #[must_use]
    pub fn with_mcp_control(mut self, control: Arc<dyn McpControl>) -> Self {
        self.state.mcp_control = control;
        self
    }

    /// Install the app-owned Agent model preference control for TUI routes.
    #[must_use]
    pub fn with_agent_model_control(mut self, control: Arc<dyn AgentModelControl>) -> Self {
        self.state.agent_model_control = control;
        self
    }

    /// Attach the app-owned user permissions store.
    #[must_use]
    pub fn with_permissions_control(
        mut self,
        control: Arc<dyn crate::server::PermissionsControl>,
    ) -> Self {
        self.state.permissions_control = Some(control);
        self.permission_requests.set_permissions_control(true);
        self
    }

    /// Install the app-owned provider control (keys, provider upsert, model
    /// refresh, config model overrides) for the provider routes.
    #[must_use]
    pub fn with_provider_control(mut self, control: Arc<dyn ProviderControl>) -> Self {
        self.state.provider_control = control;
        self
    }

    /// Install the app-owned bundle control (list, install, uninstall,
    /// enable, disable) for the bundle management routes.
    #[must_use]
    pub fn with_bundle_control(mut self, control: Arc<dyn BundleControl>) -> Self {
        self.state.bundle_control = control;
        self
    }

    /// Subscribe to provider-catalog refresh notifications.
    #[must_use]
    pub fn subscribe_catalog_updates(&self) -> broadcast::Receiver<Value> {
        self.catalog_updates.subscribe()
    }

    /// The live event streams' shutdown signal. Every clone of this state,
    /// and every router or gRPC binding built from it, shares it: call
    /// [`StreamShutdown::close`] when the server starts shutting down so open
    /// streams end instead of holding the graceful shutdown open.
    #[must_use]
    pub fn streams(&self) -> StreamShutdown {
        self.streams.clone()
    }
}

/// Everything the HTTP and gRPC handlers and the background drivers share.
#[derive(Clone)]
pub struct ServerState {
    #[cfg(test)]
    pub(crate) admission_reply_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(crate) tasks: TaskTracker,
    pub(crate) stop: CancellationToken,
    #[cfg(test)]
    pub(crate) stream_conversions: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) frames: crate::server::v2::events::FrameHub,
    /// Shared session engine for all routes.
    pub engine: Arc<SessionEngine>,
    /// Process-level agent base used by native turns.
    pub agent: Arc<AgentSpec>,
    pub(crate) runs: runs::RunRegistry,
    interactive: Arc<tokio::sync::Semaphore>,
    #[cfg(test)]
    pub(crate) turn_spawn_barrier: Option<(
        hya_native_v3_wire::domain::SessionId,
        Arc<tokio::sync::Barrier>,
    )>,
    pub(crate) permission_requests: pending::PermissionRequests,
    pub(crate) question_requests: pending::QuestionRequests,
    pub(crate) global: support::global_state::GlobalState,
    pub(crate) mcp_control: Arc<dyn McpControl>,
    pub(crate) agent_model_control: Arc<dyn AgentModelControl>,
    pub(crate) permissions_control: Option<Arc<dyn crate::server::PermissionsControl>>,
    pub(crate) provider_control: Arc<dyn ProviderControl>,
    pub(crate) bundle_control: Arc<dyn BundleControl>,
    pub(crate) pty: support::pty_state::PtyState,
    pub(crate) default_agent: Option<String>,
    pub(crate) catalog_updates: broadcast::Sender<Value>,
    pub(crate) projects_updates: broadcast::Sender<()>,
    pub(crate) scratch_root: Option<PathBuf>,
    pub(crate) streams: StreamShutdown,
    pub(crate) pure_guidance: bool,
    pub(crate) session_list: SessionListHub,
    pub(crate) busy_updates: mpsc::UnboundedSender<BusyUpdate>,
    pub(crate) relay: RelayHost,
    pub(crate) hosts: Arc<HostPolicy>,
    pub(crate) ephemeral_grace: crate::server::EphemeralGrace,
    pub(crate) watchers: crate::server::ephemeral::SessionWatchers,
}

impl ServerState {
    /// Reserved for interactive handlers shared by HTTP and gRPC.
    pub(crate) async fn interactive<T>(
        &self,
        operation: impl std::future::Future<Output = Result<T, crate::server::v2::V2Error>>,
    ) -> Result<T, crate::server::v2::V2Error> {
        let _permit = self.interactive.try_acquire().map_err(|_| {
            crate::server::v2::V2Error::unavailable("interactive request capacity exhausted")
        })?;
        self.engine.store().with_interactive_reads(operation).await
    }

    pub(crate) fn spawn_background(
        &self,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        crate::server::runtime_tasks::spawn_cancellable(&self.tasks, &self.stop, future);
    }

    /// Publish a provider-catalog change: every v2 event stream (global and
    /// session, SSE and gRPC) delivers it as a live `catalogUpdated` frame
    /// with an empty `projectId`.
    pub fn notify_catalog_updated(&self) {
        publish_catalog_updated(&self.catalog_updates, None);
    }

    /// Publish a Project-list change as a live `projectsUpdated` frame.
    pub(crate) fn notify_projects_updated(&self) {
        let _ = self.projects_updates.send(());
    }

    /// Start a parent-model run only when no bundle service run owns the
    /// Session.
    pub(crate) fn start_run(
        &self,
        session: hya_native_v3_wire::domain::SessionId,
    ) -> Option<runs::RunGuard> {
        self.reserve_run(session)
    }

    /// Reserve the Session's admission slot without a busy notice (the
    /// drop of an unused ephemeral session, `crate::server::ephemeral`).
    pub(crate) fn reserve_quiet(
        &self,
        session: hya_native_v3_wire::domain::SessionId,
    ) -> Option<runs::RunGuard> {
        if self.engine.has_active_service_work(session) {
            return None;
        }
        self.runs.start_quiet(session)
    }

    fn reserve_run(
        &self,
        session: hya_native_v3_wire::domain::SessionId,
    ) -> Option<runs::RunGuard> {
        if self.engine.has_active_service_work(session) {
            return None;
        }
        self.runs.start(session)
    }

    /// Return whether the Session has any active turn: a server run, an active
    /// native service run (such as a Workflow), or an engine turn the server
    /// did not start (a resident wake, a deferred quiescence-synthesis turn).
    pub(crate) fn is_busy(&self, session: hya_native_v3_wire::domain::SessionId) -> bool {
        self.runs.is_busy(session)
            || self.engine.has_active_service_work(session)
            || self.engine.turn_active(session)
    }

    /// Public deletion owns the writer -> resident -> store ordering for both
    /// transports. Admission remains fenced until the rows have gone.
    pub(crate) async fn delete_session(
        &self,
        session: hya_native_v3_wire::domain::SessionId,
    ) -> Result<bool, crate::server::ApiError> {
        self.engine.ensure_session_delete_allowed(session).await?;
        let mut sessions = vec![session];
        let mut visited = std::collections::HashSet::from([session]);
        let mut next = 0;
        while let Some(&parent) = sessions.get(next) {
            sessions.extend(
                self.engine
                    .store()
                    .list_child_sessions(parent)
                    .await?
                    .into_iter()
                    .filter(|&child| visited.insert(child)),
            );
            next += 1;
        }
        let deleting = self
            .runs
            .begin_delete(sessions.clone())
            .ok_or_else(crate::server::ApiError::session_busy)?;
        let settle = async {
            for session in &sessions {
                self.cancel_run(*session).await;
            }
            self.runs.wait_sessions_idle(&sessions).await;
            // A reserved native-service request (such as a Workflow) may have
            // handed off its background run after the first cancellation, but
            // before releasing its slot.
            for session in &sessions {
                let _ = self.engine.cancel_service_work(*session).await;
            }
            for session in &sessions {
                self.engine.wait_service_work_idle(*session).await?;
            }
            for session in &sessions {
                self.engine.stop_user_turn(*session).await;
                if !self
                    .engine
                    .wait_turn_idle(*session, crate::engine::DRAIN_DEADLINE)
                    .await
                {
                    return Err(crate::server::ApiError::unavailable(
                        "session deletion timed out waiting for turn writers; no sessions were deleted",
                    ));
                }
            }
            Ok(())
        };
        tokio::time::timeout(crate::engine::DRAIN_DEADLINE, settle).await.map_err(|_| {
            crate::server::ApiError::unavailable("session deletion timed out waiting for active writers; no sessions were deleted")
        })??;
        let deleted = self.engine.delete_session(session).await?;
        if deleted {
            deleting.deleted();
            self.frames.forget_sessions(&sessions);
        }
        Ok(deleted)
    }

    /// Cancel every execution surface for a Session: the engine turn first
    /// (recording `cause: user_cancel` on its closing `MessageFinished`) along
    /// with every subagent's below it, which stay stopped until the user acts
    /// on them again, then the parent-model run and the bundle service run.
    pub(crate) async fn cancel_run(&self, session: hya_native_v3_wire::domain::SessionId) -> bool {
        let turn = self.engine.stop_user_turn(session).await;
        let model = self.runs.cancel(session);
        let service = self.engine.cancel_service_work(session).await;
        turn || model || service
    }
}

/// A `catalog.updated` notice; `project` names the Project whose catalog
/// tier changed (`properties.projectId`), `None` a global change.
pub(crate) fn publish_catalog_updated(
    sender: &broadcast::Sender<Value>,
    project: Option<hya_native_v3_wire::domain::ProjectId>,
) {
    let properties = match project {
        Some(project) => serde_json::json!({ "projectId": project.to_string() }),
        None => serde_json::json!({}),
    };
    let notice = serde_json::json!({
        "id": format!(
            "catalog-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or(0)
        ),
        "type": "catalog.updated",
        "properties": properties
    });
    let _ = sender.send(notice);
}
