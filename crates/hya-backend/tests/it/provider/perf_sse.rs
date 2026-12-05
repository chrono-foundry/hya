//! E5 allocation and throughput measurements for the Chat decoder and HTTP batches.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::provider::helpers::credential;
use futures::StreamExt as _;
use hya_backend::provider::{Decoder as _, HttpProvider, OpenAiChatDecoder};
use hya_e2e::provider_test_support::request;
use hya_native_v3_wire::domain::{Event, MessageId, SessionId};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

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
const ERROR_CONTENT: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":0,"model":"gpt-5","choices":[{"index":0,"delta":{"content":"error"},"finish_reason":null}]}"#;
const REASONING: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":0,"model":"gpt-5","choices":[{"index":0,"delta":{"reasoning_content":" tok"},"finish_reason":null}]}"#;
const FINISH: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":0,"model":"gpt-5","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

fn frames_env() -> usize {
    std::env::var("PERF_FRAMES").map_or(200_000, |v| v.parse().unwrap())
}

#[test]
#[ignore = "perf-verify harness"]
fn perf_decoder_per_frame() {
    let frames = frames_env();
    for (kind, frame) in [
        ("content", CONTENT),
        ("reasoning", REASONING),
        ("error_content", ERROR_CONTENT),
    ] {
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
            if kind == "error_content" {
                assert!(ALLOCS.load(Ordering::Relaxed) - a0 < 5 * frames as u64);
            }
            println!(
                "E5a kind={kind} rep={rep} frames={frames} ns_per_frame={ns:.0} allocs_per_frame={:.1} alloc_bytes_per_frame={:.0} events_per_frame={:.2}",
                (ALLOCS.load(Ordering::Relaxed) - a0) as f64 / frames as f64,
                (BYTES.load(Ordering::Relaxed) - b0) as f64 / frames as f64,
                events as f64 / frames as f64,
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "perf-verify harness"]
async fn perf_sse_loopback() {
    measure_loopback("content", CONTENT, " tok").await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "perf-verify harness"]
async fn perf_sse_loopback_error_content() {
    measure_loopback("error_content", ERROR_CONTENT, "error").await;
}

async fn measure_loopback(kind: &str, payload: &str, token: &str) {
    const FRAMES_PER_WRITE: usize = 32;
    let frames = frames_env();
    let frame = format!("data: {payload}\n\n");
    let full = chunk(&frame.repeat(FRAMES_PER_WRITE));
    let partial = chunk(&frame.repeat(frames % FRAMES_PER_WRITE));
    let first = chunk(&format!("data: {ROLE}\n\n"));
    let last = chunk(&format!("data: {FINISH}\n\ndata: [DONE]\n\n"));
    for (mode, delay) in [("unpaced", None), ("paced", Some(Duration::from_millis(1)))] {
        for rep in 0..5 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let provider = HttpProvider::new_openai_chat(
                "openai",
                &url,
                credential("t", None),
                ["gpt-5".into()],
            )
            .unwrap();
            let (full, partial, first, last) = (&full, &partial, &first, &last);
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                socket.set_nodelay(true).unwrap();
                let mut request_buf = [0; 4096];
                let mut len = 0;
                while !request_buf[..len].windows(4).any(|w| w == b"\r\n\r\n") {
                    let read = socket.read(&mut request_buf[len..]).await.unwrap();
                    assert_ne!(read, 0);
                    len += read;
                }
                socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n").await.unwrap();
                socket.write_all(first.as_bytes()).await.unwrap();
                for _ in 0..frames / FRAMES_PER_WRITE {
                    if let Some(delay) = delay {
                        tokio::time::sleep(delay).await;
                    }
                    socket.write_all(full.as_bytes()).await.unwrap();
                }
                if !frames.is_multiple_of(FRAMES_PER_WRITE) {
                    socket.write_all(partial.as_bytes()).await.unwrap();
                }
                socket.write_all(last.as_bytes()).await.unwrap();
                socket.write_all(b"0\r\n\r\n").await.unwrap();
            };
            let client = async {
                let mut stream = provider
                    .stream_batches(request("gpt-5"), SessionId::new(), MessageId::new())
                    .await
                    .unwrap();
                let (mut batches, mut events, mut bytes, mut finishes) = (0, 0, 0, 0);
                while let Some(batch) = stream.next().await {
                    let batch = batch.unwrap();
                    batches += 1;
                    events += batch.len();
                    for event in batch {
                        match event {
                            Event::TextDelta { delta, .. } => bytes += delta.len(),
                            Event::MessageFinished { .. } => finishes += 1,
                            _ => {}
                        }
                    }
                }
                assert_eq!(bytes, frames * token.len());
                assert_eq!(finishes, 1);
                (batches, events)
            };
            let a0 = ALLOCS.load(Ordering::Relaxed);
            let b0 = BYTES.load(Ordering::Relaxed);
            let started = Instant::now();
            let ((), (batches, events)) = tokio::join!(server, client);
            let elapsed = started.elapsed().as_secs_f64();
            let allocs = ALLOCS.load(Ordering::Relaxed) - a0;
            let bytes = BYTES.load(Ordering::Relaxed) - b0;
            if kind == "error_content" {
                assert!(allocs < 5 * frames as u64);
                assert!(allocs < 10 * batches as u64);
            }
            println!(
                "E5b kind={kind} mode={mode} rep={rep} content_frames={frames} batches={batches} events={events} seconds={elapsed:.3} frames_per_s={:.0} allocs={allocs} alloc_bytes={bytes} allocs_per_frame={:.4} alloc_bytes_per_frame={:.4} allocs_per_batch={:.4} alloc_bytes_per_batch={:.4}",
                frames as f64 / elapsed,
                allocs as f64 / frames as f64,
                bytes as f64 / frames as f64,
                allocs as f64 / batches as f64,
                bytes as f64 / batches as f64,
            );
        }
    }
}

fn chunk(body: &str) -> String {
    format!("{:x}\r\n{body}\r\n", body.len())
}
