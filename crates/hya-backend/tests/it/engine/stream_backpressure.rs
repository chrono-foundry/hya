#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use hya_backend::core_kernel::{
    CoreError,
    kernel::{Emit, round},
};
use hya_backend::engine::SessionStoreExt as _;
use hya_backend::provider::{CompletionRequest, HttpProvider, OpenAiChatProtocol};
use hya_backend::store::SessionStore;
use hya_native_v3_wire::domain::{Event, FinishReason, MessageId, ModelRef, SessionId};
use serde_json::{Value, json};
use sqlx::{Connection as _, sqlite::SqliteConnectOptions};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::{Notify, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Live {
    started: Notify,
    appended: Notify,
    committing: Notify,
    input: Mutex<String>,
}

struct StoreEmit {
    store: SessionStore,
    live: Arc<Live>,
}

impl Emit for StoreEmit {
    fn emit<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.store.append_events(session, events).await?;
            Ok(())
        })
    }

    fn emit_before_tools<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.live.committing.notify_one();
            self.store
                .commit_before_tools(None, session, events, cancel)
                .await?;
            Ok(())
        })
    }

    fn live(&self, event: Event) {
        match event {
            Event::ToolInputStart { .. } => self.live.started.notify_one(),
            Event::ToolInputDelta { delta, .. } => {
                self.live.input.lock().unwrap().push_str(&delta);
                self.live.appended.notify_one();
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn http_tool_input_streams_while_its_durable_batch_waits_for_sqlite() {
    let dir = crate::engine::support::TestDir::new("http-backpressure");
    let db = dir.path().join("turn.db");
    let store =
        SessionStore::connect_with_write_timeout(db.to_str().unwrap(), Duration::from_secs(10))
            .await
            .unwrap();
    // Use the production 1 MiB budget. In the first round one oversized decoded batch
    // claims all of it, with the peer silent until released. In the second
    // round only one normal batch fits, with one additional batch of lookahead.
    for oversized in [true, false] {
        timeout(
            Duration::from_secs(15),
            stalled_round(&store, &db, oversized),
        )
        .await
        .unwrap();
    }
}

async fn stalled_round(store: &SessionStore, db: &std::path::Path, oversized: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let first = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call\",\"function\":{\"name\":\"write\"}}]}}]}\n\n";
    let chunks: Vec<String> = (0..8)
        .map(|index| {
            let head = if index == 0 { "{\"text\":\"" } else { "" };
            let tail = if index == 7 { "\"}" } else { "" };
            // Keep the wire frame under the limit while the decoded batch,
            // including its event storage, claims the full queue budget.
            let bytes = if oversized && index == 0 {
                1024 * 1024 - 256
            } else {
                600 * 1024
            };
            format!("{head}{index}{}{tail}", "x".repeat(bytes))
        })
        .collect();
    let expected_input = chunks.concat();
    let expected: Value = serde_json::from_str(&expected_input).unwrap();
    let mut frames: Vec<_> = chunks
        .into_iter()
        .map(|arguments| {
            let chunk = json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"function":{"arguments":arguments}}
            ]}}]});
            format!("data: {chunk}\n\n")
        })
        .collect();
    let final_frames =
        "data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
    let byte_count =
        first.len() + frames.iter().map(String::len).sum::<usize>() + final_frames.len();
    let (burst, begin_burst) = oneshot::channel();
    let (resume, resume_peer) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            assert!(socket.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = value.trim().parse().unwrap();
            }
        }
        socket
            .read_exact(&mut vec![0; content_length])
            .await
            .unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {byte_count}\r\nConnection: close\r\n\r\n"
        );
        let socket = socket.get_mut();
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(first.as_bytes()).await.unwrap();
        begin_burst.await.unwrap();
        socket.write_all(frames.remove(0).as_bytes()).await.unwrap();
        resume_peer.await.unwrap();
        for frame in frames {
            socket.write_all(frame.as_bytes()).await.unwrap();
        }
        socket.write_all(final_frames.as_bytes()).await.unwrap();
    });

    let provider = HttpProvider::new(
        "observed",
        Arc::new(OpenAiChatProtocol),
        &url,
        None,
        ["m".into()],
    )
    .unwrap()
    .with_idle_timeout(Duration::from_secs(1));
    let session = SessionId::new();
    let message = MessageId::new();
    let model = ModelRef::new("observed/m");
    // The second writer holds SQLite's write lock throughout live streaming.
    let mut writer =
        sqlx::SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(db))
            .await
            .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut writer)
        .await
        .unwrap();
    let stream = provider
        .stream_batches(
            CompletionRequest {
                model: model.clone(),
                system: None,
                messages: Vec::new(),
                tools: Vec::new(),
                temperature: None,
                max_output_tokens: None,
                reasoning: None,
                headers: Default::default(),
                account_selector: None,
                skip_transient_retry: false,
            },
            session,
            message,
        )
        .await
        .unwrap();
    let live = Arc::new(Live::default());
    let emitter = StoreEmit {
        store: store.clone(),
        live: live.clone(),
    };
    let collecting = tokio::spawn(async move {
        round::collect_batches(
            &emitter,
            None,
            session,
            message,
            0,
            &model,
            stream,
            &CancellationToken::new(),
        )
        .await
    });
    live.started.notified().await;
    burst.send(()).unwrap();
    live.appended.notified().await;
    assert!(!live.input.lock().unwrap().is_empty());
    assert!(store.replay(session).await.unwrap().is_empty());

    resume.send(()).unwrap();
    live.committing.notified().await;
    assert!(!collecting.is_finished());
    assert!(store.replay(session).await.unwrap().is_empty());
    sqlx::query("ROLLBACK").execute(&mut writer).await.unwrap();
    let result = collecting
        .await
        .unwrap()
        .unwrap_or_else(|failure| panic!("{}", failure.error));
    assert_eq!(result.finish, FinishReason::ToolCalls);
    let [call] = result.tool_calls.as_slice() else {
        panic!("expected one complete call");
    };
    assert!(
        call.input == expected,
        "the completed call preserved every input fragment"
    );
    // The request supersedes a still-pending input fragment, so live input is
    // a prefix; the durable request below carries the complete input.
    let live_input = live.input.lock().unwrap().clone();
    assert!(
        !live_input.is_empty() && expected_input.starts_with(&live_input),
        "live input fragments form a prefix of the complete input"
    );
    let events = store.replay(session).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|entry| matches!(entry.event, Event::ToolInputStart { .. }))
            .count(),
        1
    );
    assert_eq!(
        events.iter().filter(|entry| matches!(&entry.event, Event::ToolCallRequested { input, .. } if input == &expected)).count(),
        1
    );
    peer.await.unwrap();
}
