#![allow(clippy::unwrap_used)]

use super::*;
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::time::Duration;

use crate::{CatalogScope, ScopeOverlay};
use futures::future::BoxFuture;

thread_local! {
    static HOLD: Cell<Option<Duration>> = const { Cell::new(None) };
    static ADMITTING: RefCell<Option<std::sync::mpsc::SyncSender<()>>> = const { RefCell::new(None) };
}

pub(super) fn notify_admission_attempt(gate: &RwLock<()>) {
    if let Some(resume) = ADMITTING.take() {
        assert!(matches!(
            gate.try_read(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        resume.send(()).unwrap();
    }
}

pub(super) struct HoldTimer(Option<Instant>);

impl HoldTimer {
    pub(super) fn start() -> Self {
        Self(HOLD.get().map(|_| Instant::now()))
    }
}

impl Drop for HoldTimer {
    fn drop(&mut self) {
        if let Some(start) = self.0 {
            HOLD.set(Some(HOLD.get().unwrap() + start.elapsed()));
        }
    }
}

#[tokio::test]
#[ignore = "serial release measurement"]
async fn read_in_code_scope_eviction() {
    let engine = crate::engine::read_in_code_tests::engine().await;
    let runtime = engine.runtime_registry();
    let scope = CatalogScope::Directory("benchmark-bind".into());
    const BINDS: u32 = 10_000;
    for sample in 0..5 {
        for (count, one_pop) in [(32, false), (1000, false), (32, true), (1000, true)] {
            engine.set_catalog_scope_cache_config(CatalogScopeCacheConfig {
                max_directory_scopes: count + 1,
                ..Default::default()
            });
            // Seed half pinned and half idle, excluding the scope used for the bind.
            let keys: Vec<_> = (0..count)
                .map(|i| ScopeKey::Directory(format!("resident-{i}").into()))
                .collect();
            let pins: Vec<_> = keys[..count / 2]
                .iter()
                .map(|key| runtime.pin_catalog_scope(key.clone()).unwrap())
                .collect();
            for key in &keys[count / 2..] {
                drop(runtime.pin_catalog_scope(key.clone()));
            }
            // Keep the fixture cardinality fixed by replacing one idle entry
            // outside the measured section whenever the bind pops a victim.
            let overflow = ScopeKey::Directory("insert-idle".into());
            let mut idle = keys[count / 2..].to_vec();
            idle.insert(0, overflow);
            drop(
                engine
                    .bind_scope_runtime(&scope, Path::new(""))
                    .await
                    .unwrap(),
            );
            HOLD.set(Some(Duration::ZERO));
            for i in 0..BINDS {
                if one_pop {
                    drop(runtime.pin_catalog_scope(idle[i as usize % idle.len()].clone()));
                }
                drop(
                    engine
                        .bind_scope_runtime(&scope, Path::new(""))
                        .await
                        .unwrap(),
                );
            }
            let hold = HOLD.take().unwrap().as_secs_f64() * 1e9 / f64::from(BINDS);
            println!("eviction sample={sample} scopes={count} one_pop={one_pop} hold_ns={hold:.2}");
            drop(pins);
            engine.set_catalog_scope_cache_config(CatalogScopeCacheConfig {
                idle_ttl: Duration::ZERO,
                ..Default::default()
            });
            engine.sweep_catalog_scopes();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_bindings_and_background_work_survive_eviction_across_1000_sessions() {
    const SESSIONS: usize = 1000;
    let engine = crate::engine::read_in_code_tests::engine().await;
    let runtime = engine.runtime_registry();
    let overlay = ScopeOverlay::new(runtime.base_catalog());
    let mut sessions = Vec::with_capacity(SESSIONS);
    for i in 0..SESSIONS {
        let workdir = format!("/scope-stress/{i}");
        let session = engine
            .create(crate::engine::CreateSession {
                parent: None,
                agent: hya_native_v3_wire::domain::AgentName::new("resident"),
                model: hya_native_v3_wire::domain::ModelRef::new("offline"),
                workdir: workdir.clone(),
                project: None,
                kind: hya_native_v3_wire::domain::SessionKind::Temporary,
            })
            .await
            .unwrap();
        let key = ScopeKey::Directory(workdir.into());
        runtime.publish_scope(key.clone(), overlay.clone()).unwrap();
        sessions.push((session, key));
    }
    let ready = Arc::new(tokio::sync::Barrier::new(SESSIONS + 1));
    let finish = tokio_util::sync::CancellationToken::new();
    let mut tasks = tokio::task::JoinSet::new();
    for (i, (session, key)) in sessions.iter().cloned().enumerate() {
        let engine = engine.clone();
        let ready = Arc::clone(&ready);
        let finish = finish.clone();
        tasks.spawn(async move {
            let ScopeKey::Directory(workdir) = &key else {
                unreachable!()
            };
            let binding = engine.bind_session_runtime(session, workdir).await.unwrap();
            let (binding, active_work) = if i % 2 == 0 {
                (
                    None,
                    engine.runtime_registry().pin_catalog_scope(key.clone()),
                )
            } else {
                (Some(binding), None)
            };
            ready.wait().await;
            finish.cancelled().await;
            assert!(engine.runtime_registry().scope_overlay(&key).is_some());
            drop((binding, active_work));
        });
    }
    tokio::time::timeout(Duration::from_secs(30), ready.wait())
        .await
        .unwrap();
    engine.set_catalog_scope_cache_config(CatalogScopeCacheConfig {
        max_directory_scopes: 32,
        idle_ttl: Duration::ZERO,
        ..Default::default()
    });
    let mut churn = tokio::task::JoinSet::new();
    for i in 0..64 {
        let engine = engine.clone();
        let overlay = overlay.clone();
        churn.spawn(async move {
            let scope = CatalogScope::Directory(format!("/scope-churn/{i}").into());
            let binding = engine
                .bind_scope_runtime(&scope, Path::new(""))
                .await
                .unwrap();
            engine
                .runtime_registry()
                .publish_scope(scope.key(), overlay)
                .unwrap();
            drop(binding);
            engine.sweep_catalog_scopes();
        });
    }
    while let Some(result) = churn.join_next().await {
        result.unwrap();
    }
    assert_eq!(runtime.scope_keys().len(), SESSIONS);
    finish.cancel();
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
    engine.sweep_catalog_scopes();
    assert!(runtime.scope_keys().is_empty());
}

#[tokio::test]
async fn silent_service_protects_idle_scope_before_watcher_discovery() {
    use crate::engine::CreateSession;
    use hya_native_v3_wire::domain::{AgentName, ModelRef, SessionId, SessionKind};
    use hya_tool::host_runtime::{HostError, HostRuntime, NativeService, ServiceHealth};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio_util::sync::CancellationToken;

    struct SilentService {
        session: SessionId,
        busy: AtomicBool,
        idle: CancellationToken,
    }
    impl NativeService for SilentService {
        fn id(&self) -> &str {
            "silent-scope-test"
        }

        fn start<'a>(&'a self, _: Arc<dyn HostRuntime>) -> BoxFuture<'a, Result<(), HostError>> {
            Box::pin(async move { Ok(()) })
        }

        fn stop<'a>(&'a self) -> BoxFuture<'a, Result<(), HostError>> {
            Box::pin(async move { Ok(()) })
        }

        fn health<'a>(&'a self) -> BoxFuture<'a, ServiceHealth> {
            Box::pin(async move { ServiceHealth::healthy("ready") })
        }

        fn is_session_busy(&self, session: SessionId) -> bool {
            session == self.session && self.busy.load(Ordering::Acquire)
        }

        fn wait_session_idle<'a>(&'a self, _: SessionId) -> BoxFuture<'a, Result<(), HostError>> {
            Box::pin(async move {
                self.idle.cancelled().await;
                Ok(())
            })
        }
    }

    let engine = crate::engine::read_in_code_tests::engine().await;
    let runtime = engine.runtime_registry();
    let workdir = Path::new("/silent-service-scope");
    let key = ScopeKey::Directory(workdir.into());
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: AgentName::new("resident"),
            model: ModelRef::new("offline"),
            workdir: workdir.to_string_lossy().into_owned(),
            project: None,
            kind: SessionKind::Temporary,
        })
        .await
        .unwrap();
    runtime
        .publish_scope(key.clone(), ScopeOverlay::new(runtime.base_catalog()))
        .unwrap();
    let service = Arc::new(SilentService {
        session,
        busy: AtomicBool::new(false),
        idle: CancellationToken::new(),
    });
    engine.register_native_services(vec![service.clone()]);
    assert!(!engine.has_active_service_work(session));
    engine.set_catalog_scope_cache_config(CatalogScopeCacheConfig {
        idle_ttl: Duration::ZERO,
        ..Default::default()
    });

    // No watcher runs in this fixture. The sweep must discover the busy
    // session on the victim's own scope after its binding went idle.
    service.busy.store(true, Ordering::Release);
    engine.sweep_catalog_scopes();
    assert!(engine.has_active_service_work(session));
    assert!(runtime.scope_overlay(&key).is_some());

    service.busy.store(false, Ordering::Release);
    service.idle.cancel();
    tokio::time::timeout(Duration::from_secs(3), async {
        while runtime.scope_overlay(&key).is_some() {
            tokio::task::yield_now().await;
            engine.sweep_catalog_scopes();
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_admission_waits_for_false_probe_and_rebuilds_scope_before_work() {
    use crate::RuntimeRegistry;
    use crate::engine::{CreateSession, RuntimeCatalogRefresh};
    use hya_core::CoreError;
    use hya_native_v3_wire::domain::{SessionId, SessionKind};
    use hya_tool::host_runtime::{HostError, HostRuntime, NativeService, ServiceHealth};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    struct Refresh;
    impl RuntimeCatalogRefresh for Refresh {
        fn refresh_if_changed<'a>(
            &'a self,
            _: &'a RuntimeRegistry,
        ) -> BoxFuture<'a, Result<bool, CoreError>> {
            Box::pin(async move { Ok(false) })
        }

        fn refresh_scope<'a>(
            &'a self,
            runtime: &'a RuntimeRegistry,
            scope: &'a CatalogScope,
        ) -> BoxFuture<'a, Result<bool, CoreError>> {
            Box::pin(async move {
                if runtime.scope_overlay(&scope.key()).is_some() {
                    return Ok(false);
                }
                runtime
                    .publish_scope(scope.key(), ScopeOverlay::new(runtime.base_catalog()))
                    .map_err(CoreError::runtime_refresh)?;
                Ok(true)
            })
        }
    }

    struct Service {
        session: SessionId,
        busy: AtomicBool,
        pause: Mutex<Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>>,
    }
    impl NativeService for Service {
        fn id(&self) -> &str {
            "scope-admission-race"
        }
        fn start<'a>(&'a self, _: Arc<dyn HostRuntime>) -> BoxFuture<'a, Result<(), HostError>> {
            Box::pin(async move { Ok(()) })
        }
        fn stop<'a>(&'a self) -> BoxFuture<'a, Result<(), HostError>> {
            Box::pin(async move { Ok(()) })
        }
        fn health<'a>(&'a self) -> BoxFuture<'a, ServiceHealth> {
            Box::pin(async move { ServiceHealth::healthy("ready") })
        }

        fn is_session_busy(&self, session: SessionId) -> bool {
            if session != self.session {
                return false;
            }
            let sampled = self.busy.load(Ordering::Acquire);
            let pause = self.pause.lock().unwrap().take();
            if let Some((sampled_false, resume)) = pause {
                assert!(!sampled);
                sampled_false.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            sampled
        }
    }

    let engine = crate::engine::read_in_code_tests::engine()
        .await
        .with_catalog_refresh(Arc::new(Refresh));
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: "resident".into(),
            model: "offline".into(),
            workdir: "/scope-admission-race".into(),
            project: None,
            kind: SessionKind::Temporary,
        })
        .await
        .unwrap();
    let key = ScopeKey::Directory("/scope-admission-race".into());
    let registry = engine.runtime_registry();
    let old = registry.scope_overlay(&key).unwrap();
    engine.set_catalog_scope_cache_config(CatalogScopeCacheConfig {
        idle_ttl: Duration::ZERO,
        ..Default::default()
    });
    let (sampled_tx, sampled_rx) = mpsc::sync_channel(1);
    let (resume_tx, resume_rx) = mpsc::sync_channel(1);
    let service = Arc::new(Service {
        session,
        busy: AtomicBool::new(false),
        pause: Mutex::new(Some((sampled_tx, resume_rx))),
    });
    engine.register_native_services(vec![service.clone()]);

    let admission = std::thread::spawn({
        let runtime = tokio::runtime::Handle::current();
        let engine = engine.clone();
        let registry = registry.clone();
        let service = service.clone();
        move || {
            sampled_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            runtime.block_on(async {
                assert!(!service.busy.load(Ordering::Acquire));
                ADMITTING.set(Some(resume_tx));
                let lease = engine.admit_session_scope_work(session).await.unwrap();
                assert!(
                    registry
                        .scope_overlay(&lease.binding().scope().key())
                        .is_some()
                );
                service.busy.store(true, Ordering::Release);
                lease
            })
        }
    });
    engine.sweep_catalog_scopes();
    let lease = admission.join().unwrap();
    assert!(engine.has_active_service_work(session));
    assert!(service.busy.load(Ordering::Acquire));
    assert!(!Arc::ptr_eq(&old, &registry.scope_overlay(&key).unwrap()));
    engine.sweep_catalog_scopes();
    assert!(registry.scope_overlay(&key).is_some());

    assert!(engine.cancel_service_work(session).await);
    assert!(lease.cancellation().is_cancelled());
    service.busy.store(false, Ordering::Release);
    let mut idle = std::pin::pin!(engine.wait_service_work_idle(session));
    assert!(futures::poll!(idle.as_mut()).is_pending());
    drop(lease);
    idle.await.unwrap();
    assert!(!engine.has_active_service_work(session));
    engine.sweep_catalog_scopes();
    assert!(registry.scope_overlay(&key).is_none());
}
