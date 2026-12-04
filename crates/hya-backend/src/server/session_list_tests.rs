use super::*;

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use crate::engine::TurnLease;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use hya_native_v3_wire::domain::{Envelope, Event, EventSeq, SessionKind};
use hya_tool::host_runtime::{HostError, HostRuntime, NativeService, ServiceHealth};
use tokio::sync::Notify;
use tower::ServiceExt as _;

use crate::server::AppState;
use crate::server::v2::events::fanout_tests::{state, state_with_store};

#[derive(Default)]
struct ServiceWork {
    active: Mutex<HashSet<SessionId>>,
    checks: AtomicUsize,
    wake_checks: AtomicUsize,
    waits: AtomicUsize,
    parked: Mutex<HashSet<SessionId>>,
    idle: Mutex<HashMap<SessionId, Arc<Notify>>>,
    shared_idle: Option<Notify>,
    waiting: Notify,
}

struct Parked<'a> {
    work: &'a ServiceWork,
    session: SessionId,
}

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        self.work.parked.lock().unwrap().remove(&self.session);
    }
}

#[async_trait::async_trait]
impl NativeService for ServiceWork {
    fn id(&self) -> &str {
        "busy-test"
    }

    async fn start(&self, _: Arc<dyn HostRuntime>) -> Result<(), HostError> {
        Ok(())
    }

    async fn stop(&self) -> Result<(), HostError> {
        Ok(())
    }

    async fn health(&self) -> ServiceHealth {
        ServiceHealth::healthy("running")
    }

    fn is_session_busy(&self, session: SessionId) -> bool {
        self.checks.fetch_add(1, Relaxed);
        self.active.lock().unwrap().contains(&session)
    }

    fn cancel_session(&self, session: SessionId) -> bool {
        let active = self.active.lock().unwrap().remove(&session);
        if let Some(notify) = &self.shared_idle {
            notify.notify_waiters();
        } else if let Some(notify) = self.idle.lock().unwrap().get(&session) {
            notify.notify_waiters();
        }
        active
    }

    async fn wait_session_idle(&self, session: SessionId) -> Result<(), HostError> {
        self.waits.fetch_add(1, Relaxed);
        self.parked.lock().unwrap().insert(session);
        let _parked = Parked {
            work: self,
            session,
        };
        let per_session;
        let notify = if let Some(notify) = &self.shared_idle {
            notify
        } else {
            per_session = self
                .idle
                .lock()
                .unwrap()
                .entry(session)
                .or_default()
                .clone();
            &per_session
        };
        self.waiting.notify_one();
        loop {
            let idle = notify.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if !self.active.lock().unwrap().contains(&session) {
                return Ok(());
            }
            idle.await;
            self.wake_checks.fetch_add(1, Relaxed);
        }
    }
}

fn created(app: &AppState, session: SessionId, project: ProjectId) -> Event {
    Event::SessionCreated {
        session,
        parent: None,
        agent: app.agent.name.clone(),
        model: app.agent.model.clone(),
        workdir: app.agent.workdir.display().to_string(),
        project: Some(project),
        kind: SessionKind::Project,
    }
}

async fn next_notice(notices: &mut broadcast::Receiver<SessionListNotice>) -> SessionListNotice {
    tokio::time::timeout(Duration::from_secs(5), notices.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_tracker_constant_work_at_1000_concurrent_sessions() {
    let app = state().await;
    let project = ProjectId::new();
    let sessions: Vec<_> = (0..1000).map(|_| SessionId::new()).collect();
    let last = sessions[999];
    let store = app.engine.store();
    store
        .append_events_batch(
            sessions
                .iter()
                .map(|&id| (id, created(&app, id, project)))
                .collect(),
        )
        .await
        .unwrap();
    let service = Arc::new(ServiceWork::default());
    app.engine.register_native_services(vec![service.clone()]);
    let st = app.server_state();
    assert!(!project_busy(&st, project).await.ok().unwrap());
    assert_eq!(
        service.checks.load(Relaxed),
        1000,
        "startup checks each existing session once"
    );

    let mut tasks = tokio::task::JoinSet::new();
    for &session in &sessions[..999] {
        let engine = app.engine.clone();
        tasks.spawn(async move { engine.try_begin_turn(session).unwrap() });
    }
    let mut leases: Vec<TurnLease> = Vec::new();
    while let Some(lease) = tasks.join_next().await {
        leases.push(lease.unwrap());
    }
    assert!(project_busy(&st, project).await.ok().unwrap());
    assert_eq!(service.checks.load(Relaxed), 1999);

    // Repeat the edge pair with 999 other sessions held busy. No assistant
    // event exists, as with errors before the engine starts an assistant.
    let mut notices = st.session_list.subscribe();
    for _ in 0..3 {
        let before = service.checks.load(Relaxed);
        let lease = app.engine.try_begin_turn(last).unwrap();
        assert_eq!(
            next_notice(&mut notices).await,
            SessionListNotice::Busy {
                session: last,
                busy: true
            }
        );
        assert_eq!(service.checks.load(Relaxed) - before, 1);
        drop(lease);
        assert_eq!(
            next_notice(&mut notices).await,
            SessionListNotice::Busy {
                session: last,
                busy: false
            }
        );
        assert_eq!(service.checks.load(Relaxed) - before, 2);
        assert!(project_busy(&st, project).await.ok().unwrap());
    }
    let mut releases = tokio::task::JoinSet::new();
    for lease in leases {
        releases.spawn(async move { drop(lease) });
    }
    while let Some(result) = releases.join_next().await {
        result.unwrap();
    }
    assert!(!project_busy(&st, project).await.ok().unwrap());
    assert_eq!(service.checks.load(Relaxed), 3004);
    let (finish, reads) = oneshot::channel();
    st.busy_updates.send(BusyUpdate::Finish(finish)).unwrap();
    let reads = reads.await.unwrap();
    assert_eq!(reads, 0);
    println!(
        "1000 concurrent sessions: 1 check per measured busy/idle edge, 2004 total checks, {reads} projection reads"
    );
    app.shutdown().await;
}

#[tokio::test]
async fn busy_tracker_handles_archive_and_delete_with_active_references() {
    let app = state().await;
    let project = ProjectId::new();
    let session = SessionId::new();
    let router = crate::server::router(app.clone());
    let st = app.server_state();
    let mut notices = st.session_list.subscribe();
    let store = app.engine.store();
    let events = store
        .append_events(session, vec![created(&app, session, project)])
        .await
        .unwrap();
    app.engine.publish_envelopes(events);
    let run = st.start_run(session).unwrap();
    let lease = app.engine.try_begin_turn(session).unwrap();
    assert_eq!(
        next_notice(&mut notices).await,
        SessionListNotice::Busy {
            session,
            busy: true
        }
    );

    // Neither archive operation cancels the overlapping run and turn.
    for archived in [true, false] {
        let response = router
            .clone()
            .oneshot(
                Request::patch(format!("/v2/sessions/{session}"))
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"archived":{archived}}}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(st.is_busy(session));
        assert_eq!(project_busy(&st, project).await.ok().unwrap(), !archived);
    }
    assert!(notices.try_recv().is_err());

    // Dropping one reference cannot end the aggregate busy period.
    drop(run);
    assert!(project_busy(&st, project).await.ok().unwrap());
    assert!(notices.try_recv().is_err());
    assert!(app.engine.delete_session(session).await.unwrap());
    assert_eq!(
        next_notice(&mut notices).await,
        SessionListNotice::Deleted { session }
    );
    assert!(!project_busy(&st, project).await.ok().unwrap());
    drop(lease);
    assert!(!project_busy(&st, project).await.ok().unwrap());
    assert!(notices.try_recv().is_err());
    app.shutdown().await;
}

#[tokio::test]
async fn busy_tracker_waits_once_for_native_work_even_after_bus_lag() {
    let app = state().await;
    let project = ProjectId::new();
    let session = SessionId::new();
    let st = app.server_state();
    let mut notices = st.session_list.subscribe();
    let store = app.engine.store();
    let events = store
        .append_events(session, vec![created(&app, session, project)])
        .await
        .unwrap();
    app.engine.publish_envelopes(events);

    let service = Arc::new(ServiceWork::default());
    app.engine.register_native_services(vec![service.clone()]);
    let emit = || {
        app.engine.bus().publish(Envelope {
            seq: EventSeq(0),
            ts_millis: 0,
            event: Event::Extension {
                session,
                bundle: "test".into(),
                kind: "start".into(),
                payload: serde_json::Value::Null,
            },
        });
    };
    let mut bus = app.engine.bus().subscribe();
    for _ in 0..2 {
        service.active.lock().unwrap().insert(session);
        for _ in 0..=app.engine.bus().capacity() {
            emit();
        }
        assert!(matches!(
            bus.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        assert_eq!(
            next_notice(&mut notices).await,
            SessionListNotice::Busy {
                session,
                busy: true
            }
        );
        assert!(project_busy(&st, project).await.ok().unwrap());
        tokio::time::timeout(Duration::from_secs(5), service.waiting.notified())
            .await
            .unwrap();

        // This service emits no closing bus event.
        assert!(service.cancel_session(session));
        assert_eq!(
            next_notice(&mut notices).await,
            SessionListNotice::Busy {
                session,
                busy: false
            }
        );
        assert!(!project_busy(&st, project).await.ok().unwrap());
    }
    assert_eq!(service.waits.load(Relaxed), 2);
    app.shutdown().await;
}

#[tokio::test]
async fn busy_tracker_seeds_archive_state_and_ignores_older_publication() {
    let app = state().await;
    let project = ProjectId::new();
    let session = SessionId::new();
    let store = app.engine.store();
    let mut history = store
        .append_events(
            session,
            vec![
                created(&app, session, project),
                Event::SessionArchived {
                    session,
                    archived: 1.into(),
                },
            ],
        )
        .await
        .unwrap();
    let archived = history.pop().unwrap();
    let lease = app.engine.try_begin_turn(session).unwrap();
    let st = app.server_state();
    assert!(!project_busy(&st, project).await.ok().unwrap());
    assert!(st.is_busy(session));

    assert!(app.engine.unarchive_session(session).await.unwrap());
    app.engine.publish_envelopes(vec![archived]);
    assert!(project_busy(&st, project).await.ok().unwrap());
    drop(lease);
    assert!(!project_busy(&st, project).await.ok().unwrap());
    app.shutdown().await;
}

#[tokio::test]
async fn busy_tracker_closes_an_engine_turn_that_errors_before_assistant_start() {
    use crate::core::CoreError;
    use crate::engine::{BoundSidecarFactory, SidecarEnvironment, TurnBinding};

    struct FailingSidecar;

    impl SidecarEnvironment for FailingSidecar {
        fn factory_for(
            &self,
            _: &TurnBinding,
            _: &str,
        ) -> Result<Option<Arc<dyn BoundSidecarFactory>>, CoreError> {
            Err(CoreError::Invalid(
                "busy fixture failed before assistant start".into(),
            ))
        }
    }

    let base = state().await;
    let engine = Arc::new(
        (*base.engine)
            .clone()
            .with_sidecar_environment(Arc::new(FailingSidecar)),
    );
    let app = AppState::new(engine, base.agent.clone());
    let project = ProjectId::new();
    let session = SessionId::new();
    let store = app.engine.store();
    store
        .append_events(session, vec![created(&app, session, project)])
        .await
        .unwrap();
    let st = app.server_state();
    let mut notices = st.session_list.subscribe();

    let error = app
        .engine
        .run_turn(
            session,
            &app.agent,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("busy fixture failed before assistant start")
    );
    assert!(
        !store
            .replay(session)
            .await
            .unwrap()
            .iter()
            .any(|entry| matches!(
                entry.event,
                Event::MessageStarted {
                    role: hya_native_v3_wire::domain::Role::Assistant,
                    ..
                }
            ))
    );
    assert_eq!(
        next_notice(&mut notices).await,
        SessionListNotice::Busy {
            session,
            busy: true
        }
    );
    assert_eq!(
        next_notice(&mut notices).await,
        SessionListNotice::Busy {
            session,
            busy: false
        }
    );
    assert!(!project_busy(&st, project).await.ok().unwrap());
    app.shutdown().await;
}

#[tokio::test]
async fn busy_tracker_publishes_archive_after_file_writer_caller_cancels() {
    let dir = crate::server::test_support::tempdir("cancelled-archive");
    let path = dir.join("events.db");
    let path = path.to_str().unwrap();
    let store = hya_store::SessionStore::connect_with_write_timeout(path, Duration::from_secs(10))
        .await
        .unwrap();
    let blocker = hya_store::SessionStore::connect(path).await.unwrap();
    let project = store
        .create_project("busy", &[dir.display().to_string()])
        .await
        .unwrap();
    let app = state_with_store(store.clone());
    let session = SessionId::new();
    store
        .append_events(session, vec![created(&app, session, project.id)])
        .await
        .unwrap();
    let router = crate::server::router(app.clone());
    let st = app.server_state();
    let lease = app.engine.try_begin_turn(session).unwrap();
    assert!(project_busy(&st, project.id).await.ok().unwrap());

    let transaction = blocker.begin_transaction().await.unwrap();
    let archive = tokio::spawn({
        let engine = app.engine.clone();
        async move { engine.archive_session(session).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.write_queue_metrics().unwrap().depth == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!archive.is_finished());
    archive.abort();
    assert!(archive.await.unwrap_err().is_cancelled());
    assert!(!store.write_queue_metrics().unwrap().degraded);
    transaction.rollback().await.unwrap();

    assert!(matches!(
        store.drain_for_exit(Duration::from_secs(5)).await,
        hya_store::ExitDrainReport::Clean
    ));
    let response = router
        .oneshot(
            Request::get(format!("/v2/projects/{}", project.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    let project: hya_api::v2::ProjectInfo = serde_json::from_slice(&body).unwrap();
    assert!(!project.busy);
    assert!(
        st.is_busy(session),
        "the lease still holds the session busy"
    );
    assert!(store.session_placements().await.unwrap()[&session].archived);

    drop(lease);
    app.shutdown().await;
    drop((st, app, store, blocker));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn busy_tracker_seeds_preexisting_native_work() {
    let app = state().await;
    let session = SessionId::new();
    let project = ProjectId::new();
    app.engine
        .store()
        .append_events(session, vec![created(&app, session, project)])
        .await
        .unwrap();
    let service = Arc::new(ServiceWork::default());
    service.active.lock().unwrap().insert(session);
    app.engine.register_native_services(vec![service.clone()]);

    let st = app.server_state();
    assert!(project_busy(&st, project).await.ok().unwrap());
    assert!(st.is_busy(session));
    let mut notices = st.session_list.subscribe();
    assert!(service.cancel_session(session));
    assert_eq!(
        next_notice(&mut notices).await,
        SessionListNotice::Busy {
            session,
            busy: false
        }
    );
    assert!(!project_busy(&st, project).await.ok().unwrap());
    app.shutdown().await;
}

#[tokio::test]
async fn busy_tracker_completes_arbitrary_native_session_without_rotation() {
    assert_native_idle_edge(None, 1).await;
}

#[tokio::test]
async fn busy_tracker_confirms_only_the_completed_session_with_a_shared_notifier() {
    assert_native_idle_edge(Some(Notify::new()), 1000).await;
}

async fn assert_native_idle_edge(shared_idle: Option<Notify>, expected_wake_checks: usize) {
    let app = state().await;
    let sessions: Vec<_> = (0..1000)
        .map(|_| (SessionId::new(), ProjectId::new()))
        .collect();
    app.engine
        .store()
        .append_events_batch(
            sessions
                .iter()
                .map(|&(session, project)| (session, created(&app, session, project)))
                .collect(),
        )
        .await
        .unwrap();
    let service = Arc::new(ServiceWork {
        shared_idle,
        ..Default::default()
    });
    service
        .active
        .lock()
        .unwrap()
        .extend(sessions.iter().map(|&(session, _)| session));
    app.engine.register_native_services(vec![service.clone()]);
    let st = app.server_state();
    tokio::time::timeout(Duration::from_secs(5), async {
        while service.parked.lock().unwrap().len() < sessions.len() {
            service.waiting.notified().await;
        }
    })
    .await
    .unwrap();

    tokio::time::pause();
    let checks = service.checks.load(Relaxed);
    let waits = service.waits.load(Relaxed);
    tokio::time::advance(Duration::from_millis(150)).await;
    assert_eq!(service.checks.load(Relaxed), checks);
    assert_eq!(service.waits.load(Relaxed), waits);
    assert_eq!(service.wake_checks.load(Relaxed), 0);

    let (session, project) = sessions[999];
    let mut notices = st.session_list.subscribe();
    let started = tokio::time::Instant::now();
    let (notice, reads) = tokio::join!(
        async {
            assert!(service.cancel_session(session));
            next_notice(&mut notices).await
        },
        futures::future::join_all(
            sessions[..64]
                .iter()
                .map(|&(_, project)| project_busy(&st, project))
        ),
    );
    assert!(reads.into_iter().all(|result| result.ok() == Some(true)));
    assert_eq!(
        notice,
        SessionListNotice::Busy {
            session,
            busy: false
        }
    );
    assert!(!project_busy(&st, project).await.ok().unwrap());
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(service.checks.load(Relaxed) - checks, 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while service.wake_checks.load(Relaxed) < expected_wake_checks {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(service.wake_checks.load(Relaxed), expected_wake_checks);
    assert_eq!(service.waits.load(Relaxed), waits);
    println!(
        "1000 native sessions, 64 concurrent Project reads: 1 tracker check, {expected_wake_checks} awakened waiter predicate checks, 0 virtual delay, 0 periodic checks in 150 ms"
    );
    app.shutdown().await;
    assert!(service.parked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn busy_tracker_ignores_late_native_probe_after_deletion() {
    let app = state().await;
    let session = SessionId::new();
    let project = ProjectId::new();
    app.engine
        .store()
        .append_events(session, vec![created(&app, session, project)])
        .await
        .unwrap();
    let service = Arc::new(ServiceWork::default());
    service.active.lock().unwrap().insert(session);
    app.engine.register_native_services(vec![service.clone()]);
    let st = app.server_state();
    assert!(project_busy(&st, project).await.ok().unwrap());
    tokio::time::timeout(Duration::from_secs(5), service.waiting.notified())
        .await
        .unwrap();
    let mut notices = st.session_list.subscribe();

    assert!(app.engine.delete_session(session).await.unwrap());
    assert_eq!(
        next_notice(&mut notices).await,
        SessionListNotice::Deleted { session }
    );
    let waits = service.waits.load(Relaxed);
    let checks = service.checks.load(Relaxed);
    app.engine.bus().publish(Envelope {
        seq: EventSeq(0),
        ts_millis: 0,
        event: Event::Extension {
            session,
            bundle: "test".into(),
            kind: "late".into(),
            payload: serde_json::Value::Null,
        },
    });
    assert!(!project_busy(&st, project).await.ok().unwrap());
    tokio::time::timeout(Duration::from_secs(5), async {
        while !service.parked.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(service.waits.load(Relaxed), waits);
    assert_eq!(service.checks.load(Relaxed), checks);
    app.shutdown().await;
}
