#![allow(clippy::unwrap_used)]

use super::*;
use agent_client_protocol::{Channel, TransportFrame};
use axum::{
    Json, Router,
    extract::{Path as RoutePath, Query, State},
    http::StatusCode,
    response::sse::{Event, Sse},
    routing::{get, post},
};
use futures::StreamExt;
use hya_api::v2 as pb;
use serde_json::{Value, json};
use std::{collections::HashMap, convert::Infallible, time::Duration};
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};
use tokio_stream::wrappers::UnboundedReceiverStream;

fn request(editor: &Channel, id: u64, method: &str, params: Value) {
    let message = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
    editor
        .tx
        .unbounded_send(TransportFrame::Single(
            serde_json::from_value(message).unwrap(),
        ))
        .unwrap();
}

async fn next(editor: &mut Channel) -> Value {
    let Some(TransportFrame::Single(message)) = timeout(Duration::from_secs(5), editor.rx.next())
        .await
        .unwrap()
    else {
        panic!("editor connection closed");
    };
    serde_json::to_value(message).unwrap()
}

async fn connect(agent: &Arc<Agent>) -> (Channel, JoinHandle<Result<()>>) {
    let (mut editor, adapter) = Channel::duplex();
    let endpoint = endpoint(agent);
    let task = tokio::spawn(endpoint.connect_to(adapter));
    request(
        &editor,
        1,
        "initialize",
        json!({
            "protocolVersion":1,
            "clientCapabilities":{"session":{"notices":{}}},
        }),
    );
    assert_eq!(next(&mut editor).await["result"]["protocolVersion"], 1);
    (editor, task)
}

async fn disconnect(agent: &Agent, editor: Channel, task: JoinHandle<Result<()>>) {
    let (replies, requests) = editor.into_parts();
    drop(requests);
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(replies);
    agent.shutdown.cancel();
    agent.work.close();
    timeout(Duration::from_secs(5), agent.work.wait())
        .await
        .unwrap();
}

async fn mock_daemon(app: Router) -> (String, JoinHandle<std::io::Result<()>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await });
    (url, task)
}

fn model(model_id: &str, variant: &str) -> pb::ModelRef {
    pb::ModelRef {
        provider_id: "p".into(),
        model_id: model_id.into(),
        variant: variant.into(),
    }
}

type StreamSender = mpsc::UnboundedSender<pb::StreamFrame>;

struct TabDaemon {
    info: Mutex<pb::SessionInfo>,
    events: Mutex<Vec<pb::StreamEvent>>,
    streams: mpsc::UnboundedSender<(u64, StreamSender)>,
    writes: mpsc::UnboundedSender<pb::UpdateSessionRequest>,
}

impl TabDaemon {
    fn app(state: Arc<Self>) -> Router {
        Router::new()
            .route("/v2/sessions", post(|State(st): State<Arc<Self>>| async move {
                Json(pb::CreateSessionResponse { session: Some(lock(&st.info).clone()) })
            }))
            .route("/v2/sessions/{id}", get(|State(st): State<Arc<Self>>| async move {
                Json(lock(&st.info).clone())
            }).patch(|State(st): State<Arc<Self>>, Json(request): Json<pb::UpdateSessionRequest>| async move {
                st.writes.send(request.clone()).unwrap();
                let mut info = lock(&st.info);
                let (id, variant) = request.model.as_deref().unwrap().strip_prefix("p/").unwrap().split_once('#').unwrap();
                info.model = Some(model(id, variant));
                Json(info.clone())
            }))
            .route("/v2/sessions/{id}/events", get(|State(st): State<Arc<Self>>, Query(query): Query<HashMap<String, String>>| async move {
                let since = query["sinceSeq"].parse::<u64>().unwrap();
                let events: Vec<_> = lock(&st.events).iter().filter(|event| event.seq > since).cloned().collect();
                Json(pb::ListEventsResponse {
                    next_seq: events.last().map_or(since, |event| event.seq),
                    events,
                    ..Default::default()
                })
            }))
            .route("/v2/sessions/{id}/events/stream", get(|State(st): State<Arc<Self>>, Query(query): Query<HashMap<String, String>>| async move {
                let (tx, rx) = mpsc::unbounded_channel();
                st.streams.send((query["sinceSeq"].parse().unwrap(), tx)).unwrap();
                Sse::new(UnboundedReceiverStream::new(rx).map(|frame| {
                    Ok::<_, Infallible>(Event::default().json_data(frame).unwrap())
                }))
            }))
            .route("/v2/permission-modes", get(|| async { Json(pb::ListPermissionModesResponse::default()) }))
            .route("/v2/models", get(|| async {
                Json(pb::ListModelsResponse {
                    models: ["one", "two", "three"].into_iter().map(|id| pb::ModelSummary {
                        id: format!("p/{id}"),
                        auth: pb::AuthStatus::NotApplicable as i32,
                        reasoning_variants: vec!["high".into()],
                        ..Default::default()
                    }).collect(),
                    ..Default::default()
                })
            }))
            .route("/v2/commands", get(|| async { Json(pb::ListCommandsResponse::default()) }))
            .with_state(state)
    }

    fn record_model(&self, seq: u64, id: &str) -> pb::StreamEvent {
        let mut info = lock(&self.info);
        info.model = Some(model(id, ""));
        info.last_seq = seq;
        let event = pb::StreamEvent {
            session: info.id.clone(),
            seq,
            payload: Some(pb::stream_event::Payload::SessionUpdated(
                pb::SessionUpdated {
                    model: Some(format!("p/{id}")),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        lock(&self.events).push(event.clone());
        event
    }
}

fn current_model(options: &Value) -> &str {
    options
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == "model")
        .unwrap()["currentValue"]
        .as_str()
        .unwrap()
}

#[tokio::test]
async fn idle_watch_updates_config_and_effort_uses_the_latest_model() {
    let cwd = std::env::current_dir().unwrap();
    let (streams, mut opened) = mpsc::unbounded_channel();
    let (writes, mut written) = mpsc::unbounded_channel();
    let daemon = Arc::new(TabDaemon {
        info: Mutex::new(pb::SessionInfo {
            id: "s".into(),
            workdir: cwd.to_string_lossy().into_owned(),
            model: Some(model("one", "")),
            last_seq: 1,
            ..Default::default()
        }),
        events: Mutex::default(),
        streams,
        writes,
    });
    let (url, server) = mock_daemon(TabDaemon::app(daemon.clone())).await;
    let agent = Arc::new(Agent {
        url,
        temp: true,
        ..Default::default()
    });
    let (mut editor, task) = connect(&agent).await;
    request(
        &editor,
        2,
        "session/new",
        json!({"cwd":cwd, "mcpServers":[]}),
    );
    let response = next(&mut editor).await;
    assert_eq!(response["result"]["sessionId"], "s", "{response}");
    assert_eq!(current_model(&response["result"]["configOptions"]), "p/one");
    assert_eq!(
        next(&mut editor).await["params"]["update"]["sessionUpdate"],
        "available_commands_update"
    );
    let (seq, stream) = timeout(Duration::from_secs(5), opened.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq, 1);

    let event = daemon.record_model(2, "two");
    // Deliver this change only over SSE so the notification also proves the
    // initial durable catch-up has finished.
    lock(&daemon.events).clear();
    stream
        .send(pb::StreamFrame {
            frame: Some(pb::stream_frame::Frame::Event(event)),
        })
        .unwrap();
    let update = next(&mut editor).await;
    assert_eq!(
        update["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    assert_eq!(
        current_model(&update["params"]["update"]["configOptions"]),
        "p/two"
    );
    let session = agent.session(&acp::SessionId::new("s")).unwrap();
    assert_eq!(
        current_model(&serde_json::to_value(lock(&session.config).options()).unwrap()),
        "p/two"
    );

    // The current model changes again, but its frame has not been delivered yet.
    daemon.record_model(3, "three");
    request(
        &editor,
        3,
        "session/set_config_option",
        json!({
            "sessionId":"s", "configId":"effort", "value":"high",
        }),
    );
    let result = next(&mut editor).await;
    assert_eq!(result["id"], 3, "{result}");
    assert!(result["result"].is_object(), "{result}");
    assert_eq!(current_model(&result["result"]["configOptions"]), "p/three");
    assert_eq!(
        written.try_recv().unwrap().model.as_deref(),
        Some("p/three#high")
    );

    // A durable update during the disconnect is absent from the new live SSE
    // stream. The tab must read it from the last delivered sequence.
    daemon.record_model(4, "two");
    drop(stream);
    let (seq, reconnected) = timeout(Duration::from_secs(5), opened.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq, 2);
    for expected in ["p/three", "p/two"] {
        let update = next(&mut editor).await;
        assert_eq!(
            current_model(&update["params"]["update"]["configOptions"]),
            expected
        );
    }
    assert_eq!(session.watermark(), 4);
    reconnected
        .send(pb::StreamFrame {
            frame: Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
                payload: Some(pb::stream_event::Payload::ServerStopping(
                    pb::ServerStopping {
                        reason: "shutdown".into(),
                    },
                )),
                ..Default::default()
            })),
        })
        .unwrap();
    let warning = next(&mut editor).await;
    assert_eq!(warning["params"]["update"]["sessionUpdate"], "notice");
    assert_eq!(warning["params"]["update"]["description"], "shutdown");
    disconnect(&agent, editor, task).await;
    drop(reconnected);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn temp_agent_rejects_fork_even_when_requested_directly() {
    let agent = Arc::new(Agent {
        temp: true,
        ..Default::default()
    });
    let (mut editor, task) = connect(&agent).await;
    request(
        &editor,
        2,
        "session/fork",
        json!({
            "sessionId":"original", "cwd":std::env::current_dir().unwrap(), "mcpServers":[],
        }),
    );
    assert_eq!(next(&mut editor).await["error"]["code"], -32601);
    disconnect(&agent, editor, task).await;
}

#[tokio::test]
async fn fork_validates_cwd_before_forking_and_deletes_a_failed_copy() {
    let (called, mut calls) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/v2/sessions/{id}/fork",
            post({
                let called = called.clone();
                move |RoutePath(id): RoutePath<String>| async move {
                    called.send(format!("fork {id}")).unwrap();
                    Json(pb::ForkSessionResponse {
                        session: Some(pb::SessionInfo {
                            id: "copy".into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                }
            }),
        )
        .route(
            "/v2/sessions/{id}",
            get(|| async {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "error": {"code": "internal", "message": "setup failed"}
                    })),
                )
            })
            .delete(move |RoutePath(id): RoutePath<String>| async move {
                called.send(format!("delete {id}")).unwrap();
                Json(pb::DeleteSessionResponse::default())
            }),
        );
    let (url, server) = mock_daemon(app).await;
    let agent = Arc::new(Agent {
        url,
        ..Default::default()
    });
    let (mut editor, task) = connect(&agent).await;
    request(
        &editor,
        2,
        "session/fork",
        json!({
            "sessionId":"original", "cwd":"relative", "mcpServers":[],
        }),
    );
    assert_eq!(next(&mut editor).await["error"]["code"], -32602);
    assert!(calls.try_recv().is_err());

    request(
        &editor,
        3,
        "session/fork",
        json!({
            "sessionId":"original", "cwd":std::env::current_dir().unwrap(), "mcpServers":[],
        }),
    );
    assert_eq!(next(&mut editor).await["error"]["code"], -32603);
    assert_eq!(calls.try_recv().unwrap(), "fork original");
    assert_eq!(calls.try_recv().unwrap(), "delete copy");
    disconnect(&agent, editor, task).await;
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

struct Lease(mpsc::UnboundedSender<pb::OpenMcpSessionRequest>);

impl tonic::server::ServerStreamingService<pb::OpenMcpSessionRequest> for Lease {
    type Response = pb::OpenMcpSessionResponse;
    type ResponseStream =
        futures::stream::BoxStream<'static, std::result::Result<Self::Response, tonic::Status>>;
    type Future = std::future::Ready<
        std::result::Result<tonic::Response<Self::ResponseStream>, tonic::Status>,
    >;

    fn call(&mut self, request: tonic::Request<pb::OpenMcpSessionRequest>) -> Self::Future {
        let request = request.into_inner();
        let session = request.session.clone();
        self.0.send(request).unwrap();
        let frames = futures::stream::once(std::future::ready(Ok(pb::OpenMcpSessionResponse {
            session,
        })));
        std::future::ready(Ok(tonic::Response::new(frames.boxed())))
    }
}

#[tokio::test]
async fn load_clears_empty_mcp_and_publishes_live_updates_after_replay() {
    use axum::{extract::Request, middleware, response::IntoResponse};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::oneshot;

    let cwd = std::env::current_dir().unwrap();
    let (streams, mut opened) = mpsc::unbounded_channel();
    let (writes, _) = mpsc::unbounded_channel();
    let daemon = Arc::new(TabDaemon {
        info: Mutex::new(pb::SessionInfo {
            id: "s".into(),
            workdir: cwd.to_string_lossy().into_owned(),
            model: Some(model("one", "")),
            last_seq: 1,
            ..Default::default()
        }),
        events: Mutex::default(),
        streams,
        writes,
    });
    let (leases, mut leased) = mpsc::unbounded_channel();
    let (reached, mut replaying) = mpsc::unbounded_channel();
    let fail_commands = Arc::new(AtomicBool::new(true));
    let fail_todo = Arc::new(AtomicBool::new(true));
    let app = TabDaemon::app(daemon.clone())
        .route_layer(middleware::from_fn(
            move |req: Request, next: middleware::Next| {
                let fail = req.uri().path() == "/v2/commands"
                    && fail_commands.swap(false, Ordering::Relaxed);
                async move {
                    if fail {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "error": {"code":"internal", "message":"commands failed"}
                            })),
                        )
                            .into_response()
                    } else {
                        next.run(req).await
                    }
                }
            },
        ))
        .route(
            "/hya.v2.Mcp/OpenMcpSession",
            post(move |request: Request| {
                let lease = Lease(leases.clone());
                async move {
                    tonic::server::Grpc::new(tonic::codec::ProstCodec::default())
                        .server_streaming(lease, request)
                        .await
                        .map(axum::body::Body::new)
                }
            }),
        )
        .route(
            "/v2/sessions/{id}/messages",
            get(move || {
                let (replay, resume) = oneshot::channel();
                reached.send(replay).unwrap();
                async move {
                    resume.await.unwrap();
                    Json(pb::ListMessagesResponse {
                        messages: vec![pb::MessageInfo {
                            id: "m".into(),
                            role: pb::Role::User as i32,
                            parts: vec![pb::PartInfo {
                                id: "p".into(),
                                kind: Some(pb::part_info::Kind::Text(pb::TextPart {
                                    text: "loaded".into(),
                                })),
                            }],
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                }
            }),
        )
        .route(
            "/v2/sessions/{id}/todo",
            get(move || {
                let fail = fail_todo.swap(false, Ordering::Relaxed);
                async move {
                    if fail {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "error": {"code":"internal", "message":"todo failed"}
                            })),
                        )
                            .into_response()
                    } else {
                        Json(pb::TodoList::default()).into_response()
                    }
                }
            }),
        );
    let (url, server) = mock_daemon(app).await;
    let agent = Arc::new(Agent {
        url,
        ..Default::default()
    });
    let (mut editor, task) = connect(&agent).await;
    let params = json!({"sessionId":"s", "cwd":cwd, "mcpServers":[]});

    request(&editor, 2, "session/resume", params.clone());
    assert_eq!(next(&mut editor).await["error"]["code"], -32603);
    assert!(leased.try_recv().is_err());
    drop(opened.try_recv().unwrap());

    request(&editor, 3, "session/load", params.clone());
    let replay = timeout(Duration::from_secs(5), replaying.recv())
        .await
        .unwrap()
        .unwrap();
    replay.send(()).unwrap();
    let failure = next(&mut editor).await;
    assert_eq!(failure["id"], 3);
    assert_eq!(failure["error"]["code"], -32603);
    assert!(leased.try_recv().is_err());
    drop(opened.try_recv().unwrap());

    request(&editor, 4, "session/load", params);
    let replay = timeout(Duration::from_secs(5), replaying.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(leased.try_recv().is_err());
    let (seq, stream) = opened.try_recv().unwrap();
    assert_eq!(seq, 1);
    let event = daemon.record_model(2, "two");
    stream
        .send(pb::StreamFrame {
            frame: Some(pb::stream_frame::Frame::Event(event)),
        })
        .unwrap();
    replay.send(()).unwrap();

    let transcript = next(&mut editor).await;
    assert_eq!(
        transcript["params"]["update"]["sessionUpdate"],
        "user_message_chunk"
    );
    assert_eq!(transcript["params"]["update"]["content"]["text"], "loaded");
    let response = next(&mut editor).await;
    assert_eq!(response["id"], 4);
    let lease = leased.try_recv().unwrap();
    assert_eq!(lease.session, "s");
    assert!(lease.peers.is_empty());
    assert_eq!(current_model(&response["result"]["configOptions"]), "p/one");
    assert_eq!(
        next(&mut editor).await["params"]["update"]["sessionUpdate"],
        "available_commands_update"
    );
    let update = next(&mut editor).await;
    assert_eq!(
        update["params"]["update"]["sessionUpdate"],
        "config_option_update"
    );
    assert_eq!(
        current_model(&update["params"]["update"]["configOptions"]),
        "p/two"
    );

    disconnect(&agent, editor, task).await;
    drop(stream);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn refused_delete_keeps_the_open_session_and_active_turn() {
    let cwd = std::env::current_dir().unwrap();
    let (streams, _opened) = mpsc::unbounded_channel();
    let (writes, _written) = mpsc::unbounded_channel();
    let daemon = Arc::new(TabDaemon {
        info: Mutex::new(pb::SessionInfo {
            id: "s".into(),
            workdir: cwd.to_string_lossy().into_owned(),
            model: Some(model("one", "")),
            ..Default::default()
        }),
        events: Mutex::default(),
        streams,
        writes,
    });
    let app = TabDaemon::app(daemon).route(
        "/v2/sessions/{id}",
        axum::routing::delete(|| async {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": {"code": "internal", "message": "delete refused"}
                })),
            )
        }),
    );
    let (url, server) = mock_daemon(app).await;
    let agent = Arc::new(Agent {
        url,
        ..Default::default()
    });
    let (mut editor, task) = connect(&agent).await;
    request(
        &editor,
        2,
        "session/new",
        json!({"cwd":cwd, "mcpServers":[]}),
    );
    assert_eq!(next(&mut editor).await["result"]["sessionId"], "s");
    assert_eq!(
        next(&mut editor).await["params"]["update"]["sessionUpdate"],
        "available_commands_update"
    );
    let id = acp::SessionId::new("s");
    let session = agent.session(&id).unwrap();
    let active = tokio_util::sync::CancellationToken::new();
    *lock(&session.active) = Some(active.clone());

    request(&editor, 3, "session/delete", json!({"sessionId":"s"}));
    assert_eq!(next(&mut editor).await["error"]["code"], -32603);
    assert!(Arc::ptr_eq(&agent.session(&id).unwrap(), &session));
    assert!(!active.is_cancelled());

    disconnect(&agent, editor, task).await;
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn acp_answers_individual_and_grouped_approvals_once_per_id() {
    let cwd = std::env::current_dir().unwrap();
    let (streams, mut opened) = mpsc::unbounded_channel();
    let (writes, _) = mpsc::unbounded_channel();
    let (replies, mut answered) = mpsc::unbounded_channel();
    let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let daemon = Arc::new(TabDaemon {
        info: Mutex::new(pb::SessionInfo {
            id: "s".into(),
            workdir: cwd.to_string_lossy().into_owned(),
            model: Some(model("one", "")),
            ..Default::default()
        }),
        events: Mutex::default(),
        streams,
        writes,
    });
    let router = TabDaemon::app(daemon)
        .route(
            "/v2/sessions/{id}/turns",
            post(|| async {
                Json(pb::CreateTurnResponse {
                    turn: Some(pb::TurnInfo {
                        id: "turn".into(),
                        ..Default::default()
                    }),
                })
            }),
        )
        .route(
            "/v2/sessions/{id}/turns/{turn}/wait",
            post({
                let completed = completed.clone();
                move || {
                    let completed = completed.clone();
                    async move {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        let state = if completed.load(std::sync::atomic::Ordering::SeqCst) {
                            pb::TurnState::Finished
                        } else {
                            pb::TurnState::Running
                        };
                        Json(pb::TurnInfo {
                            state: state as i32,
                            ..Default::default()
                        })
                    }
                }
            }),
        )
        .route(
            "/v2/interactions",
            get(|| async { Json(pb::ListInteractionsResponse::default()) }),
        )
        .route(
            "/v2/interactions/{id}/respond",
            post(
                move |RoutePath(id): RoutePath<String>,
                      Json(reply): Json<pb::RespondInteractionRequest>| {
                    let replies = replies.clone();
                    async move {
                        replies.send((id, reply)).unwrap();
                        Json(pb::RespondInteractionResponse { applied: true })
                    }
                },
            ),
        );
    let (url, server) = mock_daemon(router).await;
    let agent = Arc::new(Agent {
        url,
        temp: true,
        ..Default::default()
    });
    let (mut editor, task) = connect(&agent).await;
    request(
        &editor,
        2,
        "session/new",
        json!({"cwd":cwd, "mcpServers":[]}),
    );
    assert_eq!(next(&mut editor).await["result"]["sessionId"], "s");
    let _ = next(&mut editor).await;
    let _ = timeout(Duration::from_secs(5), opened.recv())
        .await
        .unwrap()
        .unwrap();
    request(
        &editor,
        3,
        "session/prompt",
        json!({"sessionId":"s","prompt":[{"type":"text","text":"review"}]}),
    );
    let (_, stream) = timeout(Duration::from_secs(5), opened.recv())
        .await
        .unwrap()
        .unwrap();
    let send = |payload| {
        stream
            .send(pb::StreamFrame {
                frame: Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
                    session: "s".into(),
                    payload: Some(payload),
                    ..Default::default()
                })),
            })
            .unwrap()
    };
    use pb::stream_event::Payload as P;
    send(P::MessageStarted(pb::MessageStarted {
        message: "turn".into(),
        role: pb::Role::Assistant as i32,
        ..Default::default()
    }));
    use pb::ApprovalScope::{Always, Session, Step, Turn};
    let cases = [
        ("allow", None, false),
        ("allow", None, false),
        ("allow", None, false),
        ("allow_step", Some(Step), true),
        ("allow_turn", Some(Turn), true),
        ("allow_session", Some(Session), true),
        ("allow_always", Some(Always), true),
        ("deny_group", None, true),
        ("allow_always", None, true),
    ];
    for (index, (selected, scope, grouped)) in cases.into_iter().enumerate() {
        let id = format!("perm_{index}");
        let call_id = format!("call_{index}");
        let payload = serde_json::from_value(
            json!({"callId":call_id,"always":[],"action":"edit","resource":format!("src/{index}")}),
        )
        .unwrap();
        let always_eligible = index != cases.len() - 1;
        let interaction = pb::Interaction {
            id: id.clone(),
            session: "s".into(),
            r#type: pb::InteractionType::Permission as i32,
            payload: Some(payload),
            title: "edit".into(),
            group: grouped.then(|| pb::PermissionGroupInfo {
                group_pattern: "src/*.rs".into(),
                effect_class: "workspace_write".into(),
                member_count: 4,
                sample_members: ["src/one.rs", "src/one.rs", "src/two.rs"]
                    .map(|resource| pb::PermissionGroupMember {
                        resource: resource.into(),
                        ..Default::default()
                    })
                    .to_vec(),
                available_scopes: [Step, Turn, Session]
                    .into_iter()
                    .chain(always_eligible.then_some(Always))
                    .map(|scope| scope as i32)
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        for _ in 0..2 {
            send(P::PermissionRequested(pb::PermissionRequested {
                interaction: Some(interaction.clone()),
                ..Default::default()
            }));
        }
        let request = loop {
            let message = next(&mut editor).await;
            if message["method"] == "session/request_permission" {
                break message;
            }
            assert_ne!(message["id"], 3, "{message}");
        };
        assert_eq!(request["params"]["toolCall"]["toolCallId"], call_id);
        let options: Vec<_> = request["params"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| {
                (
                    option["optionId"].as_str().unwrap(),
                    option["kind"].as_str().unwrap(),
                )
            })
            .collect();
        if grouped {
            let mut expected = vec![
                ("allow_step", "allow_once"),
                ("allow_turn", "allow_once"),
                ("allow_session", "allow_once"),
            ];
            if always_eligible {
                expected.push(("allow_always", "allow_always"));
            }
            expected.push(("deny_group", "reject_once"));
            assert_eq!(options, expected);
            assert_eq!(
                request["params"]["toolCall"]["title"],
                "edit · 4 calls · src/*.rs · Subjects: src/one.rs, src/two.rs"
            );
            for (index, label) in [
                "Allow for this step",
                "Allow for this turn",
                "Allow for this session",
            ]
            .into_iter()
            .enumerate()
            {
                assert_eq!(request["params"]["options"][index]["name"], label);
            }
        } else {
            assert_eq!(options, [("allow", "allow_once"), ("deny", "reject_once")]);
        }
        let response = json!({"jsonrpc":"2.0","id":request["id"],"result":{"outcome":{"outcome":"selected","optionId":selected}}});
        editor
            .tx
            .unbounded_send(TransportFrame::Single(
                serde_json::from_value(response).unwrap(),
            ))
            .unwrap();
        let (actual, reply) = timeout(Duration::from_secs(5), answered.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(actual, id);
        use pb::respond_interaction_request::Response;
        let expected = if grouped {
            Response::PermissionGroup(pb::PermissionGroupResponse {
                decision: if scope.is_some() {
                    pb::PermissionGroupDecision::Allow
                } else {
                    pb::PermissionGroupDecision::DenyGroup
                } as i32,
                scope: scope.map_or(0, |scope| scope as i32),
                budget: None,
            })
        } else {
            Response::Permission(pb::PermissionResponse {
                allowed: true,
                persist: false,
            })
        };
        assert_eq!(reply.response, Some(expected));
    }
    completed.store(true, std::sync::atomic::Ordering::SeqCst);
    loop {
        let message = next(&mut editor).await;
        assert_ne!(message["method"], "session/request_permission");
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
            break;
        }
    }
    drop(stream);
    disconnect(&agent, editor, task).await;
    server.abort();
}
