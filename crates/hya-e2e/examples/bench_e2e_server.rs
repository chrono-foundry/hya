//! Tier 2 stress benchmark: whole-process `hya server run` E2E HTTP/SSE/projection stress
//! against a lock-free, TCP_NODELAY, paced loopback OpenAI SSE server.
//!
//! Measures:
//!   - Root ultrafast stream (5,000 tok/s) + parallel builtin `read` tool bursts (100+ calls/s)
//!   - 200+ concurrent child sessions (subagent storm) streaming + tool calls
//!   - Foreground SSE (`?includeDescendants=true`) + global SSE latency & lag/resyncs
//!   - Concurrent HTTP projection serving (`GET /v2/sessions/{id}/messages`, `GET /v2/sessions`)
//!   - Interactive action latency (`PATCH /v2/sessions/{id}`) under full load
//!   - Peak backend RSS, WAL bytes, and backlog drain
//!
//! Run (with `ulimit -n 4096`):
//!   CARGO_PROFILE_RELEASE_OPT_LEVEL=2 CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=4 \
//!     cargo run --release -p hya-e2e --example bench_e2e_server -- --hya-bin target/release/hya --json

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use hya_e2e::{BackendProcess, BackendSpec, default_backend_bin};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::time::timeout;

type BoxResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone, Debug)]
struct Config {
    hya_bin: PathBuf,
    duration_secs: u64,
    tps: u64,
    subagents: usize,
    subagent_tps: u64,
    root_tools_per_round: usize,
    child_tools_per_round: usize,
    timeout_secs: u64,
    json_out: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hya_bin: default_backend_bin(),
            duration_secs: 6,
            tps: 5_000,
            subagents: 200,
            subagent_tps: 200,
            root_tools_per_round: 40,
            child_tools_per_round: 2,
            timeout_secs: 55,
            json_out: false,
        }
    }
}

fn parse_args() -> BoxResult<Config> {
    let mut cfg = Config::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next_str = |idx: &mut usize, name: &str| -> BoxResult<String> {
            *idx += 1;
            args.get(*idx)
                .cloned()
                .ok_or_else(|| format!("missing value for {name}").into())
        };
        match flag {
            "--hya-bin" => cfg.hya_bin = PathBuf::from(next_str(&mut i, flag)?),
            "--duration-secs" => cfg.duration_secs = next_str(&mut i, flag)?.parse()?,
            "--tps" => cfg.tps = next_str(&mut i, flag)?.parse()?,
            "--subagents" => cfg.subagents = next_str(&mut i, flag)?.parse()?,
            "--subagent-tps" => cfg.subagent_tps = next_str(&mut i, flag)?.parse()?,
            "--root-tools" => cfg.root_tools_per_round = next_str(&mut i, flag)?.parse()?,
            "--child-tools" => cfg.child_tools_per_round = next_str(&mut i, flag)?.parse()?,
            "--timeout-secs" => cfg.timeout_secs = next_str(&mut i, flag)?.parse()?,
            "--json" => cfg.json_out = true,
            other => return Err(format!("unknown flag: {other}").into()),
        }
        i += 1;
    }
    Ok(cfg)
}

#[derive(Clone, Debug, Default)]
struct LatencyStats {
    samples: usize,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    over_10ms: usize,
}

impl LatencyStats {
    fn from_micros(mut samples: Vec<u64>) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        samples.sort_unstable();
        let n = samples.len();
        let at = |pct: f64| -> f64 {
            let idx = ((n - 1) as f64 * pct).ceil() as usize;
            samples[idx.min(n - 1)] as f64 / 1_000.0
        };
        let over_10ms = samples.iter().filter(|&&us| us >= 10_000).count();
        Self {
            samples: n,
            p50_ms: at(0.50),
            p95_ms: at(0.95),
            p99_ms: at(0.99),
            max_ms: samples[n - 1] as f64 / 1_000.0,
            over_10ms,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "samples": self.samples,
            "p50_ms": round3(self.p50_ms),
            "p95_ms": round3(self.p95_ms),
            "p99_ms": round3(self.p99_ms),
            "max_ms": round3(self.max_ms),
            "over_10ms": self.over_10ms,
        })
    }
}

fn round3(v: f64) -> f64 {
    (v * 1_000.0).round() / 1_000.0
}

fn read_pid_rss_mib(pid: u32) -> (f64, f64) {
    let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return (0.0, 0.0);
    };
    let mut rss = 0.0;
    let mut hwm = 0.0;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:")
            && let Some(kb) = rest.split_whitespace().next()
            && let Ok(v) = kb.parse::<f64>()
        {
            rss = v / 1024.0;
        } else if let Some(rest) = line.strip_prefix("VmHWM:")
            && let Some(kb) = rest.split_whitespace().next()
            && let Ok(v) = kb.parse::<f64>()
        {
            hwm = v / 1024.0;
        }
    }
    (rss, hwm)
}

fn wal_bytes(db_path: &std::path::Path) -> u64 {
    let wal = PathBuf::from(format!("{}-wal", db_path.display()));
    std::fs::metadata(wal).map_or(0, |m| m.len())
}

fn parse_markers(text: &str) -> Vec<u64> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("~ht:") {
        let after = &rest[pos + 4..];
        if let Some(end) = after.find('~') {
            if let Ok(ns) = after[..end].parse::<u64>() {
                out.push(ns);
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    out
}

/// Lock-free, TCP_NODELAY, paced OpenAI `/v1/chat/completions` SSE mock server.
struct FastMockLlm {
    base_url: String,
    emitted_tokens: Arc<AtomicU64>,
    emitted_tool_calls: Arc<AtomicU64>,
    observed_tool_results: Arc<AtomicU64>,
    requests_served: Arc<AtomicU64>,
    join: tokio::task::JoinHandle<()>,
}

impl Drop for FastMockLlm {
    fn drop(&mut self) {
        self.join.abort();
    }
}

#[derive(Clone)]
struct MockLlmConfig {
    epoch: Instant,
    root_tps: u64,
    root_tokens_per_round: usize,
    root_tools_per_round: usize,
    child_tps: u64,
    child_tokens_per_round: usize,
    child_tools_per_round: usize,
}

impl FastMockLlm {
    async fn start(cfg: MockLlmConfig) -> BoxResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}/v1", listener.local_addr()?);
        let emitted_tokens = Arc::new(AtomicU64::new(0));
        let emitted_tool_calls = Arc::new(AtomicU64::new(0));
        let observed_tool_results = Arc::new(AtomicU64::new(0));
        let requests_served = Arc::new(AtomicU64::new(0));

        let et = Arc::clone(&emitted_tokens);
        let etc = Arc::clone(&emitted_tool_calls);
        let otr = Arc::clone(&observed_tool_results);
        let rs = Arc::clone(&requests_served);

        let join = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let _ = socket.set_nodelay(true);
                let cfg = cfg.clone();
                let et = Arc::clone(&et);
                let etc = Arc::clone(&etc);
                let otr = Arc::clone(&otr);
                let rs = Arc::clone(&rs);
                tokio::spawn(async move {
                    let _ = handle_conn(socket, cfg, et, etc, otr, rs).await;
                });
            }
        });

        Ok(Self {
            base_url,
            emitted_tokens,
            emitted_tool_calls,
            observed_tool_results,
            requests_served,
            join,
        })
    }
}

async fn write_chunk(socket: &mut tokio::net::TcpStream, payload: &[u8]) -> std::io::Result<()> {
    let header = format!("{:x}\r\n", payload.len());
    socket.write_all(header.as_bytes()).await?;
    socket.write_all(payload).await?;
    socket.write_all(b"\r\n").await?;
    Ok(())
}

async fn handle_conn(
    socket: tokio::net::TcpStream,
    cfg: MockLlmConfig,
    emitted_tokens: Arc<AtomicU64>,
    emitted_tool_calls: Arc<AtomicU64>,
    observed_tool_results: Arc<AtomicU64>,
    requests_served: Arc<AtomicU64>,
) -> BoxResult<()> {
    let mut reader = BufReader::new(socket);
    loop {
        let mut req_line = String::new();
        let n = reader.read_line(&mut req_line).await?;
        if n == 0 {
            return Ok(());
        }
        let mut content_length = 0usize;
        let mut keep_alive = true;
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).await?;
            if read == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            let lower = line.to_ascii_lowercase();
            if let Some(v) = lower.strip_prefix("content-length:") {
                content_length = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = lower.strip_prefix("connection:")
                && v.trim().contains("close")
            {
                keep_alive = false;
            }
        }
        let mut body_bytes = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body_bytes).await?;
        }

        let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
        let messages = body["messages"].as_array();
        let is_title = messages.is_some_and(|ms| {
            ms.iter().any(|m| {
                m["role"] == "system"
                    && m["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("You are a title generator."))
            })
        });
        let last_is_tool = messages
            .and_then(|ms| ms.last())
            .is_some_and(|m| m["role"] == "tool");
        let tool_results_in_req = messages.map_or(0u64, |ms| {
            ms.iter().filter(|m| m["role"] == "tool").count() as u64
        });
        let is_root = messages.is_some_and(|ms| {
            ms.iter().any(|m| {
                m["role"] == "user"
                    && m["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("BENCH_ROOT"))
            })
        });

        let stream = reader.get_mut();
        let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: {conn_hdr}\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await?;

        if is_title {
            let chunk = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Bench\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            write_chunk(stream, chunk.as_bytes()).await?;
            stream.write_all(b"0\r\n\r\n").await?;
            stream.flush().await?;
            if !keep_alive {
                return Ok(());
            }
            continue;
        }

        requests_served.fetch_add(1, Ordering::Relaxed);

        if last_is_tool {
            observed_tool_results.fetch_add(tool_results_in_req, Ordering::Relaxed);
            let ts = cfg.epoch.elapsed().as_nanos() as u64;
            let payload = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"role\":\"assistant\",\"content\":\"done ~ht:{ts}~\"}},\"finish_reason\":null}}]}}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
            );
            write_chunk(stream, payload.as_bytes()).await?;
            emitted_tokens.fetch_add(1, Ordering::Relaxed);
            stream.write_all(b"0\r\n\r\n").await?;
            stream.flush().await?;
            if !keep_alive {
                return Ok(());
            }
            continue;
        }

        let (tps, total_tokens, tool_count) = if is_root {
            (
                cfg.root_tps.max(1),
                cfg.root_tokens_per_round,
                cfg.root_tools_per_round,
            )
        } else {
            (
                cfg.child_tps.max(1),
                cfg.child_tokens_per_round,
                cfg.child_tools_per_round,
            )
        };

        let role_chunk = b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n";
        write_chunk(stream, role_chunk).await?;

        // Pace in ~2ms frames to achieve accurate high TPS without excessive syscall overhead.
        let chunk_tokens = ((tps / 500).max(1) as usize).min(total_tokens.max(1));
        let tick_ns = (chunk_tokens as u128 * 1_000_000_000u128) / (tps as u128);
        let start = Instant::now();
        let mut sent = 0usize;
        let mut tick_idx = 0u64;
        while sent < total_tokens {
            let n_tok = (total_tokens - sent).min(chunk_tokens);
            let target = start + Duration::from_nanos((tick_idx as u128 * tick_ns) as u64);
            let now = Instant::now();
            if target > now {
                tokio::time::sleep(target - now).await;
            }
            let ts = cfg.epoch.elapsed().as_nanos() as u64;
            let body_text = format!("{} ~ht:{ts}~", " tok".repeat(n_tok));
            let line = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{body_text}\"}},\"finish_reason\":null}}]}}\n\n"
            );
            write_chunk(stream, line.as_bytes()).await?;
            emitted_tokens.fetch_add(n_tok as u64, Ordering::Relaxed);
            sent += n_tok;
            tick_idx += 1;
        }

        if tool_count > 0 {
            let mut tc_buf = String::with_capacity(tool_count * 260);
            for idx in 0..tool_count {
                let d1 = json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": idx,
                                "id": format!("call_{idx}"),
                                "type": "function",
                                "function": { "name": "read", "arguments": "" }
                            }]
                        },
                        "finish_reason": Value::Null
                    }]
                });
                let d2 = json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": idx,
                                "function": { "arguments": "{\"path\":\"fixture.txt\"}" }
                            }]
                        },
                        "finish_reason": Value::Null
                    }]
                });
                tc_buf.push_str(&format!("data: {d1}\n\ndata: {d2}\n\n"));
                emitted_tool_calls.fetch_add(1, Ordering::Relaxed);
            }
            tc_buf.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n");
            write_chunk(stream, tc_buf.as_bytes()).await?;
        } else {
            let end = b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            write_chunk(stream, end).await?;
        }
        stream.write_all(b"0\r\n\r\n").await?;
        stream.flush().await?;

        if !keep_alive {
            return Ok(());
        }
    }
}

async fn create_session(
    http: &reqwest::Client,
    base_url: &str,
    workdir: &str,
    parent: Option<&str>,
) -> BoxResult<String> {
    let mut body = json!({
        "agent": "hya-bare",
        "model": "fake/model",
        "workdir": workdir,
    });
    if let Some(p) = parent {
        body["parent"] = json!(p);
    }
    let resp = http
        .post(format!("{base_url}/v2/sessions"))
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    let v: Value = resp.json().await?;
    if !status.is_success() {
        return Err(format!("create_session {status}: {v}").into());
    }
    v["session"]["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("missing session.id in {v}").into())
}

#[derive(Debug)]
enum TurnOutcome {
    Finished,
    Failed,
    Cancelled,
    Error,
}

async fn submit_and_wait_turn(
    http: &reqwest::Client,
    base_url: &str,
    session_id: &str,
    text: &str,
    http_429: &AtomicU64,
    http_5xx: &AtomicU64,
) -> TurnOutcome {
    let Ok(resp) = http
        .post(format!("{base_url}/v2/sessions/{session_id}/turns"))
        .json(&json!({ "prompt": { "text": text } }))
        .send()
        .await
    else {
        return TurnOutcome::Error;
    };
    let status = resp.status();
    if status.as_u16() == 429 {
        http_429.fetch_add(1, Ordering::Relaxed);
        return TurnOutcome::Error;
    }
    if status.is_server_error() {
        http_5xx.fetch_add(1, Ordering::Relaxed);
        return TurnOutcome::Error;
    }
    if !status.is_success() {
        return TurnOutcome::Error;
    }
    let Ok(v) = resp.json::<Value>().await else {
        return TurnOutcome::Error;
    };
    let Some(turn_id) = v["turn"]["id"].as_str() else {
        return TurnOutcome::Error;
    };
    let Ok(wait_resp) = http
        .post(format!(
            "{base_url}/v2/sessions/{session_id}/turns/{turn_id}/wait"
        ))
        .json(&json!({}))
        .send()
        .await
    else {
        return TurnOutcome::Error;
    };
    let wstatus = wait_resp.status();
    if wstatus.is_server_error() {
        http_5xx.fetch_add(1, Ordering::Relaxed);
        return TurnOutcome::Error;
    }
    if !wstatus.is_success() {
        return TurnOutcome::Error;
    }
    let Ok(wait_body) = wait_resp.json::<Value>().await else {
        return TurnOutcome::Error;
    };
    match wait_body["state"].as_str() {
        Some("TURN_STATE_FINISHED") => TurnOutcome::Finished,
        Some("TURN_STATE_FAILED") => TurnOutcome::Failed,
        Some("TURN_STATE_CANCELLED") => TurnOutcome::Cancelled,
        _ => TurnOutcome::Error,
    }
}

fn count_received_tokens(delta: &str) -> u64 {
    (delta.matches(" tok").count() + delta.matches("done ~ht:").count()) as u64
}

#[allow(clippy::too_many_arguments)]
async fn run_sse_subscriber(
    http: reqwest::Client,
    url: String,
    root_id: String,
    epoch: Instant,
    stop: Arc<AtomicBool>,
    latencies: Arc<Mutex<Vec<u64>>>,
    frames_seen: Arc<AtomicU64>,
    resyncs: Arc<AtomicU64>,
    received_tokens: Arc<AtomicU64>,
    root_received_tokens: Arc<AtomicU64>,
) {
    let Ok(resp) = http.get(&url).send().await else {
        return;
    };
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut local = Vec::with_capacity(8192);
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let next = tokio::time::timeout(Duration::from_millis(100), stream.next()).await;
        let chunk = match next {
            Ok(Some(Ok(bytes))) => bytes,
            Ok(Some(Err(_))) | Ok(None) => break,
            Err(_) => continue,
        };
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(sep) = buf.find("\n\n") {
            let block = buf[..sep].to_owned();
            buf.drain(..sep + 2);
            for line in block.lines() {
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                frames_seen.fetch_add(1, Ordering::Relaxed);
                let Ok(v) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                if v.get("resync").is_some()
                    || v.get("lagged").is_some()
                    || v.pointer("/event/resync").is_some()
                {
                    resyncs.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(delta) = v
                    .pointer("/event/partAppended/textDelta")
                    .and_then(Value::as_str)
                {
                    let toks = count_received_tokens(delta);
                    if toks > 0 {
                        received_tokens.fetch_add(toks, Ordering::Relaxed);
                        if v.pointer("/event/session").and_then(Value::as_str)
                            == Some(root_id.as_str())
                        {
                            root_received_tokens.fetch_add(toks, Ordering::Relaxed);
                        }
                    }
                    let now_ns = epoch.elapsed().as_nanos() as u64;
                    for emit_ns in parse_markers(delta) {
                        local.push(now_ns.saturating_sub(emit_ns) / 1_000);
                    }
                }
            }
        }
    }
    latencies.lock().await.extend(local);
}

#[tokio::main]
async fn main() -> BoxResult<()> {
    let cfg = parse_args()?;
    let epoch = Instant::now();

    let mock = FastMockLlm::start(MockLlmConfig {
        epoch,
        root_tps: cfg.tps,
        root_tokens_per_round: 1_250,
        root_tools_per_round: cfg.root_tools_per_round,
        child_tps: cfg.subagent_tps,
        child_tokens_per_round: 120,
        child_tools_per_round: cfg.child_tools_per_round,
    })
    .await?;

    let mut backend = BackendProcess::headless(&BackendSpec {
        binary: cfg.hya_bin.clone(),
        fake_base_url: mock.base_url.clone(),
        global_args: vec!["--bare".into(), "--yolo".into()],
        serve_args: Vec::new(),
        env: Vec::new(),
    })?;

    // Write fixture file for builtin `read` tool; use production CPU-scaled StreamGovernorPolicy defaults.
    std::fs::write(
        backend.root.join("project/fixture.txt"),
        "benchmark fixture line 1\nbenchmark fixture line 2\n",
    )?;

    backend.reopen()?;
    let base_url = backend.url.clone();
    let workdir = backend.root.join("project").display().to_string();
    let db_path = backend.root.join("sessions.db");
    let backend_pid = backend.pid();

    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(512)
        .tcp_nodelay(true)
        .timeout(Duration::from_secs(30))
        .build()?;

    // Create root + N child sessions up front so setup isn't conflated with active storm timing.
    let root_id = create_session(&http, &base_url, &workdir, None).await?;
    let mut child_ids = Vec::with_capacity(cfg.subagents);
    for _ in 0..cfg.subagents {
        child_ids.push(create_session(&http, &base_url, &workdir, Some(&root_id)).await?);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let fg_sse_lat = Arc::new(Mutex::new(Vec::<u64>::with_capacity(16_384)));
    let fg_sse_frames = Arc::new(AtomicU64::new(0));
    let fg_sse_resyncs = Arc::new(AtomicU64::new(0));
    let fg_received_tokens = Arc::new(AtomicU64::new(0));
    let fg_root_received_tokens = Arc::new(AtomicU64::new(0));
    let gl_sse_lat = Arc::new(Mutex::new(Vec::<u64>::with_capacity(16_384)));
    let gl_sse_frames = Arc::new(AtomicU64::new(0));
    let gl_sse_resyncs = Arc::new(AtomicU64::new(0));
    let gl_received_tokens = Arc::new(AtomicU64::new(0));
    let gl_root_received_tokens = Arc::new(AtomicU64::new(0));

    let sse_client = reqwest::Client::builder().tcp_nodelay(true).build()?;
    let fg_sse_task = tokio::spawn(run_sse_subscriber(
        sse_client.clone(),
        format!("{base_url}/v2/sessions/{root_id}/events/stream?includeDescendants=true"),
        root_id.clone(),
        epoch,
        Arc::clone(&stop),
        Arc::clone(&fg_sse_lat),
        Arc::clone(&fg_sse_frames),
        Arc::clone(&fg_sse_resyncs),
        Arc::clone(&fg_received_tokens),
        Arc::clone(&fg_root_received_tokens),
    ));
    let gl_sse_task = tokio::spawn(run_sse_subscriber(
        sse_client,
        format!("{base_url}/v2/events/stream"),
        root_id.clone(),
        epoch,
        Arc::clone(&stop),
        Arc::clone(&gl_sse_lat),
        Arc::clone(&gl_sse_frames),
        Arc::clone(&gl_sse_resyncs),
        Arc::clone(&gl_received_tokens),
        Arc::clone(&gl_root_received_tokens),
    ));

    // Give SSE streams a brief moment to register before load starts.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let http_429 = Arc::new(AtomicU64::new(0));
    let http_5xx = Arc::new(AtomicU64::new(0));
    let turn_errors = Arc::new(AtomicU64::new(0));
    let turns_failed = Arc::new(AtomicU64::new(0));
    let turns_cancelled = Arc::new(AtomicU64::new(0));
    let root_turns = Arc::new(AtomicU64::new(0));
    let child_turns = Arc::new(AtomicU64::new(0));

    // Concurrent projection & interactive HTTP probes (simulating TUI refreshes + user edits under storm).
    let proj_messages_lat = Arc::new(Mutex::new(Vec::<u64>::with_capacity(2048)));
    let proj_sessions_lat = Arc::new(Mutex::new(Vec::<u64>::with_capacity(2048)));
    let interactive_lat = Arc::new(Mutex::new(Vec::<u64>::with_capacity(1024)));
    let max_messages_bytes = Arc::new(AtomicU64::new(0));

    let probe_task = {
        let http = http.clone();
        let base_url = base_url.clone();
        let root_id = root_id.clone();
        let stop = Arc::clone(&stop);
        let proj_messages_lat = Arc::clone(&proj_messages_lat);
        let proj_sessions_lat = Arc::clone(&proj_sessions_lat);
        let interactive_lat = Arc::clone(&interactive_lat);
        let max_messages_bytes = Arc::clone(&max_messages_bytes);
        let http_5xx = Arc::clone(&http_5xx);
        tokio::spawn(async move {
            let mut m_lat = Vec::with_capacity(512);
            let mut s_lat = Vec::with_capacity(512);
            let mut i_lat = Vec::with_capacity(256);
            let mut interval = tokio::time::interval(Duration::from_millis(50));
            let mut tick = 0u64;
            while !stop.load(Ordering::Relaxed) {
                interval.tick().await;
                tick += 1;
                let t0 = Instant::now();
                if let Ok(r) = http
                    .get(format!("{base_url}/v2/sessions/{root_id}/messages"))
                    .send()
                    .await
                {
                    if r.status().is_server_error() {
                        http_5xx.fetch_add(1, Ordering::Relaxed);
                    }
                    if let Ok(b) = r.bytes().await {
                        max_messages_bytes.fetch_max(b.len() as u64, Ordering::Relaxed);
                        m_lat.push(t0.elapsed().as_micros() as u64);
                    }
                }
                if tick.is_multiple_of(2) {
                    let t1 = Instant::now();
                    if let Ok(r) = http.get(format!("{base_url}/v2/sessions")).send().await {
                        if r.status().is_server_error() {
                            http_5xx.fetch_add(1, Ordering::Relaxed);
                        }
                        if r.bytes().await.is_ok() {
                            s_lat.push(t1.elapsed().as_micros() as u64);
                        }
                    }
                }
                if tick.is_multiple_of(4) {
                    let t2 = Instant::now();
                    if let Ok(r) = http
                        .patch(format!("{base_url}/v2/sessions/{root_id}"))
                        .json(&json!({ "title": format!("bench-{tick}") }))
                        .send()
                        .await
                    {
                        if r.status().is_server_error() {
                            http_5xx.fetch_add(1, Ordering::Relaxed);
                        }
                        if r.bytes().await.is_ok() {
                            i_lat.push(t2.elapsed().as_micros() as u64);
                        }
                    }
                }
            }
            proj_messages_lat.lock().await.extend(m_lat);
            proj_sessions_lat.lock().await.extend(s_lat);
            interactive_lat.lock().await.extend(i_lat);
        })
    };

    // Resource sampler (backend RSS + WAL).
    let peak_wal = Arc::new(AtomicU64::new(0));
    let peak_rss_bits = Arc::new(AtomicU64::new(0));
    let res_task = {
        let stop = Arc::clone(&stop);
        let db_path = db_path.clone();
        let peak_wal = Arc::clone(&peak_wal);
        let peak_rss_bits = Arc::clone(&peak_rss_bits);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            while !stop.load(Ordering::Relaxed) {
                interval.tick().await;
                peak_wal.fetch_max(wal_bytes(&db_path), Ordering::Relaxed);
                let (_rss, hwm) = read_pid_rss_mib(backend_pid);
                peak_rss_bits.fetch_max((hwm * 1000.0) as u64, Ordering::Relaxed);
            }
        })
    };

    let load_start = Instant::now();
    let root_stop = Arc::new(AtomicBool::new(false));

    // Root turn driver (5,000 TPS + 40 parallel `read` calls per round).
    let root_task = {
        let http = http.clone();
        let base_url = base_url.clone();
        let root_id = root_id.clone();
        let root_stop = Arc::clone(&root_stop);
        let http_429 = Arc::clone(&http_429);
        let http_5xx = Arc::clone(&http_5xx);
        let turn_errors = Arc::clone(&turn_errors);
        let turns_failed = Arc::clone(&turns_failed);
        let turns_cancelled = Arc::clone(&turns_cancelled);
        let root_turns = Arc::clone(&root_turns);
        tokio::spawn(async move {
            let mut n = 0u64;
            while !root_stop.load(Ordering::Relaxed) {
                n += 1;
                match submit_and_wait_turn(
                    &http,
                    &base_url,
                    &root_id,
                    &format!("BENCH_ROOT round {n}"),
                    &http_429,
                    &http_5xx,
                )
                .await
                {
                    TurnOutcome::Finished => {
                        root_turns.fetch_add(1, Ordering::Relaxed);
                    }
                    TurnOutcome::Failed => {
                        turns_failed.fetch_add(1, Ordering::Relaxed);
                        turn_errors.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    TurnOutcome::Cancelled => {
                        turns_cancelled.fetch_add(1, Ordering::Relaxed);
                        turn_errors.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    TurnOutcome::Error => {
                        turn_errors.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        })
    };

    // 200 concurrent child session turn drivers.
    let mut child_tasks = Vec::with_capacity(child_ids.len());
    for (idx, cid) in child_ids.into_iter().enumerate() {
        let http = http.clone();
        let base_url = base_url.clone();
        let http_429 = Arc::clone(&http_429);
        let http_5xx = Arc::clone(&http_5xx);
        let turn_errors = Arc::clone(&turn_errors);
        let turns_failed = Arc::clone(&turns_failed);
        let turns_cancelled = Arc::clone(&turns_cancelled);
        let child_turns = Arc::clone(&child_turns);
        child_tasks.push(tokio::spawn(async move {
            match submit_and_wait_turn(
                &http,
                &base_url,
                &cid,
                &format!("BENCH_CHILD {idx}"),
                &http_429,
                &http_5xx,
            )
            .await
            {
                TurnOutcome::Finished => {
                    child_turns.fetch_add(1, Ordering::Relaxed);
                }
                TurnOutcome::Failed => {
                    turns_failed.fetch_add(1, Ordering::Relaxed);
                    turn_errors.fetch_add(1, Ordering::Relaxed);
                }
                TurnOutcome::Cancelled => {
                    turns_cancelled.fetch_add(1, Ordering::Relaxed);
                    turn_errors.fetch_add(1, Ordering::Relaxed);
                }
                TurnOutcome::Error => {
                    turn_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    let timed_out = timeout(Duration::from_secs(cfg.timeout_secs), async {
        tokio::time::sleep(Duration::from_secs(cfg.duration_secs)).await;
        root_stop.store(true, Ordering::Relaxed);
        for h in child_tasks {
            let _ = h.await;
        }
        let _ = root_task.await;
    })
    .await
    .is_err();

    root_stop.store(true, Ordering::Relaxed);
    let elapsed_secs = load_start.elapsed().as_secs_f64();

    let drain_start = Instant::now();
    stop.store(true, Ordering::Relaxed);
    let _ = timeout(Duration::from_secs(5), fg_sse_task).await;
    let _ = timeout(Duration::from_secs(5), gl_sse_task).await;
    let _ = timeout(Duration::from_secs(5), probe_task).await;
    let _ = timeout(Duration::from_secs(5), res_task).await;
    let drain_ms = drain_start.elapsed().as_secs_f64() * 1_000.0;

    let (final_rss_mib, final_hwm_mib) = read_pid_rss_mib(backend_pid);
    let peak_rss_mib = (peak_rss_bits.load(Ordering::Relaxed) as f64 / 1000.0).max(final_hwm_mib);
    let final_wal = peak_wal.load(Ordering::Relaxed).max(wal_bytes(&db_path));

    let _ = backend.shutdown();

    let fg_stats = LatencyStats::from_micros(std::mem::take(&mut *fg_sse_lat.lock().await));
    let gl_stats = LatencyStats::from_micros(std::mem::take(&mut *gl_sse_lat.lock().await));
    let msg_stats = LatencyStats::from_micros(std::mem::take(&mut *proj_messages_lat.lock().await));
    let sess_stats =
        LatencyStats::from_micros(std::mem::take(&mut *proj_sessions_lat.lock().await));
    let int_stats = LatencyStats::from_micros(std::mem::take(&mut *interactive_lat.lock().await));

    let emitted_toks = mock.emitted_tokens.load(Ordering::Relaxed);
    let received_toks = fg_received_tokens.load(Ordering::Relaxed);
    let root_received_toks = fg_root_received_tokens.load(Ordering::Relaxed);
    let global_received_toks = gl_received_tokens.load(Ordering::Relaxed);
    let emitted_tools = mock.emitted_tool_calls.load(Ordering::Relaxed);
    let obs_tool_res = mock.observed_tool_results.load(Ordering::Relaxed);
    let denom = elapsed_secs.max(0.001);

    let report = json!({
        "tier": "tier2_e2e_server",
        "status": if timed_out { "timeout" } else { "completed" },
        "config": {
            "hya_bin": cfg.hya_bin.display().to_string(),
            "duration_secs": cfg.duration_secs,
            "tps": cfg.tps,
            "subagents": cfg.subagents,
            "subagent_tps": cfg.subagent_tps,
            "root_tools_per_round": cfg.root_tools_per_round,
            "child_tools_per_round": cfg.child_tools_per_round,
            "timeout_secs": cfg.timeout_secs,
        },
        "elapsed_secs": round3(elapsed_secs),
        "throughput": {
            "requests_served": mock.requests_served.load(Ordering::Relaxed),
            "root_turns_completed": root_turns.load(Ordering::Relaxed),
            "subagents_completed": child_turns.load(Ordering::Relaxed),
            "turns_failed": turns_failed.load(Ordering::Relaxed),
            "turns_cancelled": turns_cancelled.load(Ordering::Relaxed),
            "turn_errors": turn_errors.load(Ordering::Relaxed),
            "http_429": http_429.load(Ordering::Relaxed),
            "http_5xx": http_5xx.load(Ordering::Relaxed),
            "emitted_tokens": emitted_toks,
            "emitted_tps": round3(emitted_toks as f64 / denom),
            "received_tokens": received_toks,
            "root_received_tokens": root_received_toks,
            "global_received_tokens": global_received_toks,
            "achieved_tps": round3(received_toks as f64 / denom),
            "root_achieved_tps": round3(root_received_toks as f64 / denom),
            "emitted_tool_calls": emitted_tools,
            "observed_tool_results": obs_tool_res,
            "achieved_tools_per_sec": round3(obs_tool_res as f64 / denom),
        },
        "sse": {
            "foreground_frames": fg_sse_frames.load(Ordering::Relaxed),
            "foreground_resyncs": fg_sse_resyncs.load(Ordering::Relaxed),
            "foreground_latency": fg_stats.to_json(),
            "global_frames": gl_sse_frames.load(Ordering::Relaxed),
            "global_resyncs": gl_sse_resyncs.load(Ordering::Relaxed),
            "global_latency": gl_stats.to_json(),
        },
        "http_projections": {
            "get_messages_latency": msg_stats.to_json(),
            "max_messages_bytes": max_messages_bytes.load(Ordering::Relaxed),
            "get_sessions_latency": sess_stats.to_json(),
            "interactive_patch_latency": int_stats.to_json(),
        },
        "resources": {
            "drain_ms": round3(drain_ms),
            "peak_rss_mib": round3(peak_rss_mib),
            "final_rss_mib": round3(final_rss_mib),
            "peak_wal_bytes": final_wal,
        },
    });

    let _ = cfg.json_out;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
