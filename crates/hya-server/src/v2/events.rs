//! `/v2` events domain: replay, session SSE stream, and the global stream.
//!
//! All three surfaces emit the same curated `StreamFrame` protojson; the
//! typed `resync` frame replaces the legacy SSE event-name signal.

use std::collections::BTreeMap;
use std::convert::Infallible;
#[cfg(test)]
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use super::Json;
use futures::StreamExt;
use prost::{Message as _, bytes::Bytes};
use tokio_stream::Stream;

use crate::ServerState;
use crate::ephemeral::WatchGuard;
use crate::pending::PendingEvent;
use hya_api::v2 as pb;
use hya_proto::SessionId;

use super::V2Error;
use super::convert::stream_event;
use super::session::parse_session;

mod hub;
pub(crate) use hub::{FrameHub, spawn_frame_hub};

pub(crate) fn router() -> Router<ServerState> {
    Router::new()
        .route("/v2/sessions/:id/events", get(list_events))
        .route("/v2/sessions/:id/events/stream", get(stream_session))
        .route("/v2/events/stream", get(stream_global))
}

async fn list_events(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::ListEventsResponse>, V2Error> {
    let request: pb::ListEventsRequest = super::query_request(&[("session", id.as_str())], &query)?;
    let session = parse_session(&request.session)?;
    if !st.engine.session_exists(session).await? {
        return Err(V2Error::session_not_found(&request.session));
    }
    let envelopes = st
        .engine
        .store()
        .replay_page(session, request.since_seq, request.limit)
        .await?;
    let mut events = Vec::new();
    let mut raw_envelopes = Vec::new();
    let mut next_seq = request.since_seq;
    for envelope in envelopes {
        next_seq = next_seq.max(envelope.seq.0);
        if let Some(event) = stream_event(&envelope) {
            events.push(event);
        }
        if request.include_raw
            && let Ok(line) = serde_json::to_string(&envelope)
        {
            raw_envelopes.push(line);
        }
    }
    Ok(Json(pb::ListEventsResponse {
        session: session.to_string(),
        events,
        next_seq,
        raw_envelopes,
    }))
}

async fn stream_session(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Response, V2Error> {
    let request: pb::StreamSessionEventsRequest =
        super::query_request(&[("session", id.as_str())], &query)?;
    let session = parse_session(&request.session)?;
    let watching = st
        .watchers
        .try_watch(session)
        .ok_or_else(|| V2Error::session_not_found(&request.session))?;
    if !st.engine.session_exists(session).await? {
        return Err(V2Error::session_not_found(&request.session));
    }
    let scope = StreamScope::session(session, request.include_descendants);
    Ok(session_stream(st, scope, request.since_seq, Some(watching)).into_response())
}

async fn stream_global(
    State(st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Response, V2Error> {
    let request: pb::StreamGlobalEventsRequest = super::query_request(&[], &query)?;
    Ok(session_stream(
        st,
        StreamScope::Global {
            interactions_only: request.interactions_only,
        },
        request.since_seq,
        None,
    )
    .into_response())
}

/// Which sessions a live stream serves.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StreamScope {
    /// Every session.
    Global {
        /// Limit engine events to durable root-session list changes.
        interactions_only: bool,
    },
    /// One session's frames; with `descendants`, also the live interaction
    /// frames of every session below it in its tree.
    Session {
        /// The streamed session.
        session: SessionId,
        /// Deliver descendants' interaction frames too.
        descendants: bool,
    },
}

impl StreamScope {
    pub(crate) fn session(session: SessionId, descendants: bool) -> Self {
        Self::Session {
            session,
            descendants,
        }
    }
}

/// A converted frame with one lazy encoding per wire format.
pub struct SharedFrame {
    pub(super) frame: pb::StreamFrame,
    sse: OnceLock<SseEvent>,
    protobuf: OnceLock<Bytes>,
    #[cfg(test)]
    protojson_encodes: AtomicU8,
    #[cfg(test)]
    protobuf_encodes: AtomicU8,
}

impl SharedFrame {
    fn new(frame: pb::StreamFrame) -> Arc<Self> {
        Arc::new(Self {
            frame,
            sse: OnceLock::new(),
            protobuf: OnceLock::new(),
            #[cfg(test)]
            protojson_encodes: AtomicU8::new(0),
            #[cfg(test)]
            protobuf_encodes: AtomicU8::new(0),
        })
    }

    fn sse_event(&self) -> &SseEvent {
        self.sse.get_or_init(|| {
            #[cfg(test)]
            self.protojson_encodes.fetch_add(1, Ordering::Relaxed);
            SseEvent::default()
                .json_data(&self.frame)
                .unwrap_or_else(|error| SseEvent::default().event("error").data(error.to_string()))
        })
    }

    pub(crate) fn protobuf_bytes(&self) -> &Bytes {
        self.protobuf.get_or_init(|| {
            #[cfg(test)]
            self.protobuf_encodes.fetch_add(1, Ordering::Relaxed);
            self.frame.encode_to_vec().into()
        })
    }

    #[cfg(test)]
    fn encode_counts(&self) -> (u8, u8) {
        (
            self.protojson_encodes.load(Ordering::Relaxed),
            self.protobuf_encodes.load(Ordering::Relaxed),
        )
    }
}

fn session_stream(
    st: ServerState,
    scope: StreamScope,
    since_seq: u64,
    watching: Option<WatchGuard>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let events =
        frame_stream(st, scope, since_seq, watching).map(|frame| Ok(frame.sse_event().clone()));
    Sse::new(events).keep_alive(KeepAlive::default())
}

/// SSE and gRPC read the same routed frames and share lag and shutdown handling.
pub(crate) fn frame_stream(
    st: ServerState,
    scope: StreamScope,
    since_seq: u64,
    watching: Option<WatchGuard>,
) -> impl Stream<Item = Arc<SharedFrame>> {
    let closed = st.streams.closed();
    let shutdown = st.streams.clone();
    let frames = st.frames.subscribe(scope, since_seq);
    let stopping = futures::stream::once(async move {
        shutdown
            .reason()
            .map(|reason| SharedFrame::new(server_stopping_frame(reason)))
    })
    .filter_map(futures::future::ready);
    frames.take_until(closed).chain(stopping).map(move |frame| {
        let _watching = &watching;
        frame
    })
}

fn resync_frame(last_seq: u64) -> pb::StreamFrame {
    pb::StreamFrame {
        frame: Some(pb::stream_frame::Frame::Resync(pb::ResyncFrame {
            last_seq,
        })),
    }
}

/// One live session-list notice as its frame (`seq` 0).
fn session_list_frame(notice: crate::session_list::SessionListNotice) -> pb::StreamFrame {
    use crate::session_list::SessionListNotice as N;
    let (session, payload) = match notice {
        N::Busy { session, busy } => (
            session,
            pb::stream_event::Payload::SessionUpdated(pb::SessionUpdated {
                busy: Some(busy),
                ..Default::default()
            }),
        ),
        N::Deleted { session } => (
            session,
            pb::stream_event::Payload::SessionDeleted(pb::SessionDeleted {}),
        ),
    };
    pb::StreamFrame {
        frame: Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
            seq: 0,
            session: session.to_string(),
            time_recorded: now_timestamp(),
            payload: Some(payload),
        })),
    }
}

/// Milliseconds since the Unix epoch, as the frames' `timeRecorded`.
fn now_timestamp() -> Option<pbjson_types::Timestamp> {
    super::convert::timestamp(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
            .unwrap_or_default(),
    )
}

/// The live-only, process-wide `serverStopping` frame: the last frame of
/// every stream when the server shuts down.
fn server_stopping_frame(reason: crate::streams::ShutdownReason) -> pb::StreamFrame {
    pb::StreamFrame {
        frame: Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
            seq: 0,
            session: String::new(),
            time_recorded: now_timestamp(),
            payload: Some(pb::stream_event::Payload::ServerStopping(
                pb::ServerStopping {
                    reason: reason.as_str().to_owned(),
                },
            )),
        })),
    }
}

/// The live-only, process-wide `catalogUpdated` frame of one
/// `catalog.updated` notice (`crate::state::publish_catalog_updated`): `projectId`
/// names the Project whose catalog changed, empty for a global change.
fn catalog_updated_frame(notice: &serde_json::Value) -> pb::StreamFrame {
    let project_id = notice["properties"]["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    process_notice_frame(pb::stream_event::Payload::CatalogUpdated(
        pb::CatalogUpdated { project_id },
    ))
}

/// The live-only, process-wide `projectsUpdated` frame (global stream only).
fn projects_updated_frame() -> pb::StreamFrame {
    process_notice_frame(pb::stream_event::Payload::ProjectsUpdated(
        pb::ProjectsUpdated {},
    ))
}

/// A live-only (`seq` 0), session-less notice frame stamped now.
fn process_notice_frame(payload: pb::stream_event::Payload) -> pb::StreamFrame {
    pb::StreamFrame {
        frame: Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
            seq: 0,
            session: String::new(),
            time_recorded: now_timestamp(),
            payload: Some(payload),
        })),
    }
}

/// Pending requests and resolutions are live-only and have no log sequence.
fn interaction_frame(event: PendingEvent) -> pb::StreamFrame {
    use pb::stream_event::Payload;

    let (session, payload) = match event {
        PendingEvent::PermissionRequested(view) => {
            let interaction = pb::Interaction::from(view);
            (
                interaction.session.clone(),
                Payload::PermissionRequested(pb::PermissionRequested {
                    request: interaction.id.clone(),
                    interaction: Some(interaction),
                }),
            )
        }
        PendingEvent::QuestionRequested(view) => {
            let interaction = pb::Interaction::from(view);
            (
                interaction.session.clone(),
                Payload::QuestionRequested(pb::QuestionRequested {
                    request: interaction.id.clone(),
                    interaction: Some(interaction),
                }),
            )
        }
        PendingEvent::SessionGrantChanged(event) => {
            use hya_engine::engine::SessionGrantChangeKind;
            let change = match event.kind {
                SessionGrantChangeKind::Created => pb::SessionGrantChange::Created,
                SessionGrantChangeKind::Revoked => pb::SessionGrantChange::Revoked,
                SessionGrantChangeKind::Exhausted => pb::SessionGrantChange::Exhausted,
                SessionGrantChangeKind::Updated => pb::SessionGrantChange::Updated,
            };
            (
                event.session.to_string(),
                Payload::SessionGrantChanged(pb::SessionGrantChanged {
                    grant: Some(super::interaction::session_grant(
                        event.session,
                        event.id,
                        event.grant,
                    )),
                    change: change as i32,
                }),
            )
        }
        PendingEvent::Resolved { session, id } => (
            session
                .map(|session| session.to_string())
                .unwrap_or_default(),
            Payload::InteractionResolved(pb::InteractionResolved { request: id }),
        ),
    };
    pb::StreamFrame {
        frame: Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
            seq: 0,
            session,
            time_recorded: now_timestamp(),
            payload: Some(payload),
        })),
    }
}

fn counted_stream_event(
    st: &ServerState,
    envelope: &hya_proto::Envelope,
) -> Option<pb::StreamEvent> {
    #[cfg(test)]
    st.stream_conversions
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(test))]
    let _ = st;
    stream_event(envelope)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "events_perf_tests.rs"]
mod events_perf;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod fanout_tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt as _;
    use hya_engine::{
        AgentCatalog, AgentSpec, CreateSession, EventBus, RuntimeRegistry, SessionEngine,
    };
    use hya_proto::{AgentName, Event, ModelRef};
    use hya_provider::ProviderRouter;
    use hya_tool::{PermissionPlane, PermissionRules};
    use std::sync::Barrier;
    use std::time::Duration;
    use tower::ServiceExt as _;

    pub(super) async fn state() -> crate::AppState {
        state_with_store(hya_store::SessionStore::connect_memory().await.unwrap())
    }

    fn state_with_store(store: hya_store::SessionStore) -> crate::AppState {
        let catalog = hya_bundle::BundleCatalog::from_prepared(&[]).unwrap();
        let runtime = RuntimeRegistry::from_snapshot(
            hya_tool::ToolRegistry::default().snapshot(),
            Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
        );
        let (permission, _asks) = PermissionPlane::new(PermissionRules::default());
        let engine = SessionEngine::new(
            store,
            Arc::new(ProviderRouter::new()),
            Arc::new(runtime),
            permission,
            EventBus::new(16),
        );
        crate::AppState::new(
            Arc::new(engine),
            Arc::new(AgentSpec {
                name: AgentName::new("test"),
                model: ModelRef::new("fake"),
                system_prompt: String::new(),
                workdir: std::env::temp_dir(),
                reasoning: None,
            }),
        )
    }

    #[test]
    fn shared_frame_initializes_each_encoding_once_under_contention() {
        let frame = SharedFrame::new(resync_frame(42));
        assert_eq!(frame.encode_counts(), (0, 0));

        let barrier = Barrier::new(8);
        std::thread::scope(|threads| {
            for _ in 0..8 {
                threads.spawn(|| {
                    barrier.wait();
                    frame.sse_event();
                    frame.protobuf_bytes();
                });
            }
        });
        assert_eq!(frame.encode_counts(), (1, 1));
    }

    // Tonic's uncompressed message framing is one flag byte, a four-byte
    // big-endian length, and the protobuf message bytes.
    fn grpc_data(message: &impl prost::Message) -> Vec<u8> {
        let payload = message.encode_to_vec();
        let mut data = vec![0];
        data.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        data.extend_from_slice(&payload);
        data
    }

    async fn grpc_body(
        routes: &tonic::service::Routes,
        method: &str,
        request: &impl prost::Message,
    ) -> Body {
        let response = routes
            .clone()
            .oneshot(
                Request::post(format!("/hya.v2.Events/{method}"))
                    .header("content-type", "application/grpc")
                    .body(Body::from(grpc_data(request)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(!response.headers().contains_key("grpc-status"));
        Body::new(response.into_body())
    }

    async fn first_data(mut body: Body) -> Bytes {
        tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap()
    }

    #[tokio::test]
    async fn live_wire_encodes_match_the_formats_subscribed() {
        for sse in [0, 1, 8] {
            for grpc in [0, 1, 8] {
                let app = state().await;
                let st = app.server_state();
                let session = st
                    .engine
                    .create(CreateSession {
                        parent: None,
                        agent: app.agent.name.clone(),
                        model: app.agent.model.clone(),
                        workdir: app.agent.workdir.display().to_string(),
                        project: None,
                        kind: hya_proto::SessionKind::Project,
                    })
                    .await
                    .unwrap();
                let router = crate::router(app.clone());
                let routes = crate::V2Grpc::new(app.clone()).routes();
                // Observe the very same frame without requesting either encoding.
                let mut probe = Box::pin(frame_stream(
                    st.clone(),
                    StreamScope::session(session, false),
                    0,
                    None,
                ));

                let mut sse_bodies = Vec::new();
                for i in 0..sse {
                    let path = if i % 2 == 0 {
                        format!("/v2/sessions/{session}/events/stream")
                    } else {
                        "/v2/events/stream".into()
                    };
                    let response = router
                        .clone()
                        .oneshot(Request::get(path).body(Body::empty()).unwrap())
                        .await
                        .unwrap();
                    assert_eq!(response.status(), axum::http::StatusCode::OK);
                    sse_bodies.push(response.into_body());
                }
                let mut grpc_bodies = Vec::new();
                for i in 0..grpc {
                    let body = if i % 2 == 0 {
                        grpc_body(
                            &routes,
                            "StreamSessionEvents",
                            &pb::StreamSessionEventsRequest {
                                session: session.to_string(),
                                ..Default::default()
                            },
                        )
                        .await
                    } else {
                        grpc_body(
                            &routes,
                            "StreamGlobalEvents",
                            &pb::StreamGlobalEventsRequest::default(),
                        )
                        .await
                    };
                    grpc_bodies.push(body);
                }

                let envelope = hya_proto::Envelope {
                    seq: hya_proto::EventSeq(0),
                    ts_millis: 0,
                    event: Event::TextDelta {
                        session,
                        message: hya_proto::MessageId::new(),
                        part: hya_proto::PartId::new(),
                        delta: "line 1\nline 2".into(),
                    },
                };
                let expected = pb::StreamFrame {
                    frame: Some(pb::stream_frame::Frame::Event(
                        stream_event(&envelope).unwrap(),
                    )),
                };
                st.engine.bus().publish(envelope);
                let frame = tokio::time::timeout(Duration::from_secs(5), probe.next())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(frame.frame, expected);
                assert_eq!(frame.encode_counts(), (0, 0));

                let expected_sse =
                    format!("data: {}\n\n", serde_json::to_string(&expected).unwrap());
                for body in sse_bodies {
                    assert_eq!(first_data(body).await.as_ref(), expected_sse.as_bytes());
                }
                let expected_grpc = grpc_data(&expected);
                for body in grpc_bodies {
                    assert_eq!(first_data(body).await.as_ref(), expected_grpc.as_slice());
                }

                let (protojson, protobuf) = frame.encode_counts();
                println!(
                    "wire encodes: SSE subscribers={sse} gRPC subscribers={grpc} protojson={protojson} protobuf={protobuf}"
                );
                assert_eq!(
                    (protojson, protobuf),
                    (u8::from(sse > 0), u8::from(grpc > 0))
                );
                app.shutdown().await;
            }
        }
    }

    #[tokio::test]
    async fn one_conversion_per_event_independent_of_subscriber_count() {
        for subscribers in [1, 8] {
            let app = state().await;
            let st = app.server_state();
            let mut streams = (0..subscribers)
                .map(|_| {
                    Box::pin(frame_stream(
                        st.clone(),
                        StreamScope::Global {
                            interactions_only: false,
                        },
                        0,
                        None,
                    ))
                })
                .collect::<Vec<_>>();
            st.engine.bus().publish(hya_proto::Envelope {
                seq: hya_proto::EventSeq(0),
                ts_millis: 0,
                event: Event::SessionTitled {
                    session: SessionId::new(),
                    title: "shared".into(),
                },
            });
            let mut shared = None;
            for stream in &mut streams {
                let frame = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
                    .await
                    .unwrap()
                    .unwrap();
                if let Some(first) = &shared {
                    assert!(
                        Arc::ptr_eq(first, &frame),
                        "subscriber rebuilt the shared frame"
                    );
                } else {
                    shared = Some(frame);
                }
            }
            assert_eq!(
                st.stream_conversions.load(Ordering::Relaxed),
                1,
                "conversion count with {subscribers} subscribers"
            );
            app.shutdown().await;
        }
    }
    #[tokio::test]
    async fn subscriber_excludes_events_queued_before_http_subscription() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        // The current-thread runtime cannot poll the hub between publication
        // and this ready HTTP handler. Both events stay queued until body polling.
        for since_seq in [0, 99] {
            let app = state().await;
            let router = crate::router(app.clone());
            let st = app.server_state();
            let _existing = Box::pin(frame_stream(
                st.clone(),
                StreamScope::Global {
                    interactions_only: false,
                },
                0,
                None,
            ));
            let publish = |title: &str| {
                st.engine.bus().publish(hya_proto::Envelope {
                    seq: hya_proto::EventSeq(0),
                    ts_millis: 0,
                    event: Event::SessionTitled {
                        session: SessionId::new(),
                        title: title.into(),
                    },
                })
            };
            publish("before-subscribe");
            let response = router
                .oneshot(
                    Request::get(format!("/v2/events/stream?sinceSeq={since_seq}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                st.stream_conversions.load(Ordering::Relaxed),
                0,
                "hub ran before HTTP subscription"
            );
            publish("after-subscribe");
            let mut body = response.into_body().into_data_stream();
            let first = tokio::time::timeout(std::time::Duration::from_secs(5), body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let text = std::str::from_utf8(&first).unwrap();
            assert!(
                text.contains("after-subscribe"),
                "pre-subscription event leaked: {text}"
            );
            app.shutdown().await;
        }
    }

    #[tokio::test]
    async fn subscriber_excludes_notices_queued_before_grpc_subscription() {
        let app = state().await;
        let grpc = crate::V2Grpc::new(app.clone()).routes();
        let st = app.server_state();
        st.catalog_updates
            .send(serde_json::json!({"properties":{"projectId":"before-subscribe"}}))
            .unwrap();
        let body = grpc_body(
            &grpc,
            "StreamGlobalEvents",
            &pb::StreamGlobalEventsRequest::default(),
        )
        .await;
        st.catalog_updates
            .send(serde_json::json!({"properties":{"projectId":"after-subscribe"}}))
            .unwrap();
        let data = first_data(body).await;
        let first = pb::StreamFrame::decode(&data[5..]).unwrap();
        let Some(pb::stream_frame::Frame::Event(event)) = first.frame else {
            panic!("missing event")
        };
        let Some(pb::stream_event::Payload::CatalogUpdated(notice)) = event.payload else {
            panic!("missing catalog notice")
        };
        assert_eq!(notice.project_id, "after-subscribe");
        app.shutdown().await;
    }

    #[tokio::test]
    async fn deltas_do_not_evict_catalog_notices_for_a_slow_subscriber() {
        let app = state().await;
        let st = app.server_state();
        let mut slow = Box::pin(frame_stream(
            st.clone(),
            StreamScope::Global {
                interactions_only: false,
            },
            0,
            None,
        ));
        let mut fast = Box::pin(frame_stream(
            st.clone(),
            StreamScope::Global {
                interactions_only: false,
            },
            0,
            None,
        ));
        st.catalog_updates
            .send(serde_json::json!({"properties":{"projectId":"keep-notice"}}))
            .unwrap();
        fast.next().await.unwrap();
        // The fixture's engine ring has 16 slots. Keep its input current while
        // overflowing only the slow subscriber's converted-frame ring.
        for _ in 0..33 {
            st.engine.bus().publish(hya_proto::Envelope {
                seq: hya_proto::EventSeq(0),
                ts_millis: 0,
                event: Event::TextDelta {
                    session: SessionId::new(),
                    message: hya_proto::MessageId::new(),
                    part: hya_proto::PartId::new(),
                    delta: "burst".into(),
                },
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), fast.next())
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(app.gap_fill_requests(), 0);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut requested_gap_fill = false;
            let mut saw_notice = false;
            loop {
                let frame = slow.next().await.unwrap();
                if matches!(frame.frame.frame, Some(pb::stream_frame::Frame::Resync(_))) {
                    requested_gap_fill = true;
                }
                if let Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
                    payload: Some(pb::stream_event::Payload::CatalogUpdated(notice)),
                    ..
                })) = &frame.frame.frame
                {
                    assert_eq!(notice.project_id, "keep-notice");
                    saw_notice = true;
                }
                if requested_gap_fill && saw_notice {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(app.gap_fill_requests(), 1);
        app.shutdown().await;
    }

    #[tokio::test]
    async fn busy_trackers_rediscover_turns_after_missing_their_start() {
        let app = state().await;
        let session = SessionId::new();
        let store = app.engine.store();
        store
            .append_events(
                session,
                vec![Event::SessionCreated {
                    session,
                    parent: None,
                    agent: app.agent.name.clone(),
                    model: app.agent.model.clone(),
                    workdir: app.agent.workdir.display().to_string(),
                    project: Some(hya_proto::ProjectId::new()),
                    kind: hya_proto::SessionKind::Project,
                }],
            )
            .await
            .unwrap();
        let start = store
            .append_events(
                session,
                vec![Event::MessageStarted {
                    session,
                    message: hya_proto::MessageId::new(),
                    role: hya_proto::Role::Assistant,
                    agent: None,
                    model: None,
                }],
            )
            .await
            .unwrap();
        let st = app.server_state();
        let mut projects = st.projects_updates.subscribe();
        let mut sessions = st.session_list.subscribe();
        let lease = app.engine.try_begin_turn(session).unwrap();
        // Both receivers have subscribed on this thread. Fill their ring
        // before yielding, so neither can see the only turn-boundary event.
        app.engine.publish_envelopes(start);
        for _ in 0..app.engine.bus().capacity() {
            app.engine.bus().publish(hya_proto::Envelope {
                seq: hya_proto::EventSeq(0),
                ts_millis: 0,
                event: Event::SessionTitled {
                    session,
                    title: "unrelated".into(),
                },
            });
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            projects.recv().await.unwrap();
            assert_eq!(
                sessions.recv().await.unwrap(),
                crate::session_list::SessionListNotice::Busy {
                    session,
                    busy: true
                }
            );
        })
        .await
        .unwrap();
        drop(lease);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            projects.recv().await.unwrap();
            assert_eq!(
                sessions.recv().await.unwrap(),
                crate::session_list::SessionListNotice::Busy {
                    session,
                    busy: false
                }
            );
        })
        .await
        .unwrap();
        app.shutdown().await;
    }

    async fn busy_metadata_recovers(project_watcher: bool) {
        use std::time::Duration;

        let app = state().await;
        let session = SessionId::new();
        app.engine
            .store()
            .append_events(
                session,
                vec![Event::SessionCreated {
                    session,
                    parent: None,
                    agent: app.agent.name.clone(),
                    model: app.agent.model.clone(),
                    workdir: app.agent.workdir.display().to_string(),
                    project: Some(hya_proto::ProjectId::new()),
                    kind: hya_proto::SessionKind::Project,
                }],
            )
            .await
            .unwrap();
        let mut st = ServerState::new(app.clone());
        let fault = Arc::new((
            std::sync::atomic::AtomicBool::new(true),
            tokio::sync::Notify::new(),
        ));
        st.fail_busy_read = Some(fault.clone());
        let mut projects = st.projects_updates.subscribe();
        let mut sessions = st.session_list.subscribe();
        if project_watcher {
            crate::spawn_project_busy_watcher(st);
        } else {
            crate::session_list::spawn_busy_tracker(st);
        }
        let lease = app.engine.try_begin_turn(session).unwrap();
        app.engine.publish_envelopes(vec![hya_proto::Envelope {
            seq: hya_proto::EventSeq(1),
            ts_millis: 0,
            event: Event::MessageStarted {
                session,
                message: hya_proto::MessageId::new(),
                role: hya_proto::Role::Assistant,
                agent: None,
                model: None,
            },
        }]);

        tokio::time::timeout(Duration::from_secs(5), fault.1.notified())
            .await
            .unwrap();
        assert!(projects.try_recv().is_err());
        assert!(sessions.try_recv().is_err());
        fault.0.store(false, Ordering::Relaxed);
        // Only the periodic sweep can recover the missed notice.
        tokio::time::timeout(Duration::from_secs(5), async {
            if project_watcher {
                projects.recv().await.unwrap();
            } else {
                assert_eq!(
                    sessions.recv().await.unwrap(),
                    crate::session_list::SessionListNotice::Busy {
                        session,
                        busy: true
                    }
                );
            }
        })
        .await
        .unwrap();
        drop(lease);
        app.shutdown().await;
    }

    #[tokio::test]
    async fn project_busy_notice_retries_failed_metadata_read() {
        busy_metadata_recovers(true).await;
    }

    #[tokio::test]
    async fn root_busy_notice_retries_failed_metadata_read() {
        busy_metadata_recovers(false).await;
    }

    fn project_session(
        app: &crate::AppState,
        session: SessionId,
        project: hya_proto::ProjectId,
    ) -> Event {
        Event::SessionCreated {
            session,
            parent: None,
            agent: app.agent.name.clone(),
            model: app.agent.model.clone(),
            workdir: app.agent.workdir.display().to_string(),
            project: Some(project),
            kind: hya_proto::SessionKind::Project,
        }
    }

    #[tokio::test]
    async fn list_projects_reports_busy_before_session_creation_commits() {
        use std::time::Duration;
        use tower::ServiceExt as _;

        let dir = crate::test_support::tempdir("project-busy-ram");
        let path = dir.join("events.db");
        let path = path.to_str().unwrap();
        let store =
            hya_store::SessionStore::connect_with_write_timeout(path, Duration::from_millis(100))
                .await
                .unwrap();
        let blocker = hya_store::SessionStore::connect(path).await.unwrap();
        let app = state_with_store(store.clone());
        let project = store
            .create_project("busy", &[dir.display().to_string()])
            .await
            .unwrap();
        let session = SessionId::new();
        // This connection holds the SQLite lock without submitting any events.
        let transaction = blocker.begin_transaction().await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            store.append_events(session, vec![project_session(&app, session, project.id)]),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(store.write_queue_metrics().unwrap().degraded);
        assert!(
            store
                .list_sessions_in(Some(project.id))
                .await
                .unwrap()
                .is_empty()
        );
        let lease = app.engine.try_begin_turn(session).unwrap();

        let response = crate::router(app.clone())
            .oneshot(
                axum::http::Request::get("/v2/projects")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let projects: pb::ListProjectsResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(projects.projects.len(), 1);
        assert_eq!(projects.projects[0].id, project.id.to_string());
        assert!(projects.projects[0].busy);

        drop(lease);
        transaction.rollback().await.unwrap();
        assert!(matches!(
            store.drain_for_exit(Duration::from_secs(5)).await,
            hya_store::ExitDrainReport::Recovered { .. }
        ));
        app.shutdown().await;
        drop((app, blocker, store));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn busy_trackers_retry_an_incomplete_snapshot_after_lag() {
        use hya_runtime_abi::{HostError, HostRuntime, NativeService, ServiceHealth};
        use std::time::Duration;

        struct Work(SessionId);
        #[async_trait::async_trait]
        impl NativeService for Work {
            fn id(&self) -> &str {
                "busy-fixture"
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
                self.0 == session
            }
        }

        let app = state().await;
        let session = SessionId::new();
        let store = app.engine.store();
        store
            .append_events(
                session,
                vec![project_session(&app, session, hya_proto::ProjectId::new())],
            )
            .await
            .unwrap();
        assert!(!store.in_memory_session_ids().contains(&session));
        assert!(
            store
                .list_sessions()
                .await
                .unwrap()
                .iter()
                .any(|row| row.session == session)
        );
        app.engine
            .register_native_services(vec![Arc::new(Work(session))]);

        let mut project_state = ServerState::new(app.clone());
        let mut session_state = project_state.clone();
        let new_fault = || {
            Arc::new((
                std::sync::atomic::AtomicBool::new(true),
                tokio::sync::Notify::new(),
            ))
        };
        let project_fault = new_fault();
        let session_fault = new_fault();
        project_state.fail_busy_scan = Some(project_fault.clone());
        session_state.fail_busy_scan = Some(session_fault.clone());
        let mut projects = project_state.projects_updates.subscribe();
        let mut sessions = session_state.session_list.subscribe();
        crate::spawn_project_busy_watcher(project_state);
        crate::session_list::spawn_busy_tracker(session_state);

        for _ in 0..=app.engine.bus().capacity() {
            app.engine.bus().publish(hya_proto::Envelope {
                seq: hya_proto::EventSeq(0),
                ts_millis: 0,
                event: Event::SessionTitled {
                    session,
                    title: "fill the ring".into(),
                },
            });
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(project_fault.1.notified(), session_fault.1.notified());
        })
        .await
        .unwrap();
        assert!(projects.try_recv().is_err());
        assert!(sessions.try_recv().is_err());
        project_fault.0.store(false, Ordering::Relaxed);
        session_fault.0.store(false, Ordering::Relaxed);
        // No lifecycle signal names the session after the listing recovers.
        tokio::time::timeout(Duration::from_secs(5), async {
            projects.recv().await.unwrap();
            assert_eq!(
                sessions.recv().await.unwrap(),
                crate::session_list::SessionListNotice::Busy {
                    session,
                    busy: true
                }
            );
        })
        .await
        .unwrap();
        app.shutdown().await;
    }

    #[tokio::test]
    async fn interaction_only_subscribers_do_not_convert_text_deltas() {
        let app = state().await;
        let st = app.server_state();
        let mut stream = Box::pin(frame_stream(
            st.clone(),
            StreamScope::Global {
                interactions_only: true,
            },
            0,
            None,
        ));
        let session = SessionId::new();
        for (seq, event) in [
            (
                0,
                Event::TextDelta {
                    session,
                    message: hya_proto::MessageId::new(),
                    part: hya_proto::PartId::new(),
                    delta: "unobserved".into(),
                },
            ),
            (
                1,
                Event::SessionCreated {
                    session,
                    parent: None,
                    agent: app.agent.name.clone(),
                    model: app.agent.model.clone(),
                    workdir: app.agent.workdir.display().to_string(),
                    project: None,
                    kind: hya_proto::SessionKind::Project,
                },
            ),
        ] {
            st.engine.bus().publish(hya_proto::Envelope {
                seq: hya_proto::EventSeq(seq),
                ts_millis: 0,
                event,
            });
        }
        // The root list event fences the preceding delta for this session.
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            &frame.frame.frame,
            Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
                seq: 1,
                ..
            }))
        ));
        assert_eq!(st.stream_conversions.load(Ordering::Relaxed), 1);
        app.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_joins_server_services_and_reaper_children() {
        let app = state().await;
        let engine = Arc::downgrade(&app.engine);
        let (permission, asks) = PermissionPlane::new(PermissionRules::default());
        let (questions, receiver) = hya_tool::InteractionPlane::new();
        let app = app
            .with_permission_requests(asks)
            .with_question_requests(receiver);
        let router = crate::router(app.clone());
        let st = app.server_state();
        let service_tasks = 9 + hub::ENGINE_WORKERS;
        let reaper_children = 3;
        // Let the startup sweep finish before checking the reaper children.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while st.tasks.len() != service_tasks {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for _ in 0..reaper_children {
            st.watchers
                .schedule(SessionId::new(), crate::ephemeral::Wait::Startup);
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while st.tasks.len() != service_tasks + reaper_children {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            st.tasks.len(),
            service_tasks + reaper_children,
            "server services and reaper children"
        );
        app.shutdown().await;
        assert!(st.stop.is_cancelled());
        assert!(st.tasks.is_empty(), "server tasks survived shutdown");
        assert_eq!(st.permission_requests.receiver_count(), 0);
        assert_eq!(st.question_requests.receiver_count(), 0);
        assert_eq!(st.catalog_updates.receiver_count(), 0);
        assert_eq!(st.projects_updates.receiver_count(), 0);
        assert!(matches!(
            permission
                .assert(
                    hya_tool::Action::Bash,
                    hya_tool::Resource::Command("test".into())
                )
                .await,
            Err(hya_tool::PermissionError::Unavailable)
        ));
        assert!(matches!(
            questions
                .ask(
                    "test".into(),
                    hya_tool::QuestionKind::FreeText { default: None }
                )
                .await,
            Err(hya_tool::InteractionError::Unavailable)
        ));
        // Keep the request senders and router alive through the join: channel
        // closure must not be what stopped either interaction bridge.
        drop((permission, questions, router, st, app));
        assert!(
            engine.upgrade().is_none(),
            "a detached server task retained the engine"
        );
    }

    #[tokio::test]
    async fn router_retains_owner_and_last_drop_cancels_services() {
        let app = state().await;
        let router = crate::router(app.clone());
        let st = app.server_state();
        drop(app);
        assert!(!st.stop.is_cancelled(), "live router lost its task owner");
        drop(router);
        assert!(st.stop.is_cancelled());
        st.tasks.close();
        tokio::time::timeout(std::time::Duration::from_secs(5), st.tasks.wait())
            .await
            .unwrap();
        assert!(st.tasks.is_empty());
    }
}
