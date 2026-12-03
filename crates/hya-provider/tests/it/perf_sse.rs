//! Perf-verify E5 (throwaway): OpenAI-chat SSE decoder cost per frame, and one
//! stream's end-to-end frames/s from a loopback server sending as fast as possible.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use futures::StreamExt as _;
use hya_proto::{MessageId, SessionId};
use hya_provider::{
    Decoder as _, HttpProvider, OpenAiChatDecoder, OpenAiChatProtocol, Provider as _,
};
use hya_provider_test_support::{credential, request, sse_ok, start_scripted_server};

struct Counting;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const ROLE: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":0,"model":"gpt-5","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#;
const CONTENT: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":0,"model":"gpt-5","choices":[{"index":0,"delta":{"content":" tok"},"finish_reason":null}]}"#;
const REASONING: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":0,"model":"gpt-5","choices":[{"index":0,"delta":{"reasoning_content":" tok"},"finish_reason":null}]}"#;
const FINISH: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":0,"model":"gpt-5","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

fn frames_env() -> usize {
    std::env::var("PERF_FRAMES").map_or(200_000, |v| v.parse().unwrap())
}

#[test]
#[ignore = "perf-verify harness"]
fn perf_decoder_per_frame() {
    let frames = frames_env();
    for (kind, frame) in [("content", CONTENT), ("reasoning", REASONING)] {
        for rep in 0..5 {
            let mut decoder = OpenAiChatDecoder::new(SessionId::new(), MessageId::new());
            let _ = decoder.push(ROLE).unwrap();
            let (a0, b0) = (
                ALLOCS.load(Ordering::Relaxed),
                BYTES.load(Ordering::Relaxed),
            );
            let started = Instant::now();
            let mut events = 0;
            for _ in 0..frames {
                events += decoder.push(frame).unwrap().len();
            }
            let ns = started.elapsed().as_nanos() as f64 / frames as f64;
            println!(
                "E5a kind={kind} rep={rep} frames={frames} ns_per_frame={ns:.0} allocs_per_frame={:.1} alloc_bytes_per_frame={:.0} events_per_frame={:.2}",
                (ALLOCS.load(Ordering::Relaxed) - a0) as f64 / frames as f64,
                (BYTES.load(Ordering::Relaxed) - b0) as f64 / frames as f64,
                events as f64 / frames as f64,
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "perf-verify harness"]
async fn perf_sse_loopback() {
    let frames = frames_env();
    let mut body = vec![format!("data: {ROLE}")];
    body.extend((0..frames).map(|_| format!("data: {CONTENT}")));
    body.push(format!("data: {FINISH}"));
    body.push("data: [DONE]".into());
    let refs = body.iter().map(String::as_str).collect::<Vec<_>>();
    let response = sse_ok(&refs);
    for rep in 0..5 {
        let (url, _, _) = start_scripted_server(vec![response.clone()]).await;
        let provider = HttpProvider::new(
            "openai",
            Arc::new(OpenAiChatProtocol),
            &url,
            credential("t", None),
            ["gpt-5".into()],
        )
        .unwrap();
        let (a0, b0) = (
            ALLOCS.load(Ordering::Relaxed),
            BYTES.load(Ordering::Relaxed),
        );
        let started = Instant::now();
        let mut stream = provider
            .stream(request("gpt-5"), SessionId::new(), MessageId::new())
            .await
            .unwrap();
        let mut events = 0_u64;
        while let Some(event) = stream.next().await {
            event.unwrap();
            events += 1;
        }
        let secs = started.elapsed().as_secs_f64();
        println!(
            "E5b rep={rep} frames={} body_mb={:.1} secs={secs:.3} frames_per_s={:.0} events={events} allocs_per_frame={:.1} alloc_bytes_per_frame={:.0}",
            frames + 2,
            response.len() as f64 / 1e6,
            (frames + 2) as f64 / secs,
            (ALLOCS.load(Ordering::Relaxed) - a0) as f64 / frames as f64,
            (BYTES.load(Ordering::Relaxed) - b0) as f64 / frames as f64,
        );
    }
}
