//! Fixtures for provider and protocol tests: scripted providers, local HTTP
//! servers that capture requests, stub protocols, and canonical decoding
//! assertions.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hya_native_v3_wire::domain::{
    AgentName, Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, SessionId,
    TokenUsage, ToolCallId, ToolName, ToolPartState,
};
use hya_provider::{
    CompletionRequest, Decoder, OpenAiChatProtocol, Protocol, ProviderError, ProviderKindEntry,
    ProviderKinds, ReasoningEffort, RetryConfig, RouteCredential,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// Scripted provider fixtures ([`FakeProvider`], [`FakeStep`]).
pub mod fake;
/// Shared assertions for tool-result image replay and byte budgets.
pub mod tool_images;

pub use fake::{FakeProvider, FakeStep};

/// One HTTP request a test server received.
#[derive(Debug)]
pub struct CapturedRequest {
    /// Request line, headers, and body as received.
    pub raw: String,
    /// Request line and headers (up to and including the blank line).
    pub headers: String,
    /// Request body.
    pub body: String,
}

fn content_length(headers: &str) -> usize {
    headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or(0)
}

/// Read one request (headers and `content-length` body) from `socket`.
pub async fn read_full_request(socket: &mut TcpStream) -> CapturedRequest {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n != 0, "socket closed before request headers");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let body_len = content_length(&headers);
    while buf.len() < header_end + body_len {
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n != 0, "socket closed before request body");
        buf.extend_from_slice(&chunk[..n]);
    }
    let body_end = header_end + body_len;
    CapturedRequest {
        raw: String::from_utf8_lossy(&buf[..body_end]).to_string(),
        headers,
        body: String::from_utf8_lossy(&buf[header_end..body_end]).to_string(),
    }
}

/// Wait (at most 3s) for the request a [`start_sse_server`] captured.
pub async fn captured_request(request_rx: oneshot::Receiver<CapturedRequest>) -> CapturedRequest {
    tokio::time::timeout(Duration::from_secs(3), request_rx)
        .await
        .unwrap()
        .unwrap()
}

/// Serve one request with an SSE `200 OK` whose body is `response`; returns
/// the base URL and the captured request.
pub async fn start_sse_server(response: String) -> (String, oneshot::Receiver<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let captured = read_full_request(&mut socket).await;
        let _ = tx.send(captured);
        let _ = socket
            .write_all(
                format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{response}")
                    .as_bytes(),
            )
            .await;
    });
    (format!("http://{addr}"), rx)
}

/// Serve one connection per entry of `responses` (raw HTTP responses), in
/// order; returns the base URL, the connection count, and the captured requests.
pub async fn start_scripted_server(
    responses: Vec<String>,
) -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<CapturedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sc = Arc::clone(&connections);
    let sr = Arc::clone(&requests);
    tokio::spawn(async move {
        for response in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            sc.fetch_add(1, Ordering::SeqCst);
            let captured = read_full_request(&mut socket).await;
            sr.lock().unwrap().push(captured);
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (format!("http://{addr}"), connections, requests)
}

struct StubProtocol(String);

impl Protocol for StubProtocol {
    fn kind(&self) -> &str {
        &self.0
    }

    fn description(&self) -> &str {
        "stub protocol (OpenAI Chat wire)"
    }

    fn endpoint_url(&self, base: &str, model: &str) -> String {
        OpenAiChatProtocol.endpoint_url(base, model)
    }

    fn encode(&self, req: &CompletionRequest) -> Result<Value, ProviderError> {
        OpenAiChatProtocol.encode(req)
    }

    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn Decoder> {
        OpenAiChatProtocol.decoder(session, message, reasoning)
    }
}

/// A protocol registered under `label` that speaks the OpenAI Chat wire.
#[must_use]
pub fn stub_protocol(label: &str) -> Arc<dyn Protocol> {
    Arc::new(StubProtocol(label.to_string()))
}

/// The core kinds plus a [`stub_protocol`] under each of `labels`, for tests
/// that need kind labels whose bundles they cannot load.
#[must_use]
pub fn stub_kinds(labels: &[&str]) -> ProviderKinds {
    let mut kinds = ProviderKinds::core();
    for label in labels {
        kinds
            .register(
                "test",
                ProviderKindEntry {
                    protocol: stub_protocol(label),
                    auth_flow: None,
                },
            )
            .unwrap();
    }
    kinds
}

/// Decode SSE data `frames` with a fresh decoder of `protocol`.
pub fn decode_frames(protocol: &dyn Protocol, frames: &[&str]) -> Vec<Event> {
    let mut decoder = protocol.decoder(SessionId::new(), MessageId::new(), None);
    let mut out = Vec::new();
    for frame in frames {
        out.extend(decoder.push(frame).unwrap());
    }
    out.extend(decoder.finish().unwrap());
    out
}

/// One line per event: the shape canonical decoding is compared on.
#[must_use]
pub fn summarize(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .map(|e| match e {
            Event::TextStart { .. } => "text_start".to_string(),
            Event::TextDelta { delta, .. } => format!("text_delta:{delta}"),
            Event::TextEnd { .. } => "text_end".to_string(),
            Event::ReasoningStart { .. } => "reasoning_start".to_string(),
            Event::ReasoningDelta { delta, .. } => format!("reasoning_delta:{delta}"),
            Event::ReasoningEnd { .. } => "reasoning_end".to_string(),
            Event::ToolInputStart { name, .. } => format!("tool_start:{name}"),
            Event::ToolInputDelta { .. } => "tool_input_delta".to_string(),
            Event::ToolCallRequested { name, input, .. } => format!("tool_call:{name}:{input}"),
            Event::MessageFinished { finish, .. } => format!("finish:{finish:?}"),
            other => format!("other:{other:?}"),
        })
        .collect()
}

/// Assert that `protocol` decodes into the canonical event shapes:
/// `text_frames` answer "Hello world" and stop, `tool_frames` call `read`
/// with `{"path":"/tmp/a"}`, and `usage_frames` finish with `usage`.
pub fn assert_canonical_text_tool_usage(
    protocol: &dyn Protocol,
    text_frames: &[&str],
    tool_frames: &[&str],
    usage_frames: &[&str],
    usage: TokenUsage,
) {
    let kind = protocol.kind();
    let text = summarize(&decode_frames(protocol, text_frames));
    let answer: String = text
        .iter()
        .filter_map(|line| line.strip_prefix("text_delta:"))
        .collect();
    assert_eq!(answer, "Hello world", "{kind} text");
    assert_eq!(
        text.first().map(String::as_str),
        Some("text_start"),
        "{kind}"
    );
    assert_eq!(
        text.iter()
            .rev()
            .take(2)
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["finish:Stop", "text_end"],
        "{kind} text"
    );

    let tool = summarize(&decode_frames(protocol, tool_frames));
    assert_eq!(
        tool.first().map(String::as_str),
        Some("tool_start:read"),
        "{kind}"
    );
    assert_eq!(
        tool.iter()
            .rev()
            .take(2)
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["finish:ToolCalls", "tool_call:read:{\"path\":\"/tmp/a\"}"],
        "{kind} tool"
    );

    let finished =
        decode_frames(protocol, usage_frames)
            .into_iter()
            .find_map(|event| match event {
                Event::MessageFinished { tokens, .. } => tokens,
                _ => None,
            });
    assert_eq!(finished, Some(usage), "{kind} usage");
}

/// An empty request for `model`.
#[must_use]
pub fn request(model: &str) -> CompletionRequest {
    CompletionRequest {
        model: ModelRef::new(model),
        system: None,
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
        reasoning: None,
        headers: Default::default(),
    }
}

/// The token usage of the first `MessageFinished` in `events`.
#[must_use]
pub fn finished_tokens(events: &[Event]) -> Option<TokenUsage> {
    events.iter().find_map(|event| match event {
        Event::MessageFinished { tokens, .. } => *tokens,
        _ => None,
    })
}

/// A user prompt followed by an assistant message with text `ok` and one
/// completed `read` call with `input` and output `hello`.
#[must_use]
pub fn assistant_tool_request(input: Value) -> CompletionRequest {
    CompletionRequest {
        messages: vec![
            Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "read it".to_string(),
                }],
            },
            Message::Assistant {
                id: MessageId::new(),
                agent: AgentName::new("build"),
                model: ModelRef::new("m"),
                parts: vec![
                    Part::Text {
                        id: PartId::new(),
                        text: "ok".to_string(),
                    },
                    Part::Tool {
                        id: PartId::new(),
                        call_id: ToolCallId::new(),
                        name: ToolName::new("read"),
                        state: ToolPartState::Completed {
                            input,
                            output: json!("hello"),
                            time_ms: 3,
                        },
                        provider_data: None,
                    },
                ],
                finish: None,
                tokens: None,
                last_round: None,
                last_step_start: None,
            },
        ],
        ..request("m")
    }
}

/// The input of the requested tool call and the finish reason in `events`.
#[must_use]
pub fn requested_call(events: &[Event]) -> (Value, FinishReason) {
    let input = events
        .iter()
        .find_map(|event| match event {
            Event::ToolCallRequested { input, .. } => Some(input.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool call in {:?}", summarize(events)));
    let finish = events
        .iter()
        .find_map(|event| match event {
            Event::MessageFinished { finish, .. } => Some(*finish),
            _ => None,
        })
        .unwrap();
    (input, finish)
}

/// A `200 text/event-stream` response carrying `frames` (each a full SSE
/// line such as `data: {...}`), closed after the body.
#[must_use]
pub fn sse_ok(frames: &[&str]) -> String {
    let body: String = frames.iter().map(|f| format!("{f}\n\n")).collect();
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

/// A `200 application/json` response carrying `body`.
#[must_use]
pub fn json_ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// A route credential with `token` and an optional account id.
#[must_use]
pub fn credential(token: &str, account_id: Option<&str>) -> Option<RouteCredential> {
    Some(RouteCredential::new(token, account_id.map(str::to_string)))
}

/// A retry policy of `max_attempts` with millisecond backoff.
#[must_use]
pub fn fast_retry(max_attempts: usize) -> RetryConfig {
    RetryConfig {
        max_attempts,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
    }
}

/// The header lines of a captured catalog request other than the request
/// line, `host`, and `accept: application/json`.
#[must_use]
pub fn catalog_headers(request: &CapturedRequest) -> Vec<&str> {
    request
        .headers
        .lines()
        .filter(|line| {
            !line.starts_with("GET ")
                && !line.starts_with("host: ")
                && *line != "accept: application/json"
                && !line.is_empty()
        })
        .collect()
}

/// Loopback route that forces a bearer refresh, exhausts its HTTP attempts,
/// and succeeds on the next open.
pub async fn oauth_round_retry_route(
    model: &str,
) -> (hya_provider::HttpProvider, Arc<Mutex<Vec<CapturedRequest>>>) {
    let unauthorized =
        "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    let unavailable =
        "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    let ok = sse_ok(&[
        r#"data: {"choices":[{"delta":{"content":"recovered"}}]}"#,
        r#"data: {"choices":[{"finish_reason":"stop"}]}"#,
        "data: [DONE]",
    ]);
    let (url, _, requests) =
        start_scripted_server(vec![unauthorized.into(), unavailable.into(), ok]).await;
    let refreshed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let resolver = Arc::clone(&refreshed);
    let route = hya_provider::HttpProvider::new(
        "retry",
        stub_protocol("retry-fixture"),
        &url,
        None,
        [model.to_string()],
    )
    .unwrap()
    .with_retry(fast_retry(2))
    .with_bearer_resolver(Arc::new(move || {
        let resolver = Arc::clone(&resolver);
        Box::pin(async move {
            let token = if resolver.load(Ordering::Relaxed) {
                "fresh"
            } else {
                "stale"
            };
            Ok(hya_provider::SecretString::new(token.to_string()))
        })
    }))
    .with_auth_refresher(Arc::new(move |_| {
        let refreshed = Arc::clone(&refreshed);
        Box::pin(async move {
            refreshed.store(true, Ordering::Relaxed);
            Ok(())
        })
    }));
    (route, requests)
}
