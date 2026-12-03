use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::{StreamExt as _, stream};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::Shared;

const TITLE_AGENT_MARKER: &str = "You are a title generator.";
pub(super) const MARKER: &str = "~ht:";
pub(super) const PROMPT: &str = "load-driver synthetic step ";

fn sse(delta: Value, reason: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        json!({
            "id": "load-driver", "object": "chat.completion.chunk", "created": 0,
            "model": "synthetic", "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]
        })
    )
}

const DONE: &str = "data: [DONE]\n\n";

fn response(body: Body) -> Response {
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn title_request(messages: &[Value]) -> bool {
    messages.iter().any(|message| {
        matches!(message["role"].as_str(), Some("system" | "developer"))
            && message["content"].to_string().contains(TITLE_AGENT_MARKER)
    })
}

fn tool_frame(index: u32) -> String {
    sse(
        json!({"tool_calls": [{
            "index": index, "id": format!("load-{index}"), "type": "function",
            "function": {"name": "read", "arguments": r#"{"path":"fixture.txt"}"#}
        }]}),
        None,
    )
}

fn frame_offset(tokens_sent: u32, tokens_per_sec: u32) -> Duration {
    Duration::from_secs_f64(f64::from(tokens_sent) / f64::from(tokens_per_sec))
}

pub(super) async fn completion(
    State(shared): State<Arc<Shared>>,
    axum::Json(request): axum::Json<Value>,
) -> Response {
    let Some(messages) = request["messages"].as_array() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if title_request(messages) {
        shared.activity.title_requests.fetch_add(1, Relaxed);
        return response(Body::from(format!(
            "{}{}{DONE}",
            sse(
                json!({"role":"assistant", "content":"Synthetic load"}),
                None
            ),
            sse(json!({}), Some("stop"))
        )));
    }
    let Some((prompt, index)) = messages.iter().enumerate().rev().find_map(|(i, msg)| {
        let content = &msg["content"];
        let text = content
            .as_str()
            .or_else(|| content.get(0).and_then(|part| part["text"].as_str()))?;
        (msg["role"] == "user")
            .then(|| {
                text.strip_prefix(PROMPT)?
                    .parse::<usize>()
                    .ok()
                    .map(|id| (i, id))
            })
            .flatten()
    }) else {
        return (StatusCode::BAD_REQUEST, "missing synthetic step prompt").into_response();
    };
    if index >= shared.streams.len() {
        return (StatusCode::BAD_REQUEST, "unknown synthetic stream").into_response();
    }
    let result_messages = messages[prompt + 1..]
        .iter()
        .filter(|msg| msg["role"] == "tool");
    let verified_reads = result_messages
        .clone()
        .filter(|msg| msg["content"].to_string().contains("synthetic tool result"))
        .count();
    let results = result_messages.count();
    let load = &shared.load;
    let tool_stream = index < load.tool_streams && load.tool_calls_per_step > 0;
    let calls = if tool_stream {
        load.tool_calls_per_step
    } else {
        0
    };
    let follow_up = results > 0;
    if follow_up && results != calls as usize {
        return (StatusCode::BAD_REQUEST, "incomplete synthetic tool batch").into_response();
    }
    let active = shared.activity.active.enter();
    let [roots, children, _] = load.depth_streams;
    let depth = usize::from(index >= roots) + usize::from(index >= roots + children);
    let active_depth = shared.activity.active_by_depth[depth].enter();
    shared.activity.requests.fetch_add(1, Relaxed);
    shared
        .activity
        .tool_results
        .fetch_add(results as u64, Relaxed);
    shared
        .activity
        .verified_reads
        .fetch_add(verified_reads as u64, Relaxed);
    let padding = " ".repeat(load.padding_bytes as usize);
    let tokens_per_step = if tool_stream {
        load.tool_tokens_per_step
    } else {
        load.tokens_per_step
    };
    let calls = if follow_up { 0 } else { calls };
    let tokens = stream::unfold(
        (shared, padding, Instant::now(), 0),
        move |(shared, padding, start, sent)| async move {
            let load = &shared.load;
            if follow_up || sent >= tokens_per_step {
                return None;
            }
            let count = load.tokens_per_frame.min(tokens_per_step - sent);
            let sent = sent + count;
            tokio::time::sleep_until(start + frame_offset(sent, load.tokens_per_sec)).await;
            let timestamp = shared.elapsed_us();
            let text = format!(
                "{MARKER}{index}:{timestamp}~{}{padding}",
                " x".repeat((count - 1) as usize)
            );
            shared.activity.emitted.fetch_add(1, Relaxed);
            shared.activity.tokens.fetch_add(u64::from(count), Relaxed);
            Some((
                sse(json!({"content": text}), None),
                (shared, padding, start, sent),
            ))
        },
    );
    let reason = if calls > 0 { "tool_calls" } else { "stop" };
    let tail = follow_up
        .then(|| sse(json!({"content": "Done."}), None))
        .into_iter()
        .chain([sse(json!({}), Some(reason)), DONE.to_owned()]);
    response(Body::from_stream(
        tokens
            .chain(stream::iter((0..calls).map(tool_frame)))
            .chain(stream::iter(tail))
            .map(move |frame| {
                let _active = (&active, &active_depth);
                Ok::<_, Infallible>(frame)
            }),
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn tool_script_and_pacing() {
        let frame = tool_frame(17);
        let body: Value = serde_json::from_str(frame.strip_prefix("data: ").unwrap()).unwrap();
        let call = &body["choices"][0]["delta"]["tool_calls"][0];
        assert!(frame.ends_with("\n\n"));
        assert_eq!(call["id"], "load-17");
        assert_eq!(call["function"]["name"], "read");
        assert_eq!(frame_offset(5, 5_000), Duration::from_millis(1));
        assert_eq!(DONE, "data: [DONE]\n\n");
    }

    #[tokio::test]
    async fn title_reply_bypasses_the_paced_script() {
        let shared = Arc::new(Shared::new(super::super::Load::ci()));
        let reply = completion(
            State(Arc::clone(&shared)),
            axum::Json(json!({"messages": [{"role":"system","content":TITLE_AGENT_MARKER}]})),
        )
        .await;
        let body = axum::body::to_bytes(reply.into_body(), 4096).await.unwrap();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("Synthetic load")
        );
        assert_eq!(shared.activity.title_requests.load(Relaxed), 1);
        assert_eq!(shared.activity.requests.load(Relaxed), 0);
        assert_eq!(shared.activity.active.peak.load(Relaxed), 0);
    }
}
