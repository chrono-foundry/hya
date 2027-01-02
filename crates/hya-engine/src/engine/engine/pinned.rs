//! Read the generation pinned to a session tree or the currently published generation,
//! and move a session whose model only the published one can serve.
use super::SessionEngine;
use crate::core_kernel::{CoreError, kernel::effort_fallback::split_effort};
use crate::engine::generation::{
    GenerationId, RuntimeGeneration, SessionGenerationInfo, publish_generation,
};
use crate::modules::{ModuleBinding, ModuleCall, ModuleError};
use hya_domain::domain::{ActorClaim, AgentName, ModelRef, Projection, SessionId};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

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
    pub(super) async fn modules_for(
        &self,
        session: SessionId,
    ) -> Result<Arc<crate::modules::EngineModules>, CoreError> {
        let Some(source) = &self.module_source else {
            return Ok(self.modules.clone());
        };
        if self.visitor.is_some() {
            return Ok(self.modules.clone());
        }
        let root = self.bundle_root(session).await?;
        let cell = self.turn_gate.bundle_sessions.modules(root);
        cell.get_or_try_init(|| source.bind(root, &self.modules))
            .await
            .cloned()
            .map_err(CoreError::Invalid)
    }

    /// Run a pure decision with one deadline. Only execution failures may
    /// use a local decision computed from the same input.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn decide_module<T>(
        &self,
        session: SessionId,
        claim: Option<&ActorClaim>,
        cancel: &CancellationToken,
        slot: &str,
        binding: Option<&ModuleBinding>,
        select: impl Future<Output = Result<T, ModuleError>>,
        builtin: impl FnOnce() -> T,
    ) -> Result<T, CoreError> {
        let call = binding.map(ModuleBinding::start);
        let invalid = |error| CoreError::Invalid(format!("{slot} policy: {error}"));
        if let Some(call) = call {
            call.check().map_err(invalid)?;
        }
        let decision = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            error = ModuleCall::interrupted(call) => return Err(invalid(error)),
            result = select => result,
        };
        let result = match decision {
            Ok(selected) => selected,
            Err(error)
                if let Some(call) = call
                    && call.binding.may_fallback(error, call.deadline) =>
            {
                let decision = builtin();
                call.check().map_err(invalid)?;
                self.emit_batch_for_actor(
                    claim,
                    session,
                    vec![call.binding.notice(session, slot, error, true)],
                )
                .await?;
                decision
            }
            Err(error) => return Err(invalid(error)),
        };
        if let Some(call) = call {
            call.check().map_err(invalid)?;
        }
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        Ok(result)
    }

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
        self.default_model_with_role(startup).0
    }

    /// Preserve the configured role for new sessions, independently of its concrete default.
    #[must_use]
    pub fn default_model_with_role(&self, startup: &ModelRef) -> (ModelRef, Option<String>) {
        let current = self.current_generation();
        let Some(configured) = &current.default_model else {
            return (startup.clone(), None);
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
        let model = catalog.default_for(role.as_ref().map(|r| &r.model).or(configured.as_ref()));
        (model, role.map(|r| r.category))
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::fixture;
    use super::*;
    use crate::modules::{EngineModules, ModuleSource, NoRetry};
    use futures::future::BoxFuture;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct Source {
        calls: AtomicUsize,
        enabled: AtomicBool,
    }

    impl ModuleSource for Source {
        fn bind<'a>(
            &'a self,
            _: SessionId,
            defaults: &'a Arc<EngineModules>,
        ) -> BoxFuture<'a, Result<Arc<EngineModules>, String>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
                if !self.enabled.load(Ordering::Relaxed) {
                    return Err("retry: missing test/policy".into());
                }
                let mut table = defaults.clone();
                Arc::make_mut(&mut table).retry = Some(Arc::new(NoRetry));
                Ok(table)
            })
        }
    }

    #[tokio::test]
    async fn module_table_is_lazy_atomic_and_lives_until_root_close() {
        let source = Arc::new(Source::default());
        let engine = fixture::engine().await.with_module_source(source.clone());
        let dir = tempfile::tempdir().unwrap();
        let create = |parent| {
            engine.create(fixture::project(
                parent,
                "resident",
                "fake",
                dir.path().to_string_lossy(),
            ))
        };
        let root = create(None).await.unwrap();
        let child = create(Some(root)).await.unwrap();
        assert_eq!(source.calls.load(Ordering::Relaxed), 0);
        assert!(engine.modules_for(child).await.is_err());
        source.enabled.store(true, Ordering::Relaxed);
        let (first, second) = tokio::join!(engine.modules_for(root), engine.modules_for(child));
        let (first, second) = (first.unwrap(), second.unwrap());
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(source.calls.load(Ordering::Relaxed), 2);
        source.enabled.store(false, Ordering::Relaxed);
        engine.rebind_session_generation(child).unwrap();
        engine.refresh_session_bundles(root).await.unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &engine.modules_for(child).await.unwrap()
        ));
        let old = Arc::downgrade(&first);
        drop((first, second));
        assert!(old.upgrade().is_some());
        engine.archive_session(root).await.unwrap();
        assert!(old.upgrade().is_none());
        engine.unarchive_session(root).await.unwrap();
        assert!(engine.modules_for(root).await.is_err());
        source.enabled.store(true, Ordering::Relaxed);
        let reopened = engine.modules_for(root).await.unwrap();
        engine.forget_deleted_session_scopes(&[root, child]);
        assert_eq!(Arc::strong_count(&reopened), 1);
    }
}
