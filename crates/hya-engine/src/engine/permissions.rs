use std::sync::Arc;

use hya_proto::{AgentName, Event, SessionId};
use hya_tool::PermissionPlane;

use super::SessionEngine;
use crate::{CoreError, TurnBinding};

impl SessionEngine {
    /// The mode inherited from the process-wide permission plane.
    #[must_use]
    pub fn default_permission_mode(&self) -> crate::permission_mode::SessionPermissionMode {
        crate::permission_mode::SessionPermissionMode::process_default(
            self.permission.invocation_model(),
        )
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
            Some(self.session_scope_binding(session).await?)
        } else {
            None
        };
        let plane = binding
            .or(refreshed.as_ref())
            .and_then(TurnBinding::scoped_permission)
            .unwrap_or(&self.permission);
        Ok(
            crate::permission_mode::SessionPermissionMode::process_default(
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
        action: hya_tool::Action,
        resource: &hya_tool::Resource,
        tool: Option<&str>,
    ) -> Result<Option<hya_tool::Decision>, CoreError> {
        use hya_tool::{Action, Decision, Invocation, Mode, PermissionModel, Resource};
        let (_, recorded) = self.recorded_permission_mode(session).await?;
        if !matches!(
            recorded.as_deref(),
            Some("yolo" | "bypass" | "accept_edits" | "dont_ask")
        ) {
            return Ok(None);
        }
        let binding = self.session_scope_binding(session).await?;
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
    pub async fn permission_modes(&self) -> Vec<crate::permission_mode::PublishedPermissionMode> {
        self.refresh_catalog_for_bundle_api().await;
        let mut modes = crate::permission_mode::builtin_permission_modes();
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
    ) -> Result<Vec<crate::permission_mode::PublishedPermissionMode>, CoreError> {
        let binding = self.session_scope_binding(session).await?;
        let mut modes = crate::permission_mode::builtin_permission_modes();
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
        let parsed = crate::permission_mode::SessionPermissionMode::parse(mode)
            .ok_or_else(|| CoreError::Invalid(format!("unknown permission mode: {mode:?}")))?;
        if let crate::permission_mode::SessionPermissionMode::Bundle { .. } = &parsed {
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
        let envelopes = self
            .store
            .append_interactive_event(
                root,
                Event::SessionPermissionModeSet {
                    session: root,
                    mode: parsed.as_wire(),
                },
            )
            .await?;
        self.emit_committed(envelopes).await;
        Ok(root)
    }

    /// Derive one tool call's permission plane for `session` from its tree's
    /// current mode (read now, so a switch applies to the next check).
    ///
    /// A recorded mode this binary cannot parse, or a bundle mode whose
    /// bundle no longer publishes it in `binding`, behaves as `manual`.
    pub(crate) async fn mode_permission_plane(
        &self,
        binding: &TurnBinding,
        session: SessionId,
        agent: Option<&AgentName>,
    ) -> Result<PermissionPlane, CoreError> {
        use crate::permission_mode::{ModeApprover, SessionPermissionMode, derive_plane};
        let (root, recorded) = self.recorded_permission_mode(session).await?;
        let scoped = binding.scoped_permission();
        let plane = scoped.unwrap_or(&self.permission);
        let plane = plane.with_permission_workdir(binding.workdir().to_path_buf());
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
                    )) as Arc<dyn hya_tool::PermissionInterceptor>
                })
            }
            SessionPermissionMode::Manual
            | SessionPermissionMode::Yolo
            | SessionPermissionMode::Policy(_) => None,
        };
        let plane = if (scoped.is_some()
            || plane.invocation_model() == Some(hya_tool::PermissionModel::Bypass))
            && mode == SessionPermissionMode::Yolo
        {
            plane.with_invocation_model(hya_tool::PermissionModel::Bypass)
        } else {
            derive_plane(&plane, &mode, approver)
        };
        Ok(plane)
    }
}
