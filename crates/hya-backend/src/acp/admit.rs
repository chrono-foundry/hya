//! Admit a prompt into a session another turn may hold.
use agent_client_protocol::Result;
use futures::{StreamExt, stream::BoxStream};
use hya_api::sdk::Sdk;
use hya_api::v2 as pb;
use std::{collections::HashSet, time::Duration};
use tokio_util::sync::CancellationToken;

use super::api;

/// Delays between `session_busy` retries, the TUI's
/// (`packages/hya-tui/src/app/turns.ts`): a turn's run releases the session
/// just after its last `messageFinished`.
pub(super) const BUSY_BACKOFF_MS: [u64; 10] =
    [100, 150, 250, 400, 600, 800, 1000, 1000, 1000, 1000];

pub(super) type Live<'a> =
    BoxStream<'a, std::result::Result<pb::StreamFrame, hya_api::sdk::SdkError>>;

/// Admit `kind` as the session's next turn. The server has no prompt queue:
/// while another turn holds the session (another client's, or a resident
/// wake of the lead) `CreateTurn` answers `session_busy`, so the prompt
/// waits here: retried after each delay of `backoff`, then again after each
/// turn end or idle poll. `None`: `cancel` fired first.
#[allow(clippy::too_many_arguments)]
pub(super) async fn admit<'a>(
    sdk: &'a Sdk,
    session: &str,
    live: &mut Live<'a>,
    watermark: u64,
    kind: &pb::create_turn_request::Kind,
    cancel: &CancellationToken,
    mut backoff: &[u64],
    poll_idle: Duration,
) -> Result<Option<pb::TurnInfo>> {
    use pb::stream_event::Payload as P;
    let mut seen = watermark;
    // Messages known not to end a turn; one that started before `watermark`
    // may be the busy turn's answer.
    let mut not_answers = HashSet::new();
    loop {
        for delay in backoff.iter().map(Some).chain([None]) {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            match sdk.create_turn(session, kind.clone()).await {
                Ok(turn) => return Ok(Some(turn)),
                Err(hya_api::sdk::SdkError::Api { code, .. }) if code == "session_busy" => {}
                Err(error) => return Err(api(error)),
            }
            let Some(&ms) = delay else { break };
            tokio::select! {
                () = cancel.cancelled() => return Ok(None),
                () = tokio::time::sleep(Duration::from_millis(ms)) => {}
            }
        }
        backoff = &[];
        let poll = tokio::time::sleep(poll_idle);
        tokio::pin!(poll);
        loop {
            let frame = tokio::select! {
                () = cancel.cancelled() => return Ok(None),
                () = &mut poll => break,
                frame = live.next() => frame,
            };
            let event = match frame {
                Some(Ok(pb::StreamFrame {
                    frame: Some(pb::stream_frame::Frame::Event(event)),
                })) => event,
                // Lagged: a turn end may be lost, so try again now.
                Some(Ok(_)) => break,
                _ => {
                    *live = sdk.stream_session(session, seen).await.map_err(api)?;
                    tokio::select! {
                        () = cancel.cancelled() => return Ok(None),
                        () = &mut poll => {}
                    }
                    break;
                }
            };
            seen = seen.max(event.seq);
            match event.payload {
                Some(P::MessageStarted(m)) if m.role != pb::Role::Assistant as i32 => {
                    not_answers.insert(m.message);
                }
                Some(P::SessionReverted(_)) => break,
                Some(P::MessageFinished(m))
                    if m.finish != pb::FinishReason::ToolCalls as i32
                        && !not_answers.contains(&m.message) =>
                {
                    break;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A prompt that meets a busy session (a resident wake's turn holds it)
    /// waits for that turn's end on the session stream and is then admitted,
    /// instead of failing the editor's prompt.
    #[tokio::test]
    async fn a_prompt_on_a_busy_session_is_admitted_after_the_turn_ends() {
        busy_session(Some(Duration::from_secs(5)), &[]).await;
    }

    #[tokio::test]
    async fn a_prompt_is_admitted_after_a_quiet_busy_operation() {
        busy_session(None, &[1, 2]).await;
    }

    #[allow(clippy::unwrap_used)]
    async fn busy_session(finish_event: Option<Duration>, backoff: &[u64]) {
        use axum::{
            Json,
            http::StatusCode,
            response::{IntoResponse, sse},
            routing::{get, post},
        };
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        let (frames, stream) = tokio::sync::mpsc::unbounded_channel::<pb::StreamFrame>();
        let stream = Arc::new(Mutex::new(Some(stream)));
        let (attempted, mut attempts) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (ended, count) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        let app = axum::Router::new()
            .route(
                "/v2/sessions/{id}/events/stream",
                get(move || {
                    let frames = stream.lock().unwrap().take().unwrap();
                    async move {
                        sse::Sse::new(
                            tokio_stream::wrappers::UnboundedReceiverStream::new(frames).map(
                                |frame| {
                                    Ok::<_, std::convert::Infallible>(
                                        sse::Event::default()
                                            .data(serde_json::to_string(&frame).unwrap()),
                                    )
                                },
                            ),
                        )
                    }
                }),
            )
            .route(
                "/v2/sessions/{id}/turns",
                post({
                    let (ended, count) = (ended.clone(), count.clone());
                    move || {
                        count.fetch_add(1, Ordering::SeqCst);
                        let ended = ended.load(Ordering::SeqCst);
                        attempted.send(()).unwrap();
                        async move {
                            if ended {
                                Json(pb::CreateTurnResponse {
                                    turn: Some(pb::TurnInfo {
                                        id: "prompt".into(),
                                        ..Default::default()
                                    }),
                                })
                                .into_response()
                            } else {
                                let body = serde_json::json!({"error": {"code": "session_busy", "message": "busy"}});
                                (StatusCode::CONFLICT, Json(body)).into_response()
                            }
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let sdk = hya_api::sdk::Sdk::for_local_daemon(&url, "").unwrap();
        let mut live = sdk.stream_session("lead", 0).await.unwrap();
        let cancel = CancellationToken::new();
        let kind = pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
            text: "prompt".into(),
            attachments: Vec::new(),
        });
        let admitted = admit(
            &sdk,
            "lead",
            &mut live,
            0,
            &kind,
            &cancel,
            backoff,
            finish_event.unwrap_or(Duration::from_millis(25)),
        );
        tokio::pin!(admitted);
        let first = async {
            for _ in 0..=backoff.len() {
                attempts.recv().await.unwrap();
            }
            ended.store(true, Ordering::SeqCst);
            if finish_event.is_some() {
                // The wake's answer finishes (it started before the watermark).
                frames
                    .send(pb::StreamFrame {
                        frame: Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
                            seq: 1,
                            session: "lead".into(),
                            payload: Some(pb::stream_event::Payload::MessageFinished(
                                pb::MessageFinished {
                                    message: "wake".into(),
                                    finish: pb::FinishReason::Stop as i32,
                                    ..Default::default()
                                },
                            )),
                            ..Default::default()
                        })),
                    })
                    .unwrap();
            }
            std::future::pending::<()>().await;
        };
        let turn = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                turn = &mut admitted => turn,
                () = first => unreachable!(),
            }
        })
        .await
        .unwrap()
        .unwrap();
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert_eq!(turn.map(|turn| turn.id), Some("prompt".into()));
        assert_eq!(count.load(Ordering::SeqCst), backoff.len() + 2);
    }
}
