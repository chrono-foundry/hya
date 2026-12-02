#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use hya_core::{
    CoreError,
    kernel::{Emit, round},
};
use hya_proto::{Event, FinishReason, MessageId, ModelRef, SessionId};
use hya_provider::{
    CompletionRequest, Decoder, HttpProvider, OpenAiChatDecoder, OpenAiChatProtocol, Protocol,
    ProviderError, ReasoningEffort,
};
use hya_store::SessionStore;
use serde_json::{Value, json};
use sqlx::{Connection as _, sqlite::SqliteConnectOptions};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::oneshot,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

struct StoreEmit {
    store: SessionStore,
    live_input: Arc<std::sync::Mutex<String>>,
}

#[async_trait::async_trait]
impl Emit for StoreEmit {
    async fn emit(&self, session: SessionId, events: Vec<Event>) -> Result<(), CoreError> {
        self.store.append_events(session, events).await?;
        Ok(())
    }

    fn live(&self, event: Event) {
        if let Event::ToolInputDelta { delta, .. } = event {
            self.live_input.lock().unwrap().push_str(&delta);
        }
    }
}

struct ObservedProtocol(Arc<AtomicUsize>);

impl Protocol for ObservedProtocol {
    fn kind(&self) -> &str {
        "observed"
    }

    fn description(&self) -> &str {
        "OpenAI Chat with an SSE intake counter"
    }

    fn encode(&self, req: &CompletionRequest) -> Result<Value, ProviderError> {
        OpenAiChatProtocol.encode(req)
    }

    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        _: Option<ReasoningEffort>,
    ) -> Box<dyn Decoder> {
        Box::new(ObservedDecoder {
            decoder: OpenAiChatDecoder::new(session, message),
            frames: self.0.clone(),
        })
    }
}

struct ObservedDecoder {
    decoder: OpenAiChatDecoder,
    frames: Arc<AtomicUsize>,
}

impl Decoder for ObservedDecoder {
    fn push(&mut self, data: &str) -> Result<Vec<Event>, ProviderError> {
        let result = self.decoder.push(data);
        self.frames.fetch_add(1, Ordering::Relaxed);
        result
    }

    fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
        self.decoder.finish()
    }
}

#[tokio::test]
async fn http_stream_backpressures_through_round_and_write_queue() {
    let dir = crate::support::TestDir::new("http-backpressure");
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
        if oversized {
            socket.write_all(frames.remove(0).as_bytes()).await.unwrap();
            resume_peer.await.unwrap();
        }
        for frame in frames {
            socket.write_all(frame.as_bytes()).await.unwrap();
        }
        socket.write_all(final_frames.as_bytes()).await.unwrap();
    });

    let frames_read = Arc::new(AtomicUsize::new(0));
    let provider = HttpProvider::new(
        "observed",
        Arc::new(ObservedProtocol(frames_read.clone())),
        &url,
        None,
        ["m".into()],
    )
    .unwrap()
    .with_idle_timeout(Duration::from_secs(1));
    let session = SessionId::new();
    let message = MessageId::new();
    let model = ModelRef::new("observed/m");
    // A second SQLite connection blocks the head append while the write
    // timeout is still open. The round waits for durable ToolInputStart.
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
            },
            session,
            message,
        )
        .await
        .unwrap();
    let live_input = Arc::new(std::sync::Mutex::new(String::new()));
    let emitter = StoreEmit {
        store: store.clone(),
        live_input: live_input.clone(),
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
    timeout(Duration::from_secs(5), async {
        while store.write_queue_metrics().unwrap().depth != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the durable tool start should be queued");
    burst.send(()).unwrap();
    let expected_intake = if oversized { 2 } else { 3 };
    timeout(Duration::from_secs(5), async {
        while frames_read.load(Ordering::Relaxed) < expected_intake {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("provider intake should reach its byte budget");
    sleep(Duration::from_secs(2)).await;
    assert_eq!(frames_read.load(Ordering::Relaxed), expected_intake);
    assert!(!collecting.is_finished());
    assert_eq!(store.write_queue_metrics().unwrap().depth, 1);

    if oversized {
        resume.send(()).unwrap();
    }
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
    assert!(
        *live_input.lock().unwrap() == expected_input,
        "the round published every input fragment"
    );
    assert_eq!(frames_read.load(Ordering::Relaxed), 11);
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
