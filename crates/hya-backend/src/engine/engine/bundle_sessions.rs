use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hya_native_v3_wire::domain::SessionId;

use super::SessionEngine;
use crate::core::CoreError;
use crate::engine::runtime_registry::BundleSelection;

pub(crate) const DEFAULT_IDLE_SECS: u64 = 3600;

#[derive(Default)]
pub(super) struct BundleSessions(Mutex<Sessions>);

#[derive(Default)]
struct Sessions {
    lineage: HashMap<SessionId, SessionId>,
    roots: HashMap<SessionId, Root>,
}

struct Root {
    pin: Option<Arc<BundleSelection>>,
    pending: bool,
    active: usize,
    quiescent_since: Instant,
    admission: Option<Admission>,
}

struct Admission {
    pending: bool,
    idle: Option<Duration>,
}

impl Default for Root {
    fn default() -> Self {
        Self {
            pin: None,
            pending: false,
            active: 0,
            quiescent_since: Instant::now(),
            admission: None,
        }
    }
}

impl BundleSessions {
    fn lock(&self) -> MutexGuard<'_, Sessions> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn known_root(&self, session: SessionId) -> Option<SessionId> {
        self.lock().lineage.get(&session).copied()
    }

    pub(super) fn register(&self, session: SessionId, root: SessionId) {
        self.lock().lineage.insert(session, root);
    }

    pub(super) fn forget(&self, sessions: &[SessionId]) {
        let mut state = self.lock();
        let removed = sessions
            .iter()
            .filter_map(|session| {
                state.lineage.remove(session);
                state.roots.remove(session)
            })
            .collect::<Vec<_>>();
        drop(state);
        drop(removed);
    }

    pub(super) fn start(self: &Arc<Self>, session: SessionId, turn: bool) -> BundleWork {
        let mut state = self.lock();
        let root = state.lineage.get(&session).copied().unwrap_or(session);
        let root_turn = turn && session == root;
        let entry = state.roots.entry(root).or_default();
        if root_turn {
            entry.admission = Some(Admission {
                pending: std::mem::take(&mut entry.pending),
                idle: (entry.active == 0).then(|| entry.quiescent_since.elapsed()),
            });
        }
        entry.active += 1;
        BundleWork {
            sessions: Arc::clone(self),
            root,
            root_turn,
        }
    }

    pub(super) fn pin(&self, root: SessionId) -> Option<Arc<BundleSelection>> {
        self.lock().roots.get(&root)?.pin.clone()
    }

    pub(super) fn select(
        &self,
        root: SessionId,
        root_turn: bool,
        idle_threshold: Duration,
        latest: impl FnOnce() -> BundleSelection,
    ) -> Arc<BundleSelection> {
        let mut state = self.lock();
        let entry = state.roots.entry(root).or_default();
        let rotate = root_turn
            && entry.admission.take().is_some_and(|admission| {
                admission.pending || admission.idle.is_some_and(|idle| idle > idle_threshold)
            });
        if !rotate && let Some(pin) = &entry.pin {
            return Arc::clone(pin);
        }
        let pin = Arc::new(latest());
        let retired = entry.pin.replace(Arc::clone(&pin));
        drop(state);
        drop(retired);
        pin
    }

    pub(super) fn request_reload(
        &self,
        root: SessionId,
        latest: impl FnOnce() -> BundleSelection,
    ) -> bool {
        let mut state = self.lock();
        let entry = state.roots.entry(root).or_default();
        if entry.active == 0 {
            let retired = entry.pin.replace(Arc::new(latest()));
            entry.pending = false;
            drop(state);
            drop(retired);
            true
        } else {
            entry.pending = true;
            false
        }
    }
}

/// The root stays busy until the last holder of each turn, scope-work or
/// service lease releases its activity.
pub(crate) struct BundleWork {
    sessions: Arc<BundleSessions>,
    root: SessionId,
    root_turn: bool,
}

impl Drop for BundleWork {
    fn drop(&mut self) {
        let mut state = self.sessions.lock();
        if let Some(entry) = state.roots.get_mut(&self.root) {
            if self.root_turn
                && let Some(admission) = entry.admission.take()
            {
                entry.pending |= admission.pending;
            }
            entry.active -= 1;
            if entry.active == 0 {
                entry.quiescent_since = Instant::now();
            }
        }
    }
}

impl SessionEngine {
    pub(super) async fn bundle_root(&self, session: SessionId) -> Result<SessionId, CoreError> {
        if let Some(root) = self.turn_gate.bundle_sessions.known_root(session) {
            return Ok(root);
        }
        let (root, _) = self.session_lineage(session).await?;
        self.turn_gate.bundle_sessions.register(session, root);
        Ok(root)
    }

    /// The configured idle interval for stateless bundle activation.
    #[must_use]
    pub(crate) fn bundle_session_idle_secs(&self) -> u64 {
        self.bundle_session_idle.as_secs()
    }

    /// Set how long a session tree must remain quiescent before its next root
    /// turn activates the currently published stateless bundles.
    #[must_use]
    pub(crate) fn with_bundle_session_idle(mut self, idle: Duration) -> Self {
        self.bundle_session_idle = idle;
        self
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use hya_bundle::{Bundle, BundleCatalog};
    use hya_native_v3_wire::domain::{AgentName, ModelRef, SessionKind};
    use hya_tool::{PermissionPlane, PermissionRules, ToolRegistry};

    use super::*;
    use crate::engine::CreateSession;
    use crate::engine::runtime_registry::BundleSourceIdentity;
    use crate::engine::{
        AgentCatalog, EventBus, RuntimeRegistry, RuntimeSource, RuntimeSourceId, RuntimeSourceKind,
        TurnBinding,
    };

    const STATELESS: &str = "hya/core-unit-tests-resident";
    const STATEFUL: &str = "hya/core-unit-tests-reviewer";

    fn catalog(version: u8) -> Arc<AgentCatalog> {
        let runtime = crate::engine::test_support::runtime(ToolRegistry::default());
        let mut bundles = runtime
            .base_catalog()
            .bundles()
            .bundles()
            .iter()
            .map(|bundle| Bundle::clone(bundle))
            .collect::<Vec<_>>();
        for bundle in &mut bundles {
            if [STATELESS, STATEFUL].contains(&bundle.identity.id.as_str()) {
                bundle.identity.version = format!("{version}.0.0");
                bundle.digest = bundle.identity.version.clone();
            }
        }
        Arc::new(
            AgentCatalog::new(Arc::new(BundleCatalog::from_prepared(&bundles).unwrap())).unwrap(),
        )
    }

    fn publish(runtime: &RuntimeRegistry, version: u8) {
        runtime
            .refresh(|candidate| {
                candidate.replace_catalog(catalog(version));
                candidate.replace_sources_of_kind(
                    RuntimeSourceKind::Bundle,
                    [STATELESS, STATEFUL]
                        .into_iter()
                        .map(|id| {
                            RuntimeSource::new(
                                RuntimeSourceId::bundle(id),
                                [version; 32],
                                Arc::new(()),
                                vec![],
                            )
                            .with_stateful(id == STATEFUL)
                        })
                        .collect(),
                )
            })
            .unwrap();
    }

    async fn engine() -> SessionEngine {
        let registry = RuntimeRegistry::new(ToolRegistry::default(), catalog(1))
            .with_skill_discovery(crate::engine::skill_catalog::discover_native, Vec::new);
        publish(&registry, 1);
        SessionEngine::new(
            hya_store::SessionStore::connect_memory().await.unwrap(),
            Arc::new(hya_provider::ProviderRouter::new()),
            Arc::new(registry),
            PermissionPlane::new(PermissionRules::default()).0,
            EventBus::default(),
        )
    }

    async fn create(
        engine: &SessionEngine,
        parent: Option<SessionId>,
        workdir: &std::path::Path,
    ) -> SessionId {
        engine
            .create(CreateSession {
                parent,
                agent: AgentName::new("resident"),
                model: ModelRef::new("offline"),
                workdir: workdir.to_str().unwrap().to_owned(),
                project: None,
                kind: SessionKind::Temporary,
            })
            .await
            .unwrap()
    }

    fn versions(binding: &TurnBinding, stateless: u8, stateful: u8) {
        for (agent, id, version) in [
            ("resident", STATELESS, stateless),
            ("reviewer", STATEFUL, stateful),
        ] {
            let bundle = binding
                .bundle_catalog()
                .bundles()
                .iter()
                .find(|bundle| bundle.identity().id == id)
                .unwrap();
            assert_eq!(bundle.identity().version, format!("{version}.0.0"));
            assert!(matches!(
                binding.sidecar_source_identity(agent),
                Some((_, BundleSourceIdentity::Runtime(fingerprint))) if fingerprint == [version; 32]
            ));
        }
    }

    #[tokio::test]
    async fn bundle_pin_retains_stateless_sources_while_current_stateful_sources_and_skills_flow() {
        let engine = engine().await;
        let home = tempfile::tempdir().unwrap();
        let root = create(&engine, None, home.path()).await;
        let child = create(&engine, Some(root), home.path()).await;

        publish(&engine.runtime, 2);
        let new = create(&engine, None, home.path()).await;
        let lease = engine.try_begin_session_turn(new).await.unwrap();
        versions(&engine.prepare_turn_runtime(&lease).await.unwrap(), 2, 2);
        drop(lease);

        let skill = home.path().join(".hya/skills/session-pin-fixture");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: session-pin-fixture\ndescription: Added while pinned\n---\nSkill contents.",
        )
        .unwrap();
        let lease = engine.try_begin_session_turn(root).await.unwrap();
        let binding = engine.prepare_turn_runtime(&lease).await.unwrap();
        versions(&binding, 1, 2);
        assert!(
            binding
                .skills()
                .iter()
                .any(|skill| skill.name == "session-pin-fixture")
        );

        let child_lease = engine.try_begin_session_turn(child).await.unwrap();
        versions(
            &engine.prepare_turn_runtime(&child_lease).await.unwrap(),
            1,
            2,
        );

        publish(&engine.runtime, 3);
        let projection = engine.read_projection_shared(root).await.unwrap();
        let rebinding = engine
            .rebind_round_catalog(
                &binding,
                &mut None,
                &projection,
                &engine.provider_router(),
                false,
            )
            .await
            .unwrap()
            .unwrap();
        versions(&rebinding, 1, 2);

        engine.refresh_session_bundles(child).await.unwrap();
        drop(lease);
        // A pending reload is consumed by the next root turn, never by a read.
        versions(&engine.acquire_session_catalog(root).await.unwrap(), 1, 3);
        let lease = engine.try_begin_session_turn(root).await.unwrap();
        versions(&engine.prepare_turn_runtime(&lease).await.unwrap(), 3, 3);
        versions(&engine.active_turn_binding(child).unwrap(), 1, 2);
        drop(child_lease);
        drop(lease);

        publish(&engine.runtime, 4);
        engine.refresh_session_bundles(child).await.unwrap();
        versions(&engine.acquire_session_catalog(root).await.unwrap(), 4, 4);
    }

    struct NamedHook(&'static str);

    impl crate::engine::hooks::NativeHook for NamedHook {
        fn id(&self) -> &str {
            self.0
        }

        fn hook_points(&self) -> &[crate::engine::hooks::HookPoint] {
            &[]
        }
    }

    #[tokio::test]
    async fn bundle_pin_owns_captured_hooks_across_other_binds_and_scope_eviction() {
        let engine = engine().await;
        let directory = tempfile::tempdir().unwrap();
        let base = engine.runtime.base_catalog();
        let mut bundles = base
            .bundles()
            .bundles()
            .iter()
            .map(|bundle| Bundle::clone(bundle))
            .collect::<Vec<_>>();
        let mut plugin = bundles
            .iter()
            .find(|bundle| bundle.identity().id == STATELESS)
            .unwrap()
            .clone();
        plugin.identity.id = "acme/hooks".to_owned();
        plugin.agents.clear();
        bundles.push(plugin);
        engine
            .runtime
            .refresh(|candidate| {
                candidate.replace_catalog(Arc::new(
                    AgentCatalog::new(Arc::new(BundleCatalog::from_prepared(&bundles).unwrap()))
                        .unwrap(),
                ));
                Ok(())
            })
            .unwrap();

        let install_hook = |version, name| {
            engine
                .runtime
                .refresh(|candidate| {
                    candidate.upsert_sources(vec![
                        RuntimeSource::new(
                            RuntimeSourceId::bundle("acme/hooks"),
                            [version; 32],
                            Arc::new(()),
                            vec![],
                        )
                        .with_hooks(Arc::new(NamedHook(name))),
                    ])
                })
                .unwrap();
        };
        let captured_id = |session| {
            engine.captured_session_hooks(session).unwrap().0.entries()[0]
                .hook()
                .id()
                .to_owned()
        };
        install_hook(1, "old");
        let root = create(&engine, None, directory.path()).await;
        install_hook(2, "new");
        let other = create(&engine, None, directory.path()).await;
        assert_eq!(captured_id(other), "new");
        assert_eq!(captured_id(root), "old");

        let scope = engine.catalog_scope_for_session(root).await.unwrap();
        engine
            .runtime
            .publish_scope(
                scope.key(),
                crate::engine::ScopeOverlay::new(engine.runtime.base_catalog()),
            )
            .unwrap();
        engine.set_catalog_scope_cache_config(crate::engine::CatalogScopeCacheConfig {
            idle_ttl: Duration::ZERO,
            ..Default::default()
        });
        engine.sweep_catalog_scopes();
        assert!(engine.runtime.scope_overlay(&scope.key()).is_none());
        assert_eq!(captured_id(root), "old");
        engine.release_scope_session_hooks(&scope.key());
        assert!(engine.captured_session_hooks(root).is_none());
        engine.refresh_session_bundles(root).await.unwrap();
        assert_eq!(captured_id(root), "new");
        install_hook(2, "restarted");
        engine.acquire_session_catalog(root).await.unwrap();
        assert_eq!(captured_id(root), "new");
    }

    #[tokio::test]
    async fn bundle_pin_idle_starts_after_the_last_child_turn_scoped_work_and_service_lease() {
        let engine = engine()
            .await
            .with_bundle_session_idle(Duration::from_secs(60));
        let root = create(&engine, None, std::path::Path::new(".")).await;
        let child = create(&engine, Some(root), std::path::Path::new(".")).await;
        let child_turn = engine.try_begin_session_turn(child).await.unwrap();
        let scope_work = engine.admit_session_scope_work(child).await.unwrap();
        let service = engine.acquire_service_lease(child).await.unwrap();
        publish(&engine.runtime, 2);
        let mark_elapsed = || {
            engine
                .turn_gate
                .bundle_sessions
                .lock()
                .roots
                .get_mut(&root)
                .unwrap()
                .quiescent_since = Instant::now() - Duration::from_secs(61);
        };
        mark_elapsed();

        drop(child_turn);
        drop(scope_work);
        let turn = engine.try_begin_session_turn(root).await.unwrap();
        versions(&engine.prepare_turn_runtime(&turn).await.unwrap(), 1, 2);
        drop(turn);
        mark_elapsed();
        drop(service);
        let turn = engine.try_begin_session_turn(root).await.unwrap();
        versions(&engine.prepare_turn_runtime(&turn).await.unwrap(), 1, 2);
        drop(turn);

        mark_elapsed();
        let projection = engine.read_projection_shared(root).await.unwrap();
        assert!(
            engine
                .session_bundles_outdated(root, &projection)
                .await
                .unwrap()
        );
        versions(&engine.acquire_session_catalog(root).await.unwrap(), 1, 2);
        let turn = engine.try_begin_session_turn(root).await.unwrap();
        versions(&engine.prepare_turn_runtime(&turn).await.unwrap(), 2, 2);
        assert!(
            !engine
                .session_bundles_outdated(root, &projection)
                .await
                .unwrap()
        );
    }
}
