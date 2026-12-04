//! Catalog scope binding: which [`CatalogScope`] a session's turns bind, and
//! the engine-side cache limits on scope overlays.
//!
//! **Resolution.** A Project-kind session whose Project still exists binds
//! `Project { id, roots }` with the roots read fresh from the store at every
//! bind (the same lookup as the turn's workspace roots), so a roots edit
//! applies to the next turn. A temporary session, a session without a
//! Project, and a session whose Project was deleted bind `Directory(workdir)`
//! (inert tiers only). Child and resident sessions copy their parent's
//! Project and kind at creation, so they bind the parent's scope. A catalog
//! read for a directory binds the registered Project containing it, else
//! `Directory(dir)`; a read naming no directory binds `Global`.
//!
//! **Cache limits.** Non-global scopes are pinned from refresh through
//! binding and while scoped background work is active. Idle scopes enter
//! their tier's LRU when the last lease ends. Binds and periodic sweeps
//! remove expired or over-capacity overlays from the head of each LRU.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use hya_proto::{
    AgentName, Event, ModelRef, ProjectId, Projection, SessionId, SessionKind, ToolSchema,
};
use hya_provider::ProviderRouter;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::{SessionEngine, turn_gate::TurnLease};
pub use crate::catalog_scope::CatalogScopeCacheConfig;
use crate::catalog_scope::{CatalogScope, ScopeKey, ScopePin};
use crate::error::CoreError;
use crate::runtime_registry::TurnBinding;
use crate::{RuntimeCandidate, RuntimeRefreshError, RuntimeRegistry};

#[derive(Clone, Copy)]
enum BundleBind<'a> {
    Read,
    Work,
    Turn,
    Round(&'a TurnBinding),
}

/// Engine-shared scope invalidation fan-out.
pub(crate) struct ScopeInvalidations {
    invalidated: broadcast::Sender<ScopeKey>,
    inputs: AtomicU64,
    bound: Mutex<ScopeSessions>,
    service_waiters: Arc<Mutex<HashSet<(SessionId, ScopeKey)>>>,
    admitted_work: Arc<Mutex<HashMap<SessionId, AdmittedScopeWork>>>,
}

impl ScopeInvalidations {
    pub(crate) fn new() -> Self {
        let (invalidated, _) = broadcast::channel(64);
        Self {
            invalidated,
            inputs: AtomicU64::new(0),
            bound: Mutex::default(),
            service_waiters: Arc::default(),
            admitted_work: Arc::default(),
        }
    }
}

#[derive(Default)]
struct ScopeSessions {
    current: HashMap<SessionId, ScopeKey>,
    by_scope: HashMap<ScopeKey, HashSet<SessionId>>,
}

impl ScopeSessions {
    fn unlink(&mut self, key: ScopeKey, session: SessionId) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) = self.by_scope.entry(key) {
            entry.get_mut().remove(&session);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }
}

struct AdmittedScopeWork {
    count: usize,
    cancel: CancellationToken,
    finished: CancellationToken,
}

/// A catalog binding and busy lease for host-admitted background work.
/// Acquire it before publishing work as runnable and retain it until completion.
#[must_use = "dropping the lease ends the work's scope and busy admission"]
pub struct SessionScopeWorkLease {
    binding: TurnBinding,
    session: SessionId,
    work: Arc<Mutex<HashMap<SessionId, AdmittedScopeWork>>>,
    bus: crate::EventBus,
    cancel: CancellationToken,
    _bundle_work: super::bundle_sessions::BundleWork,
}

impl SessionScopeWorkLease {
    /// The active catalog binding for the duration of the work.
    #[must_use]
    pub fn binding(&self) -> &TurnBinding {
        &self.binding
    }

    /// Cancellation of admitted background work on this session.
    #[must_use]
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }
}

impl Drop for SessionScopeWorkLease {
    fn drop(&mut self) {
        let mut work = self.work.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = work
            .get_mut(&self.session)
            .unwrap_or_else(|| unreachable!("scope work is admitted"));
        entry.count -= 1;
        let finished = (entry.count == 0).then(|| entry.finished.clone());
        if finished.is_some() {
            work.remove(&self.session);
        }
        drop(work);
        if let Some(finished) = finished {
            finished.cancel();
            self.bus
                .publish_activity(crate::SessionActivity::ServiceProbe(self.session));
        }
    }
}

pub(super) struct ServiceScopeHandoff<'a> {
    engine: &'a SessionEngine,
    session: SessionId,
    pin: Option<ScopePin>,
}

impl Drop for ServiceScopeHandoff<'_> {
    fn drop(&mut self) {
        if let Some(pin) = self.pin.take()
            && self.engine.has_active_service_work(self.session)
        {
            self.engine.hold_scope_for_service(self.session, pin);
        }
    }
}

struct ServiceScopeWait {
    waiters: Arc<Mutex<HashSet<(SessionId, ScopeKey)>>>,
    key: (SessionId, ScopeKey),
    _pin: ScopePin,
    _bundle_work: Option<super::bundle_sessions::BundleWork>,
}

impl Drop for ServiceScopeWait {
    fn drop(&mut self) {
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

impl SessionEngine {
    pub(super) fn note_scope_binding(&self, session: SessionId, key: ScopeKey) {
        let mut bound = self
            .scope_invalidations
            .bound
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if bound.current.get(&session) == Some(&key) {
            return;
        }
        if let Some(previous) = bound.current.insert(session, key.clone()) {
            bound.unlink(previous, session);
        }
        bound.by_scope.entry(key).or_default().insert(session);
    }

    /// Forget scope placement for session trees deleted directly by the host.
    pub fn forget_deleted_session_scopes(&self, sessions: &[SessionId]) {
        self.turn_gate.bundle_sessions.forget(sessions);
        let mut bound = self
            .scope_invalidations
            .bound
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for &session in sessions {
            if let Some(key) = bound.current.remove(&session) {
                bound.unlink(key, session);
            }
        }
    }

    pub(super) fn scope_service_handoff(
        &self,
        session: SessionId,
        binding: &TurnBinding,
    ) -> ServiceScopeHandoff<'_> {
        ServiceScopeHandoff {
            engine: self,
            session,
            pin: binding.scope_pin(),
        }
    }

    fn hold_scope_for_service(&self, session: SessionId, pin: ScopePin) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // A synchronous sweep still skips this victim and rechecks it next time.
            return;
        };
        let key = (session, pin.key().clone());
        let waiters = &self.scope_invalidations.service_waiters;
        if !waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone())
        {
            return;
        }
        let wait = ServiceScopeWait {
            waiters: Arc::clone(waiters),
            key,
            _pin: pin,
            _bundle_work: self
                .has_legacy_service_work(session)
                .then(|| self.turn_gate.bundle_sessions.start(session, false)),
        };
        let engine = self.clone();
        runtime.spawn(async move {
            let _wait = wait;
            if let Err(error) = engine.wait_service_work_idle(session).await {
                tracing::warn!(%session, %error, "could not await scoped service work");
            }
            // The native ABI also permits services that only implement the busy probe.
            while engine.has_active_service_work(session) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
    }

    /// Admit background work on a session and pin its catalog before making it
    /// busy. Admission waits for an earlier detachment and refreshes the scope
    /// before returning. The caller holds the lease until the work ends.
    ///
    /// # Errors
    /// Returns session lookup, catalog refresh or binding errors.
    pub async fn admit_session_scope_work(
        &self,
        session: SessionId,
    ) -> Result<SessionScopeWorkLease, CoreError> {
        let root = self.bundle_root(session).await?;
        let bundle_work = self.turn_gate.bundle_sessions.start(session, false);
        let (scope, workdir) = self.catalog_place_for_session(session).await?;
        let binding = self
            .bind_selected_scope(&scope, &workdir, session, root, BundleBind::Work)
            .await?;
        let work = &self.scope_invalidations.admitted_work;
        let (first, cancel) = {
            let mut work = work.lock().unwrap_or_else(PoisonError::into_inner);
            let entry = work.entry(session).or_insert_with(|| AdmittedScopeWork {
                count: 0,
                cancel: CancellationToken::new(),
                finished: CancellationToken::new(),
            });
            entry.count += 1;
            (entry.count == 1, entry.cancel.clone())
        };
        if first {
            self.bus
                .publish_activity(crate::SessionActivity::ServiceProbe(session));
        }
        Ok(SessionScopeWorkLease {
            binding,
            session,
            work: Arc::clone(work),
            bus: self.bus.clone(),
            cancel,
            _bundle_work: bundle_work,
        })
    }

    pub(super) fn admitted_scope_work(&self, session: SessionId) -> bool {
        self.scope_invalidations
            .admitted_work
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&session)
    }

    pub(super) fn admitted_scope_sessions(&self) -> HashSet<SessionId> {
        self.scope_invalidations
            .admitted_work
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    pub(super) fn cancel_admitted_scope_work(&self, session: SessionId) -> bool {
        let token = self
            .scope_invalidations
            .admitted_work
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&session)
            .map(|entry| entry.cancel.clone());
        if let Some(token) = token {
            token.cancel();
            true
        } else {
            false
        }
    }

    pub(super) async fn wait_admitted_scope_work(&self, session: SessionId) {
        loop {
            let finished = self
                .scope_invalidations
                .admitted_work
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&session)
                .map(|entry| entry.finished.clone());
            let Some(finished) = finished else { return };
            finished.cancelled().await;
        }
    }

    /// The catalog scope `session`'s turns bind, for its recorded workdir.
    ///
    /// # Errors
    /// [`CoreError::Invalid`] when the session does not exist; store errors.
    pub async fn catalog_scope_for_session(
        &self,
        session: SessionId,
    ) -> Result<CatalogScope, CoreError> {
        Ok(self.catalog_place_for_session(session).await?.0)
    }

    /// Resolve the catalog scope and recorded workdir from one Session projection.
    ///
    /// # Errors
    /// Returns store errors, or `CoreError::Invalid` when the session or its workdir is missing.
    pub async fn catalog_place_for_session(
        &self,
        session: SessionId,
    ) -> Result<(CatalogScope, PathBuf), CoreError> {
        let projection = self.read_projection_shared(session).await?;
        let workdir = session_workdir(session, &projection)?;
        let scope = self.scope_for_projection(&projection, &workdir).await?;
        Ok((scope, workdir))
    }

    /// The registered Project containing this directory, or a plain directory
    /// outside registered Projects. An empty or absent directory is global.
    ///
    /// # Errors
    /// Returns directory resolution or Project store errors.
    pub async fn catalog_scope_for_directory(
        &self,
        dir: Option<&Path>,
    ) -> Result<CatalogScope, CoreError> {
        let Some(dir) = dir.filter(|dir| !dir.as_os_str().is_empty()) else {
            return Ok(CatalogScope::Global);
        };
        let canonical = crate::catalog_scope::canonical_project_path(dir)
            .map_err(|error| CoreError::Invalid(format!("resolve {}: {error}", dir.display())))?;
        Ok(
            match crate::catalog_scope::resolve_project(&self.store, &canonical).await? {
                Some(project) => CatalogScope::Project {
                    id: project.id,
                    roots: project.roots.into_iter().map(PathBuf::from).collect(),
                },
                None => CatalogScope::Directory(canonical),
            },
        )
    }

    /// The scope of `session` (folded into `projection`) for a bind in
    /// `workdir`. A deleted Project binds `Directory(workdir)`.
    pub(crate) async fn scope_for_projection(
        &self,
        projection: &Projection,
        workdir: &Path,
    ) -> Result<CatalogScope, CoreError> {
        if let (SessionKind::Project, Some(project)) =
            (projection.session.kind, projection.session.project)
            && let Some(found) = self.store.get_project(project).await?
        {
            return Ok(CatalogScope::Project {
                id: found.id,
                roots: found.roots.into_iter().map(PathBuf::from).collect(),
            });
        }
        Ok(CatalogScope::Directory(workdir.to_path_buf()))
    }

    /// Check a workspace placement against active Project trust before use.
    ///
    /// # Errors
    /// Returns an error when the workdir or any registered root is blocked.
    pub fn validate_scope_trust(&self, workdir: &Path, roots: &[PathBuf]) -> Result<(), CoreError> {
        if let Some(refresh) = &self.catalog_refresh {
            refresh.validate_scope_trust(workdir, roots)?;
        }
        Ok(())
    }

    /// Refresh the base catalog and `scope`'s overlay (when an app refresher
    /// is configured), then bind `scope` for a turn in `workdir`.
    ///
    /// Skills are discovered for `workdir` plus, for a Project, every root
    /// in order through the registry's skill discovery callback. An empty
    /// `workdir` discovers user and builtin skills.
    ///
    /// # Errors
    /// Returns bind failures; preparation failures retain the published sources.
    pub async fn bind_scope_runtime(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
    ) -> Result<TurnBinding, CoreError> {
        self.bind_scope_current(scope, workdir).await
    }

    /// Explicitly refresh the base and `scope`, retrying failed sources even
    /// with unchanged declarations, then bind the result. Failures retain
    /// their source's previous publication and appear in `errors`;
    /// independent successes can still publish and set `changed`.
    ///
    /// # Errors
    /// The bind of the (new or retained) generation fails.
    pub async fn refresh_bundles(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
    ) -> Result<BundleRefresh, CoreError> {
        let pin = self.runtime.pin_catalog_scope(scope.key());
        let before = self.runtime.publication_generation();
        let mut errors = Vec::new();
        if let Some(refresh) = &self.catalog_refresh {
            self.validate_catalog_trust(scope, workdir)?;
            refresh.watch_scope(self.runtime.as_ref(), scope, workdir);
            if let Err(error) = refresh.refresh_explicit(self.runtime.as_ref()).await {
                errors.push(error);
            }
            if let Err(error) = refresh
                .refresh_scope_explicit(self.runtime.as_ref(), scope)
                .await
            {
                if matches!(error, CoreError::Invalid(_)) {
                    self.release_scope_session_hooks(&scope.key());
                    return Err(error);
                }
                errors.push(error);
            }
        }
        let binding = self.bind_scope_unrefreshed(scope, workdir, pin)?;
        Ok(BundleRefresh {
            binding,
            changed: self.runtime.publication_generation() != before,
            errors,
        })
    }

    async fn bind_scope_current(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
    ) -> Result<TurnBinding, CoreError> {
        self.bind_scope_current_with_skills(scope, workdir, true)
            .await
    }

    async fn bind_scope_current_with_skills(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
        include_skills: bool,
    ) -> Result<TurnBinding, CoreError> {
        let pin = self.runtime.pin_catalog_scope(scope.key());
        if let Some(refresh) = &self.catalog_refresh {
            self.validate_catalog_trust(scope, workdir)?;
            refresh.watch_scope(self.runtime.as_ref(), scope, workdir);
            if let Err(error) = refresh.refresh_if_changed(self.runtime.as_ref()).await {
                tracing::warn!(%error, "runtime catalog refresh failed; retaining published sources");
            }
            if let Err(error) = refresh.refresh_scope(self.runtime.as_ref(), scope).await {
                if matches!(error, CoreError::Invalid(_)) {
                    self.release_scope_session_hooks(&scope.key());
                    return Err(error);
                }
                tracing::warn!(scope = %scope.key(), %error, "scope refresh failed; retaining published sources");
            }
        }
        if include_skills {
            self.bind_scope_unrefreshed(scope, workdir, pin)
        } else {
            self.bind_scope_unrefreshed_without_skills(scope, workdir, pin)
        }
    }

    async fn bind_selected_scope(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
        session: SessionId,
        root: SessionId,
        mode: BundleBind<'_>,
    ) -> Result<TurnBinding, CoreError> {
        self.bind_selected_scope_with_options(scope, workdir, session, root, mode, true, true)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn bind_selected_scope_with_options(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
        session: SessionId,
        root: SessionId,
        mode: BundleBind<'_>,
        include_skills: bool,
        follow_hooks: bool,
    ) -> Result<TurnBinding, CoreError> {
        let current = self
            .bind_scope_current_with_skills(scope, workdir, include_skills)
            .await?;
        let sessions = &self.turn_gate.bundle_sessions;
        let (pin, stateless_only) = match mode {
            BundleBind::Read => (sessions.pin(root), true),
            BundleBind::Work | BundleBind::Turn => (
                Some(sessions.select(
                    root,
                    matches!(mode, BundleBind::Turn) && session == root,
                    self.bundle_session_idle,
                    || current.bundle_selection(true),
                )),
                true,
            ),
            BundleBind::Round(previous) => {
                (Some(Arc::new(previous.bundle_selection(false))), false)
            }
        };
        let binding = if let Some(pin) = pin {
            self.runtime
                .bind_bundle_selection(current, &pin, stateless_only)
                .map_err(CoreError::runtime_refresh)?
        } else {
            current
        };
        self.note_scope_binding(session, scope.key());
        let binding = self
            .runtime
            .bind_session_sources(session, binding)
            .map_err(CoreError::runtime_refresh)?;
        if follow_hooks && (!matches!(mode, BundleBind::Read) || !self.turn_active(session)) {
            self.follow_session_hooks(session, &binding).await;
        }
        Ok(binding)
    }

    /// Refresh and request activation for the session's lineage root.
    /// When the root tree is busy, its next root turn consumes the request.
    ///
    /// # Errors
    /// Returns session lookup, trust or binding errors.
    pub async fn refresh_session_bundles(
        &self,
        session: SessionId,
    ) -> Result<BundleRefresh, CoreError> {
        let root = self.bundle_root(session).await?;
        let (scope, workdir) = self.catalog_place_for_session(root).await?;
        let refreshed = self.refresh_bundles(&scope, &workdir).await?;
        if self
            .turn_gate
            .bundle_sessions
            .request_reload(root, || refreshed.binding.bundle_selection(true))
        {
            self.follow_session_hooks(root, &refreshed.binding).await;
        }
        Ok(refreshed)
    }

    /// Report whether a session's root uses an older stateless bundle selection.
    /// This reads existing publications and never refreshes or changes the pin.
    ///
    /// # Errors
    /// Returns lookup errors for the lineage or its catalog scope.
    pub async fn session_bundles_outdated(
        &self,
        session: SessionId,
        projection: &Projection,
    ) -> Result<bool, CoreError> {
        let root = self.bundle_root(session).await?;
        let Some(pin) = self.turn_gate.bundle_sessions.pin(root) else {
            return Ok(false);
        };
        let scope = if root == session {
            let workdir = session_workdir(session, projection)?;
            self.scope_for_projection(projection, &workdir).await?
        } else {
            self.catalog_scope_for_session(root).await?
        };
        Ok(self.runtime.bundles_outdated(&scope.key(), &pin))
    }

    /// Acquire the session's catalog binding under the scope admission gate.
    /// Hold the binding while reading or executing against the catalog.
    ///
    /// # Errors
    /// Returns session lookup or catalog binding errors.
    pub async fn acquire_session_catalog(
        &self,
        session: SessionId,
    ) -> Result<TurnBinding, CoreError> {
        let (scope, workdir) = self.catalog_place_for_session(session).await?;
        let root = self.bundle_root(session).await?;
        self.bind_selected_scope(&scope, &workdir, session, root, BundleBind::Read)
            .await
    }

    /// The skills `session`'s current agent can load with the `skill` tool
    /// (`ListSkills` with `session`): the directory skills of its recorded
    /// workdir and Project roots, the built-in ones, and the bundle and
    /// plugin skills (`SkillCatalogOrigin::Virtual`) its resource view
    /// selects, from a lenient bind of the session's scope. A bundle agent
    /// sees only what its view selects. A session without a recorded agent
    /// lists the binding's directory skills.
    ///
    /// # Errors
    /// `CoreError::Invalid("session not found")` for an unknown session,
    /// plus bind and resource-view failures.
    pub async fn session_skill_catalog(
        &self,
        session: SessionId,
    ) -> Result<Vec<hya_tool::SkillCatalogEntry>, CoreError> {
        let binding = self.acquire_session_catalog(session).await?;
        self.session_skills_for_binding(session, &binding).await
    }

    /// Resolve the session's skill view in a binding already held by the caller.
    ///
    /// # Errors
    /// Returns projection lookup or resource view errors.
    pub async fn session_skills_for_binding(
        &self,
        session: SessionId,
        binding: &TurnBinding,
    ) -> Result<Vec<hya_tool::SkillCatalogEntry>, CoreError> {
        let projection = self.read_projection_shared(session).await?;
        if projection.session.id.is_none() {
            return Err(CoreError::Invalid("session not found".to_owned()));
        }
        let agent = projection.session.agent.clone();
        drop(projection);
        let Some(agent) = agent else {
            return Ok(binding.skills().to_vec());
        };
        let policy = binding
            .agent_resource_policy(agent.as_str())
            .map_err(CoreError::bundle)?;
        let resources = binding
            .compile_agent_resources(&policy)
            .map_err(CoreError::bundle)?;
        Ok(resources.skills().to_vec())
    }

    fn validate_catalog_trust(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
    ) -> Result<(), CoreError> {
        self.validate_scope_trust(workdir, scope.roots())
            .inspect_err(|_| {
                self.runtime.drop_scope(&scope.key());
                self.release_scope_session_hooks(&scope.key());
            })
    }

    fn bind_scope_unrefreshed(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
        pin: Option<ScopePin>,
    ) -> Result<TurnBinding, CoreError> {
        let managed = if let Some(refresh) = &self.catalog_refresh {
            self.validate_catalog_trust(scope, workdir)?;
            refresh.enforces_project_trust()
        } else {
            false
        };
        let binding = self
            .runtime
            .bind_for_engine(scope, workdir, managed, pin)
            .map_err(CoreError::runtime_refresh)?;
        self.evict_catalog_scopes();
        Ok(binding)
    }

    fn bind_scope_unrefreshed_without_skills(
        &self,
        scope: &CatalogScope,
        workdir: &Path,
        pin: Option<ScopePin>,
    ) -> Result<TurnBinding, CoreError> {
        let managed = if let Some(refresh) = &self.catalog_refresh {
            self.validate_catalog_trust(scope, workdir)?;
            refresh.enforces_project_trust()
        } else {
            false
        };
        let binding = self
            .runtime
            .bind_for_engine_without_skills(scope, workdir, managed, pin)
            .map_err(CoreError::runtime_refresh)?;
        self.evict_catalog_scopes();
        Ok(binding)
    }

    /// Sample the current external and in-process catalog input generations.
    #[doc(hidden)]
    pub fn catalog_input_generation(&self) -> Option<(u64, u64)> {
        let files = self
            .catalog_refresh
            .as_ref()
            .map_or(Some(0), |refresh| refresh.input_generation())?;
        Some((
            self.scope_invalidations.inputs.load(Ordering::Acquire),
            files,
        ))
    }

    /// Reuse a turn binding until its inputs, runtime publication or provider
    /// publication change. Preserve edits that race the bind for the next round.
    ///
    /// # Errors
    /// Returns discovery or runtime binding errors.
    #[doc(hidden)]
    pub async fn rebind_round_catalog(
        &self,
        binding: &TurnBinding,
        observed: &mut Option<(u64, u64)>,
        projection: &Projection,
        router: &ProviderRouter,
        provider_changed: bool,
    ) -> Result<Option<TurnBinding>, CoreError> {
        let current = self.catalog_input_generation();
        if !provider_changed
            && current.is_some()
            && *observed == current
            && binding.binding_revision() == self.runtime.binding_revision()
        {
            return Ok(None);
        }
        *observed = current;
        let session = projection
            .session
            .id
            .ok_or_else(|| CoreError::Invalid("round has no session".into()))?;
        let workdir = super::session_state::projection_workdir(projection);
        self.bind_projected_session_runtime(
            session,
            projection,
            workdir.as_deref().unwrap_or(binding.workdir()),
            router,
            BundleBind::Round(binding),
        )
        .await
        .map(Some)
    }

    /// Mark catalog inputs dirty after a successful in-process mutation.
    pub fn invalidate_catalog_inputs(&self) {
        if let Some(refresh) = &self.catalog_refresh {
            refresh.invalidate_inputs();
        }
        self.scope_invalidations
            .inputs
            .fetch_add(1, Ordering::Release);
    }

    /// Drop Project `project`'s overlay (its roots, manifests, or existence
    /// changed) and tell subscribers of
    /// [`Self::subscribe_catalog_scope_invalidations`]. Existing bindings
    /// keep their snapshot; the next bind of the Project rebuilds it.
    /// Sessions' captured hook chains from the Project are released now and
    /// recaptured at each session's next bind.
    pub fn invalidate_catalog_scope(&self, project: ProjectId) {
        self.invalidate_catalog_inputs();
        let key = ScopeKey::Project(project);
        self.runtime.drop_scope(&key);
        self.release_scope_session_hooks(&key);
        // No subscriber is not an error.
        let _ = self.scope_invalidations.invalidated.send(key);
    }

    /// Receive the key of every scope dropped by
    /// [`Self::invalidate_catalog_scope`] (the server turns each into a
    /// `CatalogUpdated` notice). Cache evictions are not reported: the
    /// catalog does not change, it is only rebuilt on the next bind.
    #[must_use]
    pub fn subscribe_catalog_scope_invalidations(&self) -> broadcast::Receiver<ScopeKey> {
        self.scope_invalidations.invalidated.subscribe()
    }

    /// Replace the scope cache limits; applies from the next bind or sweep.
    pub fn set_catalog_scope_cache_config(&self, config: CatalogScopeCacheConfig) {
        self.runtime.scope_cache.set_config(config);
    }

    /// Evict idle and over-capacity scope overlays now (binds do this too;
    /// the app may call it periodically so an idle process releases
    /// Project processes).
    pub fn sweep_catalog_scopes(&self) {
        self.evict_catalog_scopes();
    }

    fn evict_catalog_scopes(&self) {
        let retired = self.runtime.scope_cache.evict(|victims, admission| {
            if victims.is_empty() {
                return Vec::new();
            }
            let has_services = !self
                .native_services
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty();
            victims
                .into_iter()
                .filter_map(|key| {
                    if has_services {
                        let sessions = self
                            .scope_invalidations
                            .bound
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .by_scope
                            .get(&key)
                            .map(|sessions| sessions.iter().copied().collect::<Vec<_>>())
                            .unwrap_or_default();
                        let mut retained = false;
                        for session in sessions {
                            if self.has_native_service_work(session)
                                && let Some(pin) =
                                    self.runtime.scope_cache.pin_victim(key.clone(), admission)
                            {
                                self.hold_scope_for_service(session, pin);
                                retained = true;
                            }
                        }
                        if retained {
                            return None;
                        }
                    }
                    tracing::debug!(scope = %key, "evicting cached catalog scope");
                    let overlay = self.runtime.detach_scope(&key);
                    let hooks = self.detach_scope_session_hooks(&key, true);
                    let extensions = self
                        .catalog_refresh
                        .as_ref()
                        .and_then(|refresh| refresh.detach_scope(&key));
                    Some((overlay, hooks, extensions))
                })
                .collect::<Vec<_>>()
        });
        drop(retired);
    }
}

fn session_workdir(session: SessionId, projection: &Projection) -> Result<PathBuf, CoreError> {
    if projection.session.id != Some(session) {
        return Err(CoreError::Invalid(format!("session not found: {session}")));
    }
    projection
        .session
        .workdir
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| CoreError::Invalid(format!("session has no workdir: {session}")))
}

/// The outcome of [`SessionEngine::refresh_bundles`].
pub struct BundleRefresh {
    /// The scope after refresh, including retained sources and independent
    /// successful replacements.
    pub binding: TurnBinding,
    /// Whether the refresh published a new base or scope generation.
    pub changed: bool,
    /// Refresh failures; each kept its source's previous publication.
    pub errors: Vec<CoreError>,
}

impl SessionEngine {
    /// Tool schemas from the current effective runtime snapshot.
    #[must_use]
    pub fn tool_schemas(&self) -> Vec<ToolSchema> {
        self.runtime.tool_schemas()
    }

    /// Shared runtime registry handle.
    #[must_use]
    pub fn runtime_registry(&self) -> Arc<RuntimeRegistry> {
        self.runtime.clone()
    }

    /// Semantic fingerprint for a bound turn (tools + permissions + sources).
    #[must_use]
    pub fn runtime_semantic_fingerprint_v1(&self, binding: &TurnBinding) -> Option<[u8; 32]> {
        binding.semantic_fingerprint_v1(binding.scoped_permission().unwrap_or(&self.permission))
    }

    /// Bind a turn against the current registry without refreshing catalogs.
    ///
    /// # Errors
    /// Returns [`CoreError::RuntimeRefresh`] when binding fails.
    pub fn bind_runtime(&self, workdir: &std::path::Path) -> Result<TurnBinding, CoreError> {
        let managed = if let Some(refresh) = &self.catalog_refresh {
            refresh.validate_scope_trust(workdir, &[])?;
            refresh.enforces_project_trust()
        } else {
            false
        };
        let scope = CatalogScope::Directory(workdir.to_path_buf());
        if managed {
            self.runtime.bind_scoped_with_skills(&scope, workdir, || {
                self.runtime.discover_skills(None, &[]).skills
            })
        } else {
            self.runtime.bind_turn(workdir)
        }
        .map_err(CoreError::runtime_refresh)
    }

    /// Optionally refresh external catalogs, then bind the scope of
    /// `workdir` ([`Self::catalog_scope_for_directory`]: its registered
    /// Project, else the directory) for a turn or catalog read there.
    ///
    /// # Errors
    /// Propagates catalog refresh or bind failures.
    pub async fn bind_root_runtime(
        &self,
        workdir: &std::path::Path,
    ) -> Result<TurnBinding, CoreError> {
        let scope = self.catalog_scope_for_directory(Some(workdir)).await?;
        self.bind_scope_runtime(&scope, workdir).await
    }

    /// Optionally refresh external catalogs, then bind a project-less view
    /// (user skills and builtins) for listings that name no directory.
    ///
    /// # Errors
    /// Propagates catalog refresh or bind failures.
    pub async fn bind_global_runtime(&self) -> Result<TurnBinding, CoreError> {
        self.bind_scope_runtime(&crate::catalog_scope::CatalogScope::Global, Path::new(""))
            .await
    }

    /// Bind a fresh runtime for a Session in its catalog scope
    /// ([`Self::catalog_scope_for_session`], roots read fresh) and apply its
    /// root-tree model overrides. Catalog refresh and skill discovery happen
    /// as in [`Self::bind_scope_runtime`]; temporary models are filtered
    /// against currently available providers without mutating their durable
    /// projection.
    ///
    /// # Errors
    /// Returns [`CoreError::Invalid`] when `session` (or its lineage root) is
    /// absent, plus runtime refresh/provider errors from the fresh bind.
    pub async fn bind_session_runtime(
        &self,
        session: SessionId,
        workdir: &Path,
    ) -> Result<TurnBinding, CoreError> {
        let router = self.provider_router();
        self.bind_session_runtime_with_router(session, workdir, &router)
            .await
    }

    /// Lightweight read-only binding for session metadata views (`SessionInfo`
    /// effort & permission mode): skips filesystem skill discovery and hook
    /// updates and reuses the caller's already-loaded projection.
    ///
    /// # Errors
    /// Returns [`CoreError::Invalid`] when `session` (or its lineage root) is
    /// absent, plus runtime refresh/provider errors from binding the scope.
    pub async fn bind_session_metadata(
        &self,
        session: SessionId,
        projection: &Projection,
        workdir: &Path,
    ) -> Result<TurnBinding, CoreError> {
        if projection.session.id != Some(session) {
            return Err(CoreError::Invalid(format!("session not found: {session}")));
        }
        let router = self.provider_router();
        let root = self.bundle_root(session).await?;
        let overrides = if projection.session.parent.is_some() {
            let root_projection = self.read_projection_shared(root).await?;
            if root_projection.session.id != Some(root) {
                return Err(CoreError::Invalid(format!(
                    "session root not found: {root}"
                )));
            }
            root_projection.session.agent_model_overrides.clone()
        } else {
            projection.session.agent_model_overrides.clone()
        };
        let scope = self.scope_for_projection(projection, workdir).await?;
        let binding = self
            .bind_selected_scope_with_options(
                &scope,
                workdir,
                session,
                root,
                BundleBind::Read,
                false,
                false,
            )
            .await?;
        let overrides = overrides
            .into_iter()
            .filter(|(_, model)| router.resolve(model).is_some())
            .collect::<BTreeMap<_, _>>();
        Ok(binding.with_session_agent_models(overrides))
    }

    pub(super) async fn bind_session_runtime_with_router(
        &self,
        session: SessionId,
        workdir: &Path,
        router: &ProviderRouter,
    ) -> Result<TurnBinding, CoreError> {
        let projection = self.read_projection_shared(session).await?;
        if projection.session.id != Some(session) {
            return Err(CoreError::Invalid(format!("session not found: {session}")));
        }
        self.bind_projected_session_runtime(session, &projection, workdir, router, BundleBind::Read)
            .await
    }

    /// Prepare the runtime for a held turn lease. Subsequent phases of its
    /// admission and activation use the same binding.
    ///
    /// # Errors
    /// Returns session lookup, trust or runtime binding errors.
    pub async fn prepare_turn_runtime(&self, lease: &TurnLease) -> Result<TurnBinding, CoreError> {
        let session = lease.session();
        if let Some(binding) = self.active_turn_binding(session) {
            return Ok(binding);
        }
        let projection = self.read_projection_shared(session).await?;
        let workdir = session_workdir(session, &projection)?;
        let router = self.provider_router();
        let binding = self
            .bind_projected_session_runtime(
                session,
                &projection,
                &workdir,
                &router,
                BundleBind::Turn,
            )
            .await?;
        lease.set_binding(binding.clone());
        Ok(binding)
    }

    /// Bind a fenced member through its parent, keeping the parent's admitted
    /// binding while that turn is active. The member's lease keeps the root
    /// tree busy for the whole inherited binding.
    ///
    /// # Errors
    /// Returns lineage lookup, trust or runtime binding errors.
    pub async fn prepare_fenced_turn_runtime(
        &self,
        lease: &TurnLease,
        parent: SessionId,
        workdir: &Path,
    ) -> Result<TurnBinding, CoreError> {
        let binding = if let Some(binding) = self.active_turn_binding(parent) {
            binding
        } else {
            let projection = self.read_projection_shared(parent).await?;
            self.bind_projected_session_runtime(
                parent,
                &projection,
                workdir,
                &self.provider_router(),
                BundleBind::Work,
            )
            .await?
        };
        lease.set_binding(binding.clone());
        Ok(binding)
    }

    async fn bind_projected_session_runtime(
        &self,
        session: SessionId,
        projection: &Projection,
        workdir: &Path,
        router: &ProviderRouter,
        mode: BundleBind<'_>,
    ) -> Result<TurnBinding, CoreError> {
        let root = self.bundle_root(session).await?;
        let overrides = if projection.session.parent.is_some() {
            let root_projection = self.read_projection_shared(root).await?;
            if root_projection.session.id != Some(root) {
                return Err(CoreError::Invalid(format!(
                    "session root not found: {root}"
                )));
            }
            root_projection.session.agent_model_overrides.clone()
        } else {
            projection.session.agent_model_overrides.clone()
        };
        let scope = self.scope_for_projection(projection, workdir).await?;
        let binding = self
            .bind_selected_scope(&scope, workdir, session, root, mode)
            .await?;
        let overrides = overrides
            .into_iter()
            .filter(|(_, model)| router.resolve(model).is_some())
            .collect::<BTreeMap<_, _>>();
        Ok(binding.with_session_agent_models(overrides))
    }

    /// Set or clear one temporary model override on the root Session tree.
    ///
    /// The event is always appended to the lineage root so descendants resolve
    /// the same durable map. Existing bindings remain immutable and therefore
    /// continue using the model captured before this mutation.
    ///
    /// # Errors
    /// Returns [`CoreError::Invalid`] when `session` (or its lineage root) is
    /// absent, plus store errors from event emission.
    pub async fn set_agent_model_override(
        &self,
        session: SessionId,
        agent: AgentName,
        model: Option<ModelRef>,
    ) -> Result<(), CoreError> {
        let projection = self.read_projection_shared(session).await?;
        if projection.session.id != Some(session) {
            return Err(CoreError::Invalid(format!("session not found: {session}")));
        }
        drop(projection);
        let (root, _) = self.session_lineage(session).await?;
        let root_projection = self.read_projection_shared(root).await?;
        if root_projection.session.id != Some(root) {
            return Err(CoreError::Invalid(format!(
                "session root not found: {root}"
            )));
        }
        drop(root_projection);
        self.emit(
            root,
            Event::SessionAgentModelOverrideSet {
                session: root,
                agent,
                model,
            },
        )
        .await?;
        self.scope_invalidations
            .inputs
            .fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// The sources the catalog refresh skipped for `scope`
    /// ([`RuntimeCatalogRefresh::diagnostics`]); empty without a refresher.
    pub async fn catalog_diagnostics(&self, scope: &CatalogScope) -> Vec<String> {
        match &self.catalog_refresh {
            Some(refresh) => refresh.diagnostics(scope).await,
            None => Vec::new(),
        }
    }

    /// Publish a new runtime candidate via the registry builder callback.
    ///
    /// # Errors
    /// Returns [`RuntimeRefreshError`] when the candidate is rejected.
    pub fn refresh_runtime(
        &self,
        build: impl FnOnce(&mut RuntimeCandidate) -> Result<(), RuntimeRefreshError>,
    ) -> Result<hya_proto::ConfigGeneration, RuntimeRefreshError> {
        self.runtime.refresh(build)
    }

    /// Refresh the runtime catalog (when an app refresher is configured) so
    /// bundle API lookups see newly installed bundles. A failed refresh keeps
    /// the live generation and is only logged: a bundle endpoint must not fail
    /// because an unrelated bundle cannot start.
    pub(super) async fn refresh_catalog_for_bundle_api(&self) {
        if let Some(refresh) = &self.catalog_refresh
            && let Err(error) = refresh.refresh_if_changed(self.runtime.as_ref()).await
        {
            tracing::warn!("runtime catalog refresh before a bundle API call failed: {error:#}");
        }
    }

    /// Every base-published bundle's declared API endpoints (the global
    /// view: Project bundles are listed only by
    /// [`Self::session_bundle_apis`]).
    pub async fn bundle_apis(&self) -> Vec<crate::bundle_apis::PublishedBundleApis> {
        self.refresh_catalog_for_bundle_api().await;
        self.runtime.published_bundle_apis()
    }

    /// Every bundle's declared API endpoints in `session`'s catalog scope.
    ///
    /// # Errors
    /// [`CoreError::Invalid`] for an unknown session; bind failures.
    pub async fn session_bundle_apis(
        &self,
        session: SessionId,
    ) -> Result<Vec<crate::bundle_apis::PublishedBundleApis>, CoreError> {
        Ok(self
            .acquire_session_catalog(session)
            .await?
            .published_bundle_apis())
    }

    /// Serve one bundle API call.
    ///
    /// Checks the session of a session-scoped call, resolves the bundle in
    /// the live published generation (a session-scoped call: in the
    /// session's catalog scope, so a Project session reaches its Project
    /// bundles; a global call: in the base only), routes the path against its declared
    /// templates, and forwards the request to its process, which reads
    /// through a request-scoped read-only capability (bound to the session for
    /// session scope, to no session for global scope).
    ///
    /// # Errors
    /// [`crate::BundleApiError`] for an unknown session, bundle, or endpoint,
    /// a disallowed method, a malformed call, a process failure, or a store
    /// failure.
    pub async fn invoke_bundle_api(
        &self,
        call: crate::bundle_apis::BundleApiCall,
    ) -> Result<crate::bundle_apis::BundleApiOutcome, crate::BundleApiError> {
        if let Some(session) = call.session
            && !self
                .store
                .session_exists(session)
                .await
                .map_err(CoreError::from)?
        {
            return Err(crate::BundleApiError::SessionNotFound(session));
        }
        let work = match call.session {
            Some(session) => Some(self.admit_session_scope_work(session).await?),
            None => {
                self.refresh_catalog_for_bundle_api().await;
                None
            }
        };
        let binding = work.as_ref().map(SessionScopeWorkLease::binding);
        let apis = match binding {
            Some(binding) => binding.bundle_apis(&call.bundle),
            None => self.runtime.bundle_apis(&call.bundle),
        };
        let apis = apis.ok_or_else(|| crate::BundleApiError::NotFound {
            bundle: call.bundle.clone(),
            scope: call.scope(),
            path: call.path.clone(),
        })?;
        let _handoff = call
            .session
            .zip(binding)
            .map(|(session, binding)| self.scope_service_handoff(session, binding));
        apis.invoke(call).await
    }
}

/// Optional app-owned hook to refresh the runtime catalog before a root bind.
///
/// **Contract:** Called from [`SessionEngine::bind_scope_runtime`] (and so
/// every root, session, and catalog bind): first
/// [`Self::refresh_if_changed`] for the base, then [`Self::refresh_scope`]
/// for the scope being bound. Return `Ok(true)` when something was
/// published, `Ok(false)` when nothing changed. Errors abort a turn bind
/// (catalog reads only log them). Implementors own MCP/plugin discovery
/// I/O; the engine only rebinds after a successful refresh.
#[async_trait]
pub trait RuntimeCatalogRefresh: Send + Sync {
    /// Generation of external catalog inputs, or `None` when they must be
    /// checked directly on each bind.
    fn input_generation(&self) -> Option<u64> {
        None
    }

    /// Detach cached scope resources before a fresh bind of that key may
    /// start. Return the detached owners so the engine drops them after
    /// releasing its eviction locks. This callback must not bind or pin.
    fn detach_scope(&self, _key: &ScopeKey) -> Option<Box<dyn Send>> {
        None
    }

    /// Register the active scope's filesystem inputs before discovering them.
    fn watch_scope(&self, _runtime: &RuntimeRegistry, _scope: &CatalogScope, _workdir: &Path) {}

    /// Signal that an in-process operation changed an external input.
    fn invalidate_inputs(&self) {}

    /// Whether non-global binds require a published authorization overlay.
    fn enforces_project_trust(&self) -> bool {
        false
    }

    /// Check the exact workdir before any scoped discovery.
    ///
    /// # Errors
    /// Returns an error when the workdir is blocked by the active policy.
    fn validate_scope_trust(&self, _workdir: &Path, _roots: &[PathBuf]) -> Result<(), CoreError> {
        Ok(())
    }

    /// Refresh `runtime` if external sources changed.
    ///
    /// # Errors
    /// Propagate discovery or publication failures as [`CoreError`].
    async fn refresh_if_changed(&self, runtime: &RuntimeRegistry) -> Result<bool, CoreError>;

    /// Explicit refresh retries sources whose last preparation failed, even
    /// when their declaration has not changed.
    async fn refresh_explicit(&self, runtime: &RuntimeRegistry) -> Result<bool, CoreError> {
        self.refresh_if_changed(runtime).await
    }

    /// Explicit variant of [`Self::refresh_scope`], including failed sources.
    async fn refresh_scope_explicit(
        &self,
        runtime: &RuntimeRegistry,
        scope: &crate::catalog_scope::CatalogScope,
    ) -> Result<bool, CoreError> {
        self.refresh_scope(runtime, scope).await
    }

    /// Bring `scope`'s overlay up to date before it is bound: publish (via
    /// [`RuntimeRegistry::publish_scope`] under `scope.key()`) or drop the
    /// overlay when the scope's inputs changed. Called for every scope,
    /// `Global` and `Directory` included; an implementor that loads no tier
    /// for a scope returns `Ok(false)`. The engine may drop an idle overlay
    /// at any time (cache limits); the next call must then republish it.
    ///
    /// # Errors
    /// Report source failures while retaining each source’s last publication.
    /// Binds log these failures and use the retained catalog.
    async fn refresh_scope(
        &self,
        runtime: &RuntimeRegistry,
        scope: &crate::catalog_scope::CatalogScope,
    ) -> Result<bool, CoreError> {
        let _ = (runtime, scope);
        Ok(false)
    }

    /// The sources the last refreshes skipped for `scope`, one line each in
    /// load order (`installed bundle <id>: <error>`, then `project bundle
    /// <dir>: <error>`).
    async fn diagnostics(&self, scope: &crate::catalog_scope::CatalogScope) -> Vec<String> {
        let _ = scope;
        Vec::new()
    }
}
