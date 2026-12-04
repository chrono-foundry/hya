use std::path::PathBuf;

use hya_native_v3_wire::domain::{
    AgentName, Event, MessageId, ModelRef, PartId, ProjectId, Projection, SessionId, SessionKind,
};

use super::{AgentSpec, SessionEngine};
use crate::core::error::CoreError;

impl SessionEngine {
    /// Record an agent switch event for the session.
    pub(crate) async fn switch_agent(
        &self,
        session: SessionId,
        agent: AgentName,
    ) -> Result<(), CoreError> {
        self.ensure_external_turn_allowed(session).await?;
        self.emit(session, Event::AgentSwitched { session, agent })
            .await
    }

    /// Record a model switch event for the session.
    pub async fn switch_model(&self, session: SessionId, model: ModelRef) -> Result<(), CoreError> {
        self.ensure_external_turn_allowed(session).await?;
        self.emit(session, Event::ModelSwitched { session, model })
            .await
    }

    /// Set the session title.
    pub async fn set_title(&self, session: SessionId, title: String) -> Result<(), CoreError> {
        self.emit(session, Event::SessionTitled { session, title })
            .await
    }

    /// Discard `session`'s recorded initial context (`/reload-context`):
    /// appends `InitialContextInvalidated`, so its next full-mode turn renders
    /// the environment, `AGENTS.md` files, and directory skill index from
    /// the files as they are then. Every round of a turn reads the recorded
    /// text, so this is refused while one runs. Returns `false` without
    /// appending when nothing is recorded yet (the first turn reads the
    /// files anyway).
    ///
    /// # Errors
    /// `CoreError::Invalid("session not found")` for an unknown session,
    /// `CoreError::Invalid("session busy")` while a turn of it runs, plus
    /// store failures.
    pub(crate) async fn refresh_initial_context(
        &self,
        session: SessionId,
    ) -> Result<bool, CoreError> {
        let projection = self.read_projection_shared(session).await?;
        if projection.session.id.is_none() {
            return Err(CoreError::Invalid("session not found".to_owned()));
        }
        if self.turn_active(session) {
            return Err(CoreError::Invalid("session busy".to_owned()));
        }
        if projection.session.initial_context.is_none() {
            return Ok(false);
        }
        self.emit(session, Event::InitialContextInvalidated { session })
            .await?;
        Ok(true)
    }

    /// Set arbitrary session metadata key/value.
    pub(crate) async fn set_metadata(
        &self,
        session: SessionId,
        metadata: serde_json::Value,
    ) -> Result<(), CoreError> {
        self.emit(session, Event::SessionMetadataSet { session, metadata })
            .await
    }

    /// Release idle workspace reader state during daemon maintenance.
    pub(crate) async fn sweep_idle_workspace_readers(&self) {
        self.workspace_watches.sweep_idle_readers().await;
    }

    /// Archive a root session: hide it from default session lists.
    ///
    /// Appends `SessionArchived` stamped with the current time and returns
    /// `true`, or returns `false` without appending when the session is
    /// already archived (the first stamp is kept). A running turn is not
    /// cancelled; it finishes on the archived session. Archiving is the
    /// session-close signal, so it notifies the `session.end` hook
    /// best-effort.
    ///
    /// # Errors
    /// `CoreError::Invalid` for an unknown session (`"session not found"`) or
    /// a subagent child session, plus store failures.
    pub async fn archive_session(&self, session: SessionId) -> Result<bool, CoreError> {
        if !self.set_session_archived(session, true).await? {
            return Ok(false);
        }
        self.workspace_watches.remove_sessions(&[session]).await;
        self.session_permissions.grants.remove(&[session]);
        self.fenced_sidecars.close_session(session).await;
        if self.turn_active(session) {
            // The running turn still reads the session's captured bundle
            // hooks and channel policy: fire `session.end` without the
            // teardown that drops them.
            self.notify_session_end_keeping_state(session).await;
        } else {
            self.notify_session_lifecycle(session, false).await;
        }
        Ok(true)
    }

    /// Unarchive a session; returns whether `SessionUnarchived` was
    /// appended (`false` when it was not archived, including every subagent
    /// child). Notifies the `session.start` hook best-effort when it was.
    ///
    /// # Errors
    /// `CoreError::Invalid("session not found")` for an unknown session, plus
    /// store failures.
    pub(crate) async fn unarchive_session(&self, session: SessionId) -> Result<bool, CoreError> {
        let changed = self.set_session_archived(session, false).await?;
        if changed {
            self.notify_session_lifecycle(session, true).await;
        }
        Ok(changed)
    }

    /// Mark a root session ephemeral (`true`: the server deletes it once
    /// it is still unused and no client watches it) or keep it (`false`).
    /// Appends `SessionEphemeralSet` only when the mark changes; returns
    /// whether it did. Marking a subagent child, or a session that is already
    /// used (a message, a title, archived), ephemeral is a no-op: only unused
    /// root sessions are ephemeral.
    ///
    /// # Errors
    /// `CoreError::Invalid("session not found")` for an unknown session, plus
    /// store failures.
    pub async fn set_session_ephemeral(
        &self,
        session: SessionId,
        ephemeral: bool,
    ) -> Result<bool, CoreError> {
        let projection = self.read_projection_shared(session).await?;
        if projection.session.id.is_none() {
            return Err(CoreError::Invalid("session not found".to_owned()));
        }
        let used = !projection.session.messages.is_empty()
            || projection.session.revert.is_some()
            || projection.session.title.is_some()
            || projection.session.archived.is_some();
        if projection.session.ephemeral == ephemeral
            || (ephemeral && (used || projection.session.parent.is_some()))
        {
            return Ok(false);
        }
        self.emit(session, Event::SessionEphemeralSet { session, ephemeral })
            .await?;
        Ok(true)
    }

    async fn set_session_archived(
        &self,
        session: SessionId,
        archived: bool,
    ) -> Result<bool, CoreError> {
        let projection = self.read_projection_shared(session).await?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            });
        let event = hya_native_v3_wire::domain::session_archive_event(&projection, archived, now)
            .map_err(|error| CoreError::Invalid(error.to_string()))?;
        match event {
            Some(event) => {
                self.emit(session, event).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Delete a part within a message.
    pub(crate) async fn delete_part(
        &self,
        session: SessionId,
        message: MessageId,
        part: PartId,
    ) -> Result<(), CoreError> {
        self.emit(
            session,
            Event::PartDeleted {
                session,
                message,
                part,
            },
        )
        .await
    }
}

/// Parameters for creating a new session event log.
pub struct CreateSession {
    /// Parent session for subagents; `None` for a root/interactive session.
    pub parent: Option<SessionId>,
    /// Agent name recorded on `SessionCreated`.
    pub agent: AgentName,
    /// Initial model for the session.
    pub model: ModelRef,
    /// Working directory string stored on the session.
    pub workdir: String,
    /// Project the root session belongs to (ADR-0024). Ignored for a
    /// subagent session, which always carries its parent's Project.
    pub project: Option<ProjectId>,
    /// Kind of the root session (ADR-0024). Ignored for a subagent session,
    /// which always carries its parent's kind. A temporary session never
    /// belongs to a Project.
    pub kind: SessionKind,
}

impl SessionEngine {
    /// Walk the `SessionCreated{parent}` chain to the top ancestor, returning the
    /// root session and this session's depth (0 = no parent / interactive lead,
    /// 1 = a direct subagent, and so on). Depth is derived from the replayed
    /// projection so there is no separate stored value that can drift. Bounded by a
    /// generous iteration cap as a cycle/runaway guard.
    pub(crate) async fn session_lineage(
        &self,
        session: SessionId,
    ) -> Result<(SessionId, u32), CoreError> {
        let mut current = session;
        let mut depth = 0u32;
        for _ in 0..1024 {
            let parent = self
                .store
                .with_projection(current, |projection| projection.session.parent)
                .await?;
            match parent {
                Some(parent) => {
                    current = parent;
                    depth = depth.saturating_add(1);
                }
                None => break,
            }
        }
        Ok((current, depth))
    }

    /// Project and kind recorded on a new session's `SessionCreated`
    /// (ADR-0024): a subagent session carries its parent's, whatever the
    /// spec says; a root session records the spec's own. A temporary root
    /// session naming a Project is refused.
    async fn session_project(
        &self,
        spec: &CreateSession,
    ) -> Result<(Option<ProjectId>, SessionKind), CoreError> {
        let Some(parent) = spec.parent else {
            if spec.kind == SessionKind::Temporary && spec.project.is_some() {
                return Err(CoreError::Invalid(
                    "a temporary session cannot belong to a project".to_string(),
                ));
            }
            return Ok((spec.project, spec.kind));
        };
        Ok(self
            .store
            .with_projection(parent, |projection| {
                (projection.session.project, projection.session.kind)
            })
            .await?)
    }

    /// Create a new session id and append `SessionCreated`.
    ///
    /// # Errors
    /// Returns store/append failures.
    pub async fn create(&self, spec: CreateSession) -> Result<SessionId, CoreError> {
        self.create_with_id(None, spec).await
    }

    /// Create or re-open a session with an optional fixed id (idempotent if log non-empty).
    ///
    /// # Errors
    /// Returns store/append failures.
    pub(crate) async fn create_with_id(
        &self,
        id: Option<SessionId>,
        spec: CreateSession,
    ) -> Result<SessionId, CoreError> {
        self.create_with_options(id, spec, None, false).await
    }

    /// Create a session, recording optional root-session state in the creation batch.
    ///
    /// # Errors
    /// Returns store, scope validation, or append failures.
    pub(crate) async fn create_with_options(
        &self,
        id: Option<SessionId>,
        spec: CreateSession,
        initial_metadata: Option<serde_json::Value>,
        ephemeral: bool,
    ) -> Result<SessionId, CoreError> {
        let id = id.unwrap_or_default();
        if !self.replay(id).await?.is_empty() {
            return Ok(id);
        }
        let is_root = spec.parent.is_none();
        let stable_agent_id = spec.agent.as_str().to_string();
        let workdir = PathBuf::from(&spec.workdir);
        let (project, kind) = self.session_project(&spec).await?;
        if self
            .catalog_refresh
            .as_ref()
            .is_some_and(|refresh| refresh.enforces_project_trust())
        {
            let roots = match project {
                Some(project) => self
                    .store
                    .get_project(project)
                    .await?
                    .map(|project| {
                        project
                            .roots
                            .into_iter()
                            .map(PathBuf::from)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            self.validate_scope_trust(&workdir, &roots)?;
        }
        let mut initial_events = vec![Event::SessionCreated {
            session: id,
            parent: spec.parent,
            agent: spec.agent,
            model: spec.model,
            workdir: spec.workdir,
            project,
            kind,
        }];
        if is_root {
            if let Some(metadata) = initial_metadata {
                initial_events.push(Event::SessionMetadataSet {
                    session: id,
                    metadata,
                });
            }
            if ephemeral {
                initial_events.push(Event::SessionEphemeralSet {
                    session: id,
                    ephemeral: true,
                });
            }
        }
        self.emit_batch_for_actor(None, id, initial_events).await?;
        let root = match spec.parent {
            Some(parent) => self.bundle_root(parent).await?,
            None => id,
        };
        self.turn_gate.bundle_sessions.register(id, root);
        if is_root {
            match self.bind_session_runtime(id, &workdir).await {
                Ok(binding) => {
                    self.turn_gate.bundle_sessions.select(
                        id,
                        false,
                        self.bundle_session_idle,
                        || binding.bundle_selection(true),
                    );
                    self.capture_session_bundle_hooks(id, &binding, &stable_agent_id)
                        .await;
                }
                Err(error) => {
                    tracing::warn!(session = %id, %error, "session.start bundle hook binding failed");
                }
            }
        }
        self.idle_hooks(id).session_start(id).await;
        Ok(id)
    }

    /// Let the `session.close.before` hooks refuse deleting a child session
    /// before any of its work is cancelled; [`Self::delete_session`] runs
    /// them for every session it deletes.
    ///
    /// # Errors
    /// [`CoreError::Invalid`] with the refusing hook's reason; store failures.
    pub(crate) async fn ensure_session_delete_allowed(
        &self,
        session: SessionId,
    ) -> Result<(), CoreError> {
        let (_, depth) = self.session_lineage(session).await?;
        if depth == 0 {
            return Ok(());
        }
        self.before_session_close(session).await
    }

    /// Run the `session.close.before` hooks for deleting `session`'s tree.
    ///
    /// # Errors
    /// [`CoreError::Invalid`] with the refusing hook's reason.
    async fn before_session_close(&self, session: SessionId) -> Result<(), CoreError> {
        let Some(hooks) = self.session_hook_dispatcher(session) else {
            return Ok(());
        };
        hooks
            .session_close(crate::engine::hooks::NativeSessionCloseInput { session })
            .await
            .map_err(|error| CoreError::Invalid(error.to_string()))
    }

    /// Delete a session log from the store and sweep transient/staged state for
    /// the deleted session tree.
    ///
    /// # Errors
    /// Returns store failures.
    pub async fn delete_session(&self, session: SessionId) -> Result<bool, CoreError> {
        self.before_session_close(session).await?;
        let (deleted, removed_sessions) = self.store.delete_session_tree(session).await?;
        for &removed in &removed_sessions {
            self.fenced_sidecars.close_session(removed).await;
        }
        self.forget_deleted_session_scopes(&removed_sessions);
        self.workspace_watches
            .remove_sessions(&removed_sessions)
            .await;
        self.session_permissions.remove(&removed_sessions);
        super::host_runtime::sweep_transient(&self.transient_state, &removed_sessions);
        super::host_runtime::sweep_staged(&self.staged_events, &removed_sessions);
        self.tool_completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|session, _| !removed_sessions.contains(session));
        if deleted {
            self.notify_session_lifecycle(session, false).await;
        }
        Ok(deleted)
    }
}

pub(crate) fn projection_workdir(projection: &Projection) -> Option<PathBuf> {
    projection.session.workdir.as_ref().map(PathBuf::from)
}

/// The session's recorded workdir.
///
/// Every `SessionCreated` carries a workdir, so a projection of an existing
/// session always has one. `agent.workdir` is reached only for a projection
/// with no session at all (callers reject those first); it is the turn's
/// AgentSpec, never a process working directory (ADR-0024).
pub(crate) fn session_workdir(agent: &AgentSpec, projection: &Projection) -> PathBuf {
    projection
        .session
        .workdir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| agent.workdir.clone())
}
