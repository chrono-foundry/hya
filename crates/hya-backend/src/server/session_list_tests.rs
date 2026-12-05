use super::*;

use std::time::Duration;

use crate::engine::TurnLease;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use hya_native_v3_wire::domain::{Event, SessionKind};
use tower::ServiceExt as _;

use crate::server::AppState;
use crate::server::v2::events::fanout_tests::{state, state_with_store};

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
    let st = app.server_state();
    assert!(!project_busy(&st, project).await.ok().unwrap());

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

    // Repeat the edge pair with 999 other sessions held busy. No assistant
    // event exists, as with errors before the engine starts an assistant.
    let mut notices = st.session_list.subscribe();
    for _ in 0..3 {
        let lease = app.engine.try_begin_turn(last).unwrap();
        assert_eq!(
            next_notice(&mut notices).await,
            SessionListNotice::Busy {
                session: last,
                busy: true
            }
        );
        drop(lease);
        assert_eq!(
            next_notice(&mut notices).await,
            SessionListNotice::Busy {
                session: last,
                busy: false
            }
        );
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
    let (finish, reads) = oneshot::channel();
    st.busy_updates.send(BusyUpdate::Finish(finish)).unwrap();
    let reads = reads.await.unwrap();
    assert_eq!(reads, 0);
    println!("1000 concurrent sessions: {reads} projection reads");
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
    use crate::core_kernel::CoreError;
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
    let app = AppState::builder(engine, base.agent.clone()).build();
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
    let store =
        crate::store::SessionStore::connect_with_write_timeout(path, Duration::from_secs(10))
            .await
            .unwrap();
    let blocker = crate::store::SessionStore::connect(path).await.unwrap();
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
        crate::store::ExitDrainReport::Clean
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
