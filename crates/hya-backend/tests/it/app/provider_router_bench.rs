//! Shipped-architecture provider router streaming benchmark (`CHR-63`).
//!
//! Exercises the real shipped `ProviderRouter` + `HttpProvider` + `dlopen`ed
//! first-party provider `cdylib`s (`hya_backend::app::provider_kinds::first_party`),
//! comparing the in-process core `OpenAiChatProtocol` against `dlopen`ed
//! `openai-response` (`libhya_provider_openai.so`) and `anthropic`
//! (`libhya_provider_anthropic.so`) over paired alternating rounds on the same
//! host `HttpProvider` + SSE framing + Tokio runtime.
//!
//! Run in release mode (co-selecting the provider cdylibs so the lockstep ABI
//! digest matches):
//! ```sh
//! cargo test --release -p hya-backend --test it app::provider_router_bench \
//!   -p hya-provider-anthropic -p hya-provider-google \
//!   -p hya-provider-openai -p hya-provider-grok \
//!   -- --ignored --nocapture
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt as _;
use hya_backend::provider::{
    HttpProvider, OpenAiChatProtocol, Protocol, ProviderRouter, RouteCredential,
};
use hya_e2e::provider_test_support as test_support;
use hya_native_v3_wire::domain::{Event, MessageId, SessionId};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

const DELTAS_PER_STREAM: usize = 2_000;
const ROUNDS: usize = 7;
const STREAMS_PER_ROUND: usize = 10;

fn build_openai_chat_sse(deltas: usize) -> Vec<u8> {
    let mut out = String::with_capacity(deltas * 72 + 64);
    for i in 0..deltas {
        out.push_str("data: {\"choices\":[{\"delta\":{\"content\":\"tok");
        out.push_str(&i.to_string());
        out.push_str(" \"},\"finish_reason\":null}]}\n\n");
    }
    out.push_str(
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2000}}\n\ndata: [DONE]\n\n",
    );
    out.into_bytes()
}

fn build_openai_responses_sse(deltas: usize) -> Vec<u8> {
    let mut out = String::with_capacity(deltas * 72 + 128);
    for i in 0..deltas {
        out.push_str("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"tok");
        out.push_str(&i.to_string());
        out.push_str(" \"}\n\n");
    }
    out.push_str(
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2000}}}\n\n",
    );
    out.into_bytes()
}

fn build_anthropic_sse(deltas: usize) -> Vec<u8> {
    let mut out = String::with_capacity(deltas * 96 + 256);
    out.push_str("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":10}}}\n\n");
    out.push_str("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n");
    for i in 0..deltas {
        out.push_str("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"tok");
        out.push_str(&i.to_string());
        out.push_str(" \"}}\n\n");
    }
    out.push_str(
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    );
    out.push_str("event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2000}}\n\n");
    out.push_str("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
    out.into_bytes()
}

async fn start_sse_server(payload: Vec<u8>, keep_alive: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
    let response: Arc<Vec<u8>> = Arc::new({
        let header = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: {conn_hdr}\r\n\r\n",
            payload.len()
        );
        let mut buf = Vec::with_capacity(header.len() + payload.len());
        buf.extend_from_slice(header.as_bytes());
        buf.extend_from_slice(&payload);
        buf
    });
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let _ = socket.set_nodelay(true);
            let response = Arc::clone(&response);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                loop {
                    // Read HTTP headers + body for one request.
                    let mut total = 0usize;
                    let header_end = loop {
                        let Ok(n) = socket.read(&mut buf[total..]).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        total += n;
                        if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        if total == buf.len() {
                            buf.resize(buf.len() * 2, 0);
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]);
                    let content_len: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while total < header_end + content_len {
                        if total == buf.len() {
                            buf.resize(buf.len() * 2, 0);
                        }
                        let Ok(n) = socket.read(&mut buf[total..]).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        total += n;
                    }
                    if socket.write_all(&response).await.is_err() {
                        return;
                    }
                    if !keep_alive {
                        return;
                    }
                }
            });
        }
    });
    format!("http://{addr}/v1")
}

fn router_for(provider_id: &str, protocol: Arc<dyn Protocol>, base_url: &str) -> ProviderRouter {
    let route = HttpProvider::new(
        provider_id,
        protocol,
        base_url,
        Some(RouteCredential::new("bench-key", None)),
        ["bench-model".to_string()],
    )
    .unwrap();
    ProviderRouter::new().with(Arc::new(route))
}

async fn run_one_stream(router: &ProviderRouter, model_ref: &str) -> usize {
    let mut req = test_support::request(model_ref);
    req.system = Some("You are a benchmark assistant.".into());
    req.max_output_tokens = Some(4096);
    let mut stream = router
        .stream(req, SessionId::new(), MessageId::new())
        .await
        .unwrap();
    let mut deltas = 0usize;
    while let Some(item) = stream.next().await {
        if let Event::TextDelta { .. } = item.unwrap() {
            deltas += 1;
        }
    }
    assert_eq!(deltas, DELTAS_PER_STREAM, "model {model_ref} delta count");
    deltas
}

async fn run_round(router: &ProviderRouter, model_ref: &str) -> f64 {
    let start = Instant::now();
    for _ in 0..STREAMS_PER_ROUND {
        let _ = run_one_stream(router, model_ref).await;
    }
    start.elapsed().as_secs_f64() * 1_000.0 / STREAMS_PER_ROUND as f64
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "shipped-architecture provider router benchmark"]
async fn benchmark_shipped_provider_router_dlopen_vs_core() {
    // 1. Cold dlopen + ABI digest + registration of all 4 first-party provider cdylibs.
    let dlopen_start = Instant::now();
    let kinds = hya_backend::app::provider_kinds::configured()
        .await
        .unwrap();
    let dlopen_ms = dlopen_start.elapsed().as_secs_f64() * 1_000.0;

    let responses_proto = kinds
        .protocol("openai-response")
        .expect("build with -p hya-provider-openai")
        .clone();
    let anthropic_proto = kinds
        .protocol("anthropic")
        .expect("build with -p hya-provider-anthropic")
        .clone();
    assert!(kinds.protocol("google").is_some(), "google bundle loaded");
    assert!(kinds.protocol("grok-build").is_some(), "grok bundle loaded");

    println!("=== Shipped ProviderRouter + dlopen Benchmark ===");
    println!(
        "config: rounds={ROUNDS}, streams_per_round={STREAMS_PER_ROUND}, deltas_per_stream={DELTAS_PER_STREAM}"
    );
    println!("cold_dlopen_all_4_providers_ms: {dlopen_ms:.3}");

    for (mode, keep_alive) in [("http1_keepalive_reuse", true), ("http1_fresh_conn", false)] {
        let core_url = start_sse_server(build_openai_chat_sse(DELTAS_PER_STREAM), keep_alive).await;
        let openai_url =
            start_sse_server(build_openai_responses_sse(DELTAS_PER_STREAM), keep_alive).await;
        let anthropic_url =
            start_sse_server(build_anthropic_sse(DELTAS_PER_STREAM), keep_alive).await;

        let core_router = router_for("core", Arc::new(OpenAiChatProtocol), &core_url);
        let openai_router = router_for("openai_so", Arc::clone(&responses_proto), &openai_url);
        let anthropic_router =
            router_for("anthropic_so", Arc::clone(&anthropic_proto), &anthropic_url);

        // Warm up pools & allocators once before timed rounds.
        let _ = run_one_stream(&core_router, "core/bench-model").await;
        let _ = run_one_stream(&openai_router, "openai_so/bench-model").await;
        let _ = run_one_stream(&anthropic_router, "anthropic_so/bench-model").await;

        let mut core_rounds = Vec::with_capacity(ROUNDS);
        let mut openai_rounds = Vec::with_capacity(ROUNDS);
        let mut anthropic_rounds = Vec::with_capacity(ROUNDS);

        for round in 0..ROUNDS {
            let (c_ms, o_ms, a_ms) = if round % 2 == 0 {
                let c = run_round(&core_router, "core/bench-model").await;
                let o = run_round(&openai_router, "openai_so/bench-model").await;
                let a = run_round(&anthropic_router, "anthropic_so/bench-model").await;
                (c, o, a)
            } else {
                let a = run_round(&anthropic_router, "anthropic_so/bench-model").await;
                let o = run_round(&openai_router, "openai_so/bench-model").await;
                let c = run_round(&core_router, "core/bench-model").await;
                (c, o, a)
            };
            println!(
                "[{mode}] round={round} core_chat_ms={c_ms:.3} dlopen_openai_responses_ms={o_ms:.3} dlopen_anthropic_ms={a_ms:.3}"
            );
            core_rounds.push(c_ms);
            openai_rounds.push(o_ms);
            anthropic_rounds.push(a_ms);
        }

        let c_med = median(&core_rounds);
        let o_med = median(&openai_rounds);
        let a_med = median(&anthropic_rounds);
        println!(
            "[{mode}] MEDIAN_MS: core_chat={c_med:.3} dlopen_openai_responses={o_med:.3} ({:+.2}%) dlopen_anthropic={a_med:.3} ({:+.2}%)",
            ((o_med - c_med) / c_med) * 100.0,
            ((a_med - c_med) / c_med) * 100.0,
        );
    }
}
