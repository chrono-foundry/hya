#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

use std::time::Duration;

use hya_backend::provider::{CompletionRequest, Protocol, RetryConfig, RouteCredential};
use hya_e2e::provider_test_support::{CapturedRequest, request, start_scripted_server};
use hya_native_v3_wire::domain::{
    AgentName, Event, Message, MessageId, ModelRef, Part, PartId, SessionId, TokenUsage,
    ToolCallId, ToolName, ToolPartState,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

pub fn credential(token: &str, account_id: Option<&str>) -> Option<RouteCredential> {
    Some(RouteCredential::new(token, account_id.map(str::to_string)))
}

pub fn fast_retry(max_attempts: usize) -> RetryConfig {
    RetryConfig {
        max_attempts,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
    }
}

pub fn sse_ok(frames: &[&str]) -> String {
    let body: String = frames.iter().map(|f| format!("{f}\n\n")).collect();
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

pub fn json_ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

pub fn catalog_headers(req: &CapturedRequest) -> Vec<&str> {
    req.headers
        .lines()
        .filter(|l| {
            !l.starts_with("GET ")
                && !l.starts_with("host: ")
                && *l != "accept: application/json"
                && !l.is_empty()
        })
        .collect()
}

pub async fn start_sse_server(response: String) -> (String, oneshot::Receiver<CapturedRequest>) {
    let raw = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{response}"
    );
    let (url, _, reqs) = start_scripted_server(vec![raw]).await;
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        loop {
            if let Some(captured) = reqs.lock().unwrap().pop() {
                let _ = tx.send(captured);
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    (url, rx)
}

pub async fn captured_request(rx: oneshot::Receiver<CapturedRequest>) -> CapturedRequest {
    tokio::time::timeout(Duration::from_secs(3), rx)
        .await
        .unwrap()
        .unwrap()
}

pub fn decode_frames(protocol: &dyn Protocol, frames: &[&str]) -> Vec<Event> {
    let mut decoder = protocol.decoder(SessionId::new(), MessageId::new(), None);
    let mut out = Vec::new();
    for frame in frames {
        out.extend(decoder.push(frame).unwrap());
    }
    out.extend(decoder.finish().unwrap());
    out
}

pub fn summarize(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .map(|e| match e {
            Event::TextStart { .. } => "text_start".into(),
            Event::TextDelta { delta, .. } => format!("text_delta:{delta}"),
            Event::TextEnd { .. } => "text_end".into(),
            Event::ReasoningStart { .. } => "reasoning_start".into(),
            Event::ReasoningDelta { delta, .. } => format!("reasoning_delta:{delta}"),
            Event::ReasoningEnd { .. } => "reasoning_end".into(),
            Event::ToolInputStart { name, .. } => format!("tool_start:{name}"),
            Event::ToolInputDelta { .. } => "tool_input_delta".into(),
            Event::ToolCallRequested { name, input, .. } => format!("tool_call:{name}:{input}"),
            Event::MessageFinished { finish, .. } => format!("finish:{finish:?}"),
            other => format!("other:{other:?}"),
        })
        .collect()
}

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
        .filter_map(|l| l.strip_prefix("text_delta:"))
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
    let finished = decode_frames(protocol, usage_frames)
        .into_iter()
        .find_map(|e| match e {
            Event::MessageFinished { tokens, .. } => tokens,
            _ => None,
        });
    assert_eq!(finished, Some(usage), "{kind} usage");
}

pub mod tool_images {
    use super::*;

    pub const PNG: &str = "data:image/png;base64,iVBORw0KGgo=";
    pub const READ_TEXT: &str = "Image file (image/png, 8 bytes).";
    pub const NOT_SHOWN: &str = "(image/png) is not shown to you";
    const NOT_ATTACHED: &str = "An image is sent to you only in the request right after the call \
         that produced it; later requests, like this one, carry this note instead. This is the \
         normal course, not a failure. To look at the image of this result (image/png), make the \
         call again";
    const NOT_FITTED: &str = "(image/png) was not shown: this step's images exceed";

    pub fn tool(name: &str, output: Value) -> Part {
        Part::Tool {
            id: PartId::new(),
            call_id: ToolCallId::new(),
            name: ToolName::new(name),
            state: ToolPartState::Completed {
                input: json!({"path": "board.png"}),
                output,
                time_ms: 1,
            },
            provider_data: None,
        }
    }

    pub fn read_image() -> Part {
        tool(
            "read",
            json!({
                "title": "board.png",
                "output": READ_TEXT,
                "metadata": {"preview": "Image read successfully", "truncated": false, "loaded": []},
                "attachments": [{"type": "file", "mime": "image/png", "url": PNG}],
            }),
        )
    }

    pub fn continuing(steps: Vec<Vec<Part>>) -> CompletionRequest {
        let last_step_start = steps[..steps.len() - 1].iter().map(Vec::len).sum();
        CompletionRequest {
            messages: vec![
                Message::User {
                    id: MessageId::new(),
                    parts: vec![text("what is on board.png?")],
                },
                Message::Assistant {
                    id: MessageId::new(),
                    agent: AgentName::new("build"),
                    model: ModelRef::new("m"),
                    parts: steps.concat(),
                    finish: None,
                    tokens: None,
                    last_round: None,
                    last_step_start: Some(last_step_start),
                },
            ],
            ..request("m")
        }
    }

    pub fn text(t: &str) -> Part {
        Part::Text {
            id: PartId::new(),
            text: t.into(),
        }
    }

    fn url(len: usize) -> String {
        format!("data:image/png;base64,iVBORw0KGgoA{}", "A".repeat(len - 34))
    }

    fn read_page(n: usize, data_url: &str) -> Part {
        tool(
            "read",
            json!({
                "title": format!("page{n}.png"),
                "output": format!("Image file page{n}."),
                "metadata": {},
                "attachments": [{"type": "file", "mime": "image/png", "url": data_url}],
            }),
        )
    }

    fn pages(steps: &[&[&str]]) -> Vec<Vec<Part>> {
        let mut n = 0;
        steps
            .iter()
            .map(|urls| {
                urls.iter()
                    .map(|u| {
                        n += 1;
                        read_page(n, u)
                    })
                    .collect()
            })
            .collect()
    }

    fn inspect(value: &Value, needle: Option<&str>) -> (usize, Vec<String>, bool) {
        fn walk(v: &Value, n: &mut usize, t: &mut Vec<String>, nd: Option<&str>, seen: &mut bool) {
            match v {
                Value::String(s) => {
                    if nd.is_some_and(|nd| s.ends_with(nd)) {
                        *seen = true;
                    }
                    if s.starts_with("data:image/png;base64,iVBORw0KGgo")
                        || s.starts_with("iVBORw0KGgo")
                    {
                        *n += 1;
                    } else if s.len() < 4096 {
                        t.push(s.clone());
                    }
                }
                Value::Array(a) => a.iter().for_each(|x| walk(x, n, t, nd, seen)),
                Value::Object(m) => m.values().for_each(|x| walk(x, n, t, nd, seen)),
                _ => {}
            }
        }
        let (mut n, mut t, mut seen) = (0, Vec::new(), false);
        walk(value, &mut n, &mut t, needle, &mut seen);
        (n, t, seen)
    }

    fn noticed(texts: &[String], page: usize, notice: &str) -> bool {
        let p = format!("Image file page{page}.\n\n[{notice}");
        texts.iter().any(|t| t.contains(&p))
    }

    fn enc(
        p: &dyn Protocol,
        steps: Vec<Vec<Part>>,
        nd: Option<&str>,
    ) -> (usize, Vec<String>, bool) {
        inspect(
            &p.encode_for_model(&continuing(steps), None, true).unwrap(),
            nd,
        )
    }

    pub fn assert_not_sent_again(later: &Value) {
        let (n, texts, _) = inspect(later, None);
        assert_eq!(n, 0, "image should not be re-sent: {texts:?}");
        let exp = format!("{READ_TEXT}\n\n[{NOT_ATTACHED}");
        assert!(
            texts.iter().any(|t| t.contains(&exp)),
            "missing not-attached notice: {texts:?}"
        );
    }

    pub fn assert_tool_result_image_budget(protocol: &dyn Protocol) {
        let (big, over, a, b) = (
            url(900 * 1024 + 2),
            url(3 * 1024 * 1024 + 2),
            url(1_048_578),
            url(1_048_574),
        );
        let nf = format!("The image attached to this result {NOT_FITTED}");
        let (n, t, _) = enc(protocol, pages(&[&[&big, &big]]), None);
        assert!(
            n == 2
                && t.iter()
                    .all(|s| !s.contains(NOT_ATTACHED) && !s.contains(NOT_FITTED))
        );
        assert_eq!(enc(protocol, pages(&[&[&a, &b]]), None).0, 2);
        let (n, t, _) = enc(protocol, pages(&[&[&a, &a]]), None);
        assert!(n == 1 && noticed(&t, 2, &nf));
        let (n, t, _) = enc(protocol, pages(&[&[&big, &big, &big, PNG]]), None);
        assert!(n == 2 && noticed(&t, 3, &nf) && noticed(&t, 4, &nf));
        let (n, t, saw) = enc(protocol, pages(&[&[&over, PNG]]), Some(&over[22..]));
        assert!(n == 1 && saw && noticed(&t, 2, &nf));
    }

    pub fn assert_images_follow_latest_tool_round(protocol: &dyn Protocol) {
        let big = url(900 * 1024 + 2);
        let first = vec![vec![
            Part::Reasoning {
                id: PartId::new(),
                text: "look at the board".into(),
                provider_data: None,
            },
            read_page(1, PNG),
            text("Reading the board."),
        ]];
        assert_eq!(enc(protocol, first, None).0, 1);
        let (n, t, saw) = enc(protocol, pages(&[&[PNG], &[&big]]), Some(&big[22..]));
        assert!(n == 1 && saw && noticed(&t, 1, NOT_ATTACHED));
        for after in [vec![text("Done.")], Vec::new()] {
            let mut steps = pages(&[&[PNG], &[&big]]);
            steps.push(after);
            let (n, t, _) = enc(protocol, steps, None);
            assert!(n == 0 && noticed(&t, 1, NOT_ATTACHED) && noticed(&t, 2, NOT_ATTACHED));
        }
    }
}
