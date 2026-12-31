//! Read the generation pinned to a session tree or the currently published generation,
//! and move a session whose model only the published one can serve.
use super::SessionEngine;
use crate::core_kernel::{CoreError, kernel::effort_fallback::split_effort};
use crate::engine::generation::{
    GenerationId, RuntimeGeneration, SessionGenerationInfo, publish_generation,
};
use hya_domain::domain::{AgentName, ModelRef, Projection, SessionId};
use std::{sync::Arc, time::Duration};

use super::bundle_sessions::BundleSessions;
use crate::provider::ModelRouting;

pub(super) fn pinned(
    sessions: &BundleSessions,
    session: SessionId,
) -> Option<Arc<RuntimeGeneration>> {
    let root = sessions.known_root(session).unwrap_or(session);
    sessions.pinned_generation(root)
}
impl SessionEngine {
    /// Wait-free lookup of the [`ModelRouting`] belonging to `session`'s
    /// pinned generation (or the latest published generation when `None` or unpinned).
    #[must_use]
    pub fn provider_router_for_session(&self, session: Option<SessionId>) -> Arc<dyn ModelRouting> {
        Arc::clone(self.generation_for_session(session).provider_router())
    }
    pub fn bundle_session_idle_secs(&self) -> u64 {
        self.current_generation().bundle_session_idle().as_secs()
    }

    pub fn with_bundle_session_idle(self, idle: Duration) -> Self {
        publish_generation!(self.generation, bundle_session_idle: Some(&idle));
        self
    }
}

impl SessionEngine {
    /// Wait-free read of the current published runtime generation ID.
    #[must_use]
    pub fn current_generation_id(&self) -> GenerationId {
        self.generation.load().id
    }
    /// Wait-free snapshot of the current published [`RuntimeGeneration`].
    #[must_use]
    pub fn current_generation(&self) -> Arc<RuntimeGeneration> {
        self.generation.load_full()
    }
    /// Return generation isolation metadata for `session` (resolving child
    /// sessions to their root tree).
    #[must_use]
    pub fn session_generation_info(&self, session: SessionId) -> SessionGenerationInfo {
        let latest_generation = self.current_generation_id();
        match self.turn_gate.bundle_sessions.generation_state(session) {
            Some((runtime_generation, reload_pending)) => SessionGenerationInfo {
                runtime_generation,
                latest_generation,
                reload_pending,
            },
            None => SessionGenerationInfo {
                runtime_generation: latest_generation,
                latest_generation,
                reload_pending: false,
            },
        }
    }
    /// Return the [`RuntimeGeneration`] pinned to `session`'s root tree, if pinned.
    #[must_use]
    pub fn pinned_generation(&self, session: SessionId) -> Option<Arc<RuntimeGeneration>> {
        pinned(&self.turn_gate.bundle_sessions, session)
    }
    /// Resolve the active [`RuntimeGeneration`] for `session`, falling back to
    /// the current published generation if unpinned or `None`.
    #[must_use]
    pub fn generation_for_session(&self, session: Option<SessionId>) -> Arc<RuntimeGeneration> {
        session
            .and_then(|s| self.pinned_generation(s))
            .unwrap_or_else(|| self.current_generation())
    }
}

impl SessionEngine {
    /// The model for work that names none: `startup`, or what the configuration
    /// selects in the current catalog if the default follows the configuration.
    #[must_use]
    pub fn default_model(&self, startup: &ModelRef) -> ModelRef {
        let current = self.current_generation();
        let Some(configured) = &current.default_model else {
            return startup.clone();
        };
        let catalog = current.provider_catalog();
        let serves = |m: &ModelRef| {
            let base = ModelRef::new(split_effort(m).0);
            catalog.models().iter().any(|row| row.model_ref() == base)
        };
        let role = configured
            .as_ref()
            .and_then(|m| m.as_str().strip_prefix('@'))
            .and_then(|r| current.model_categories().resolve_servable(r, serves));
        catalog.default_for(role.as_ref().map(|r| &r.model).or(configured.as_ref()))
    }

    /// Rebind `session` to the latest [`RuntimeGeneration`] if only that one can
    /// serve `model`, such as after its provider was added. A session whose
    /// pinned providers serve the model keeps them, its bundles and its prompt
    /// cache. Only an idle root session moves. Returns whether it did.
    pub async fn rebind_for_model(
        &self,
        session: SessionId,
        model: &ModelRef,
    ) -> Result<bool, CoreError> {
        self.rebind_unless_busy(session, model, false).await
    }

    /// * `starting` - the caller holds the root turn and has not bound its bundles yet.
    async fn rebind_unless_busy(
        &self,
        session: SessionId,
        model: &ModelRef,
        starting: bool,
    ) -> Result<bool, CoreError> {
        if self.bundle_root(session).await? != session {
            return Ok(false);
        }
        let Some(pinned) = self.pinned_generation(session) else {
            return Ok(false);
        };
        let latest = self.current_generation();
        if pinned.id == latest.id {
            return Ok(false);
        }
        let base = ModelRef::new(split_effort(model).0);
        let serves = |g: &RuntimeGeneration| g.provider_router().resolve(&base).is_some();
        if serves(&pinned) || !serves(&latest) {
            return Ok(false);
        }
        let Some(members) =
            self.turn_gate
                .bundle_sessions
                .rebind_if_idle(session, Arc::clone(&latest), starting)
        else {
            return Ok(false);
        };
        for member in members {
            self.store.pin_session_reducers(member, latest.reducers());
        }
        Ok(true)
    }

    /// [`Self::rebind_for_model`] for the models stored in `p`, the projection of
    /// `session`, whose root turn the caller holds and has not bound yet.
    pub(super) async fn rebind_for_session_model(
        &self,
        session: SessionId,
        p: &Projection,
    ) -> Result<(), CoreError> {
        let s = &p.session;
        let agent = s.agent.as_ref().map(AgentName::as_str);
        let own = agent.and_then(|a| s.agent_model_overrides.get(a));
        for model in own.into_iter().chain(&s.model) {
            if self.rebind_unless_busy(session, model, true).await? {
                break;
            }
        }
        Ok(())
    }
}
