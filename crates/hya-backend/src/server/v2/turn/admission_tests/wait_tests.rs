use super::*;
use futures::future::BoxFuture;
use hya_api::v2::turn_client::TurnClient;
use hya_native_v3_wire::domain::Role;
use hya_store::count_projection_reads;
use tokio::sync::Notify;
use tower::ServiceExt as _;

async fn wait(
    st: &ServerState,
    session: SessionId,
    turn: MessageId,
    timeout_ms: u64,
) -> pb::TurnInfo {
    wait_turn(
        State(st.clone()),
        AxumPath((session.to_string(), turn.to_string())),
        Query([("timeoutMs".to_owned(), timeout_ms.to_string())].into()),
    )
    .await
    .map_err(|error| error.message)
    .unwrap()
    .0
}

#[tokio::test]
async fn completion_during_wait_entry_and_after_registration_is_observed() {
    let (app, st, _, session) = fixture().await;
    let prompt = MessageId::new();
    st.engine
        .store()
        .append_events(
            session,
            [
                message(session, prompt, Role::User),
                message(session, MessageId::new(), Role::Assistant),
            ]
            .concat(),
        )
        .await
        .unwrap();

    let run = st.start_run(session).unwrap();
    let completion = run.admitted(prompt);
    let racing = count_projection_reads(wait(&st, session, prompt, 1_000));
    let (live, live_reads) = count_projection_reads(async {
        let parked = wait(&st, session, prompt, 1_000);
        tokio::pin!(parked);
        assert!(futures::poll!(&mut parked).is_pending());
        complete_prompt_turn(
            &st,
            session,
            prompt,
            run,
            completion,
            st.engine.watch_turn_outcomes(session),
            Ok(FinishReason::Stop),
        )
        .await;
        parked.await
    })
    .await;
    assert_eq!(live.state, pb::TurnState::Finished as i32);
    assert!(!st.is_busy(session));
    assert!(st.runs.subscribe_completion(session, prompt).is_none());
    // A replacement reservation can start before its prompt is on the log.
    let next = st.start_run(session).unwrap();
    let (historical, historical_reads) = racing.await;
    assert_eq!(historical, live);
    assert_eq!((live_reads, historical_reads), (0, 1));
    drop(next);
    app.shutdown().await;
}

struct RefuseAfterPrompt {
    entered: Notify,
    resume: Notify,
}

#[async_trait::async_trait]
impl hya_tool::host_runtime::NativeHook for RefuseAfterPrompt {
    fn id(&self) -> &str {
        "refuse-after-prompt"
    }

    fn hook_points(&self) -> &[hya_tool::host_runtime::HookPoint] {
        &[hya_tool::host_runtime::HookPoint::TurnAdmit]
    }

    async fn turn_admit(
        &self,
        _: hya_tool::host_runtime::NativeTurnAdmitInput,
    ) -> Result<hya_tool::host_runtime::NativeTurnAdmitOutcome, hya_tool::host_runtime::HostError>
    {
        self.entered.notify_one();
        self.resume.notified().await;
        Ok(hya_tool::host_runtime::NativeTurnAdmitOutcome::Refuse {
            reason: "refused before starting the assistant".into(),
        })
    }
}

#[tokio::test]
async fn failure_before_assistant_start_is_published_and_replayed() {
    let hook = Arc::new(RefuseAfterPrompt {
        entered: Notify::new(),
        resume: Notify::new(),
    });
    let store = hya_store::SessionStore::connect_memory().await.unwrap();
    let (app, st, agent, parent) = fixture_with_store(store, Some(hook.clone())).await;
    let session = st
        .engine
        .create(CreateSession {
            parent: Some(parent),
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: agent.workdir.to_string_lossy().into_owned(),
            project: None,
            kind: hya_native_v3_wire::domain::SessionKind::Project,
        })
        .await
        .unwrap();
    let prompt = MessageId::new();
    st.engine
        .store()
        .append_events(session, message(session, prompt, Role::User).into())
        .await
        .unwrap();
    let run = st.start_run(session).unwrap();
    let claimed = st
        .engine
        .admit_turn::<crate::core::CoreError>(session, TurnStart::IfIdle, &run.token(), async {
            Ok(Some(prompt))
        })
        .await
        .unwrap()
        .unwrap();
    let completion = run.admitted(prompt);
    let outcomes = st.engine.watch_turn_outcomes(session);
    let producer = async {
        let result = st
            .engine
            .run_admitted_turn(claimed, &agent, run.token(), &[], None, None)
            .await;
        assert!(result.is_err());
        complete_prompt_turn(&st, session, prompt, run, completion, outcomes, result).await;
    };
    let consumer = async {
        hook.entered.notified().await;
        let pending = count_projection_reads(wait(&st, session, prompt, 1_000));
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        hook.resume.notify_one();
        pending.await
    };
    let ((), (live, reads)) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(producer, consumer)
    })
    .await
    .unwrap();
    assert_eq!(reads, 0);
    assert_eq!(live.state, pb::TurnState::Failed as i32);
    assert_eq!(live.error_code, "invalid");
    assert!(
        live.error_message
            .contains("refused before starting the assistant")
    );
    assert_eq!(wait(&st, session, prompt, 1_000).await, live);
    app.shutdown().await;
}

#[tokio::test]
async fn wait_timeout_and_cancellation_match_over_http_and_grpc() {
    let (app, st, agent, session) = fixture().await;
    st.engine.publish_provider_catalog(
        Arc::new(ProviderRouter::new().with(Arc::new(PausedProvider))),
        Arc::new(hya_provider::ProviderCatalogSnapshot::build(
            Vec::new(),
            Vec::new(),
            None,
        )),
    );
    let prompt = MessageId::new();
    assert!(
        spawn_turn_run(
            &st,
            session,
            st.start_run(session).unwrap(),
            PreparedTurn {
                agent: (*agent).clone(),
                guidance: None,
                external_dirs: Vec::new(),
                explicit_model: None,
            },
            Admission::Prompt {
                message: prompt,
                text: "wait".into(),
                attachments: Vec::new(),
            }
        )
        .await
        .map_err(|error| error.message)
        .unwrap()
    );

    let grpc = crate::server::V2Grpc::new(app.clone());
    let router = crate::server::router(app.clone());
    let request = |timeout_ms| {
        tonic::Request::new(pb::WaitTurnRequest {
            session: session.to_string(),
            turn: prompt.to_string(),
            timeout_ms,
        })
    };
    let grpc_wait = |timeout_ms| {
        let request = request(timeout_ms);
        let mut grpc = TurnClient::new(grpc.clone());
        async move { grpc.wait_turn(request).await.unwrap().into_inner() }
    };
    let http_wait = |timeout_ms| {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(
                    axum::http::Request::post(format!(
                        "/v2/sessions/{session}/turns/{prompt}/wait?timeoutMs={timeout_ms}"
                    ))
                    .body(axum::body::Body::empty())
                    .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            serde_json::from_slice::<pb::TurnInfo>(&body).unwrap()
        }
    };
    let (http, rpc) = tokio::join!(
        count_projection_reads(http_wait(5)),
        count_projection_reads(grpc_wait(5)),
    );
    assert_eq!(http, rpc);
    assert_eq!(http.0.state, pb::TurnState::Running as i32);
    assert_eq!(http.1, 0);

    let pending = async {
        tokio::join!(
            count_projection_reads(http_wait(1_000)),
            count_projection_reads(grpc_wait(1_000)),
        )
    };
    tokio::pin!(pending);
    assert!(futures::poll!(&mut pending).is_pending());
    assert!(st.runs.cancel(session));
    let (http, rpc) = pending.await;
    assert_eq!(http, rpc);
    assert_eq!(http.0.state, pb::TurnState::Cancelled as i32);
    assert_eq!(http.1, 0);
    assert!(!st.is_busy(session));
    app.shutdown().await;
}

struct HeldContinuation {
    entered: Notify,
    finished: tokio_util::sync::CancellationToken,
}

#[async_trait::async_trait]
impl hya_tool::host_runtime::NativeService for HeldContinuation {
    fn id(&self) -> &str {
        "held-continuation"
    }

    async fn start(
        &self,
        _: Arc<dyn hya_tool::host_runtime::HostRuntime>,
    ) -> Result<(), hya_tool::host_runtime::HostError> {
        Ok(())
    }

    async fn stop(&self) -> Result<(), hya_tool::host_runtime::HostError> {
        Ok(())
    }

    async fn health(&self) -> hya_tool::host_runtime::ServiceHealth {
        hya_tool::host_runtime::ServiceHealth::healthy("ready")
    }

    fn is_session_busy(&self, _: SessionId) -> bool {
        !self.finished.is_cancelled()
    }

    fn cancel_session(&self, _: SessionId) -> bool {
        self.finished.cancel();
        true
    }

    async fn wait_session_idle(
        &self,
        _: SessionId,
    ) -> Result<(), hya_tool::host_runtime::HostError> {
        self.entered.notify_one();
        self.finished.cancelled().await;
        Ok(())
    }
}

#[tokio::test]
async fn wait_survives_run_release_and_two_continuation_wakes() {
    use hya_provider_test_support::{FakeProvider, FakeStep};
    let (app, st, agent, session) = fixture().await;
    let results = [FinishReason::Stop, FinishReason::Length];
    let provider = FakeProvider::scripted_turns(
        results
            .map(|finish| {
                vec![
                    FakeStep::Text("continuing".into()),
                    FakeStep::Finish(finish),
                ]
            })
            .into(),
    );
    st.engine.publish_provider_catalog(
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        Arc::new(hya_provider::ProviderCatalogSnapshot::build(
            Vec::new(),
            Vec::new(),
            None,
        )),
    );
    st.engine
        .switch_model(session, ModelRef::new("fake/model"))
        .await
        .unwrap();
    let prompt = MessageId::new();
    st.engine
        .store()
        .append_events(session, message(session, prompt, Role::User).into())
        .await
        .unwrap();
    let run = st.start_run(session).unwrap();
    let completion = run.admitted(prompt);
    let service = Arc::new(HeldContinuation {
        entered: Notify::new(),
        finished: Default::default(),
    });
    st.engine.register_native_services(vec![service.clone()]);
    let producer = complete_prompt_turn(
        &st,
        session,
        prompt,
        run,
        completion,
        st.engine.watch_turn_outcomes(session),
        Ok(FinishReason::Stop),
    );
    let late = wait(&st, session, prompt, 1_000);
    tokio::pin!(producer, late);

    let ((), setup_reads) = count_projection_reads(async {
        assert!(futures::poll!(&mut producer).is_pending());
        service.entered.notified().await;
        assert!(!st.runs.is_busy(session));
        assert!(futures::poll!(&mut late).is_pending());
    })
    .await;
    assert_eq!(setup_reads, 0);
    for finish in results {
        // Engine execution has its own projection reads. Count only the
        // completion producer and the waiter around these continuation runs.
        assert_eq!(
            st.engine
                .run_turn(session, &agent, Default::default())
                .await
                .unwrap(),
            finish
        );
        let ((), parked_reads) = count_projection_reads(async {
            assert!(futures::poll!(&mut producer).is_pending());
            assert!(futures::poll!(&mut late).is_pending());
        })
        .await;
        assert_eq!(parked_reads, 0);
    }
    let lease = st.engine.try_begin_turn(session).unwrap();
    let (info, reads) = count_projection_reads(async {
        service.finished.cancel();
        assert!(futures::poll!(&mut producer).is_pending());
        drop(lease);
        producer.await;
        late.await
    })
    .await;
    assert_eq!(reads, 0);
    assert_eq!(info.state, pb::TurnState::Finished as i32);
    assert_eq!(info.finish, pb::FinishReason::Length as i32);
    assert!(st.runs.subscribe_completion(session, prompt).is_none());
    let (historical, reads) = count_projection_reads(wait(&st, session, prompt, 1_000)).await;
    assert_eq!(reads, 1);
    assert_eq!(historical, info);
    app.shutdown().await;
}

struct HandoffOnIdleCheck {
    engine: std::sync::Weak<SessionEngine>,
    checks: std::sync::atomic::AtomicUsize,
    lease: std::sync::Mutex<Option<crate::engine::TurnLease>>,
    release_inline: bool,
}

// Boxed by inherent fns outside async_trait's where-clauses (see host_runtime.rs).
impl hya_tool::host_runtime::NativeService for HandoffOnIdleCheck {
    fn id(&self) -> &str {
        "handoff-on-idle-check"
    }

    fn start<'life0, 'async_trait>(
        &'life0 self,
        _: Arc<dyn hya_tool::host_runtime::HostRuntime>,
    ) -> BoxFuture<'async_trait, Result<(), hya_tool::host_runtime::HostError>>
    where
        'life0: 'async_trait,
    {
        Box::pin(async { Ok(()) })
    }

    fn stop<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, Result<(), hya_tool::host_runtime::HostError>>
    where
        'life0: 'async_trait,
    {
        self.stop_body()
    }

    fn health<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, hya_tool::host_runtime::ServiceHealth>
    where
        'life0: 'async_trait,
    {
        self.health_body()
    }

    fn is_session_busy(&self, session: SessionId) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        match self.checks.fetch_add(1, Relaxed) {
            0 => true,
            1 => {
                // The producer has sampled engine idle and is checking the
                // service flag. Acquire the next lease before clearing it.
                let lease = self
                    .engine
                    .upgrade()
                    .unwrap()
                    .try_begin_turn(session)
                    .unwrap();
                if !self.release_inline {
                    *self.lease.lock().unwrap() = Some(lease);
                }
                false
            }
            _ => false,
        }
    }
}

impl HandoffOnIdleCheck {
    fn stop_body<'a>(&'a self) -> BoxFuture<'a, Result<(), hya_tool::host_runtime::HostError>> {
        Box::pin(async move { Ok(()) })
    }

    fn health_body<'a>(&'a self) -> BoxFuture<'a, hya_tool::host_runtime::ServiceHealth> {
        Box::pin(async move { hya_tool::host_runtime::ServiceHealth::healthy("ready") })
    }
}

#[tokio::test]
async fn wait_rechecks_idle_after_service_hands_off_to_an_engine_lease() {
    use std::sync::atomic::Ordering::Relaxed;

    for release_inline in [false, true] {
        let (app, st, _, session) = fixture().await;
        let prompt = MessageId::new();
        let run = st.start_run(session).unwrap();
        let completion = run.admitted(prompt);
        let service = Arc::new(HandoffOnIdleCheck {
            engine: Arc::downgrade(&st.engine),
            checks: Default::default(),
            lease: Default::default(),
            release_inline,
        });
        st.engine.register_native_services(vec![service.clone()]);
        let producer = complete_prompt_turn(
            &st,
            session,
            prompt,
            run,
            completion,
            st.engine.watch_turn_outcomes(session),
            Ok(FinishReason::Stop),
        );
        let waiter = wait(&st, session, prompt, 1_000);
        tokio::pin!(producer, waiter);
        assert!(futures::poll!(&mut waiter).is_pending());

        if release_inline {
            producer.await;
        } else {
            assert!(futures::poll!(&mut producer).is_pending());
            assert!(st.engine.turn_active(session));
            assert!(futures::poll!(&mut waiter).is_pending());
            drop(service.lease.lock().unwrap().take().unwrap());
            producer.await;
        }

        // Even a lease released inside the busy check invalidates the snapshot.
        assert_eq!(service.checks.load(Relaxed), 4);
        assert_eq!(waiter.await.finish, pb::FinishReason::Stop as i32);
        app.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "release benchmark over loopback TCP"]
async fn wait_turn_loopback_completion_latency() {
    const WAITERS: usize = 1_000;
    const SAMPLES: usize = 5;
    let (app, st, _, session) = fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = tokio_util::sync::CancellationToken::new();
    let server = crate::server::build(app.clone());
    let serving = tokio::spawn({
        let stop = stop.clone();
        async move { server.serve(listener, stop.cancelled_owned()).await }
    });
    let http = Arc::new(hya_sdk::Client::new(&url));
    // Spread the burst across HTTP/2 connections so each request can park
    // concurrently without reaching the connection's stream limit.
    let mut grpc = Vec::new();
    for _ in 0..20 {
        grpc.push(
            pb::turn_client::TurnClient::connect(url.clone())
                .await
                .unwrap(),
        );
    }

    for rpc in [false, true] {
        for sample in 1..=SAMPLES {
            tokio::time::timeout(Duration::from_secs(30), async {
                let prompt = MessageId::new();
                st.engine
                    .store()
                    .append_events(session, message(session, prompt, Role::User).into())
                    .await
                    .unwrap();
                let run = st.start_run(session).unwrap();
                let completion = run.admitted(prompt);
                let request = pb::WaitTurnRequest {
                    session: session.to_string(),
                    turn: prompt.to_string(),
                    timeout_ms: 20_000,
                };
                let end = Arc::new(std::sync::OnceLock::new());
                let mut waiters = tokio::task::JoinSet::new();
                for index in 0..WAITERS {
                    let http = http.clone();
                    let mut grpc = grpc[index % grpc.len()].clone();
                    let request = request.clone();
                    let end = end.clone();
                    waiters.spawn(async move {
                        let info = if rpc {
                            grpc.wait_turn(request).await.unwrap().into_inner()
                        } else {
                            http.wait_turn_request(&request).await.unwrap()
                        };
                        assert_eq!(info.state, pb::TurnState::Finished as i32);
                        end.get().map(std::time::Instant::elapsed).unwrap()
                    });
                }
                while completion.waiter_count() != WAITERS {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                st.engine
                    .store()
                    .append_events(
                        session,
                        message(session, MessageId::new(), Role::Assistant).into(),
                    )
                    .await
                    .unwrap();
                end.set(std::time::Instant::now()).unwrap();
                complete_prompt_turn(
                    &st,
                    session,
                    prompt,
                    run,
                    completion,
                    st.engine.watch_turn_outcomes(session),
                    Ok(FinishReason::Stop),
                )
                .await;
                let mut latencies = Vec::with_capacity(WAITERS);
                while let Some(latency) = waiters.join_next().await {
                    latencies.push(latency.unwrap());
                }
                latencies.sort_unstable();
                let transport = if rpc { "gRPC" } else { "HTTP" };
                eprintln!(
                    "{transport} sample {sample} with {WAITERS} waiters p99 {:?}",
                    latencies[989]
                );
            })
            .await
            .unwrap();
        }
    }
    drop((http, grpc));
    stop.cancel();
    serving.await.unwrap();
    app.shutdown().await;
}

#[tokio::test]
async fn historical_wait_uses_its_own_prompt_boundary_over_http_and_grpc() {
    let (app, st, _, session) = fixture().await;
    let first = MessageId::new();
    let second = MessageId::new();
    for (prompt, reason) in [(first, FinishReason::Stop), (second, FinishReason::Length)] {
        let run = st.start_run(session).unwrap();
        let completion = run.admitted(prompt);
        let [start, mut finish] = message(session, MessageId::new(), Role::Assistant);
        if let Event::MessageFinished { finish, .. } = &mut finish {
            *finish = reason;
        }
        let mut events = Vec::from(message(session, prompt, Role::User));
        events.extend([start, finish]);
        st.engine
            .store()
            .append_events(session, events)
            .await
            .unwrap();
        complete_prompt_turn(
            &st,
            session,
            prompt,
            run,
            completion,
            st.engine.watch_turn_outcomes(session),
            Ok(reason),
        )
        .await;
    }
    let response = crate::server::router(app.clone())
        .oneshot(
            axum::http::Request::post(format!("/v2/sessions/{session}/turns/{first}/wait"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let http: pb::TurnInfo = serde_json::from_slice(&bytes).unwrap();
    let grpc = TurnClient::new(crate::server::V2Grpc::new(app.clone()))
        .wait_turn(tonic::Request::new(pb::WaitTurnRequest {
            session: session.to_string(),
            turn: first.to_string(),
            timeout_ms: 0,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(http, grpc);
    assert_eq!(http.id, first.to_string());
    assert_eq!(http.state, pb::TurnState::Finished as i32);
    assert_eq!(http.finish, pb::FinishReason::Stop as i32);
    assert_eq!(
        wait(&st, session, second, 0).await.finish,
        pb::FinishReason::Length as i32
    );
    app.shutdown().await;
}

#[tokio::test]
async fn deletion_wakes_waiters_and_detaches_a_suspended_producer() {
    let (app, st, _, session) = fixture().await;
    let prompt = MessageId::new();
    let run = st.start_run(session).unwrap();
    let completion = run.admitted(prompt);
    st.engine
        .register_native_services(vec![Arc::new(HeldContinuation {
            entered: Notify::new(),
            finished: Default::default(),
        })]);
    let producer = complete_prompt_turn(
        &st,
        session,
        prompt,
        run,
        completion,
        st.engine.watch_turn_outcomes(session),
        Ok(FinishReason::Stop),
    );
    tokio::pin!(producer);
    assert!(futures::poll!(&mut producer).is_pending());
    let request = || pb::WaitTurnRequest {
        session: session.to_string(),
        turn: prompt.to_string(),
        timeout_ms: 0,
    };
    let wait = wait_turn_info(&st, request());
    tokio::pin!(wait);
    assert!(futures::poll!(&mut wait).is_pending());

    assert!(
        st.delete_session(session)
            .await
            .map_err(|e| e.message)
            .unwrap()
    );
    assert!(st.runs.subscribe_completion(session, prompt).is_none());
    // The producer had not run since deletion started. It must not replace
    // the deletion result even if it becomes runnable now.
    producer.await;
    let error = wait.await.err().unwrap();
    assert_eq!(error.code, hya_api::error::Code::SessionNotFound);
    let late = wait_turn_info(&st, request()).await.err().unwrap();
    assert_eq!(late.code, hya_api::error::Code::SessionNotFound);
    app.shutdown().await;
}

#[tokio::test]
async fn live_timeout_and_cancel_count_reads_across_completion_and_waiters() {
    let (app, st, _, session) = fixture().await;
    let prompt = MessageId::new();
    let run = st.start_run(session).unwrap();
    let completion = run.admitted(prompt);
    let outcomes = st.engine.watch_turn_outcomes(session);
    let release = Notify::new();
    let ((timeout, cancelled), reads) = count_projection_reads(async {
        let producer = async {
            release.notified().await;
            complete_prompt_turn(
                &st,
                session,
                prompt,
                run,
                completion,
                outcomes,
                Err(crate::core::CoreError::Cancelled),
            )
            .await;
        };
        let waiter = async {
            let timeout = wait(&st, session, prompt, 1).await;
            let pending = wait(&st, session, prompt, 1_000);
            tokio::pin!(pending);
            assert!(futures::poll!(&mut pending).is_pending());
            release.notify_one();
            (timeout, pending.await)
        };
        let ((), responses) = tokio::join!(producer, waiter);
        responses
    })
    .await;
    assert_eq!(reads, 0);
    assert_eq!(timeout.state, pb::TurnState::Running as i32);
    assert_eq!(cancelled.state, pb::TurnState::Cancelled as i32);
    app.shutdown().await;
}
