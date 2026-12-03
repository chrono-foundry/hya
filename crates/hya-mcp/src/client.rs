//! Stdio JSON-RPC MCP client: spawn a server process, initialize, call methods.
//!
//! Transport is one JSON object per line on the child stdin/stdout. Responses are
//! demultiplexed by request `id`. A held `ChildGuard` owns process lifetime.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use hya_child_io::rpc::{METHOD_INITIALIZE, PendingReplies, RequestAdmission};
use hya_child_io::{codec, io_tasks};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;

use crate::http::{ClassicSseTransport, StreamableHttpTransport};
use crate::protocol::{JsonRpcRequest, JsonRpcResponse};

/// Default timeout for ordinary MCP method calls (`tools/list`, `tools/call`, …).
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Shorter timeout used only for the `initialize` handshake.
pub const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) type Pending = Arc<PendingReplies<Result<Value, McpError>>>;

/// Failures from spawning, framing, timing out, or decoding MCP traffic.
#[derive(Error, Debug, Clone)]
pub enum McpError {
    /// Configured command vector was empty (no program to spawn).
    #[error("mcp command is empty")]
    EmptyCommand,
    /// Child process did not provide the required stdio pipe.
    #[error("mcp stdio unavailable: {0}")]
    MissingPipe(&'static str),
    /// Read/write/spawn OS error detail.
    #[error("io: {0}")]
    Io(String),
    /// Request or response JSON failed to (de)serialize.
    #[error("json: {0}")]
    Json(String),
    /// Server returned a JSON-RPC error object.
    #[error("rpc error {code}: {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// Server error message.
        message: String,
    },
    /// All ordinary request slots on this connection are occupied.
    #[error("mcp connection overloaded: too many pending requests")]
    Overloaded,
    /// No response within the call timeout.
    #[error("mcp call timed out: {method}")]
    Timeout {
        /// Method that timed out.
        method: String,
    },
    /// Stdout closed or pending map was cancelled.
    #[error("mcp connection closed")]
    Closed,
    /// A single stdout line exceeded the 1 MiB hard limit.
    #[error("mcp line exceeded 1048576 bytes")]
    OversizedLine,
    /// HTTP transport answered with a non-success status.
    #[error("mcp http status {status}: {detail}")]
    Http {
        /// HTTP status code returned by the server.
        status: u16,
        /// Bounded response-body text for operators.
        detail: String,
    },
}

impl From<codec::FrameError> for McpError {
    fn from(error: codec::FrameError) -> Self {
        match error {
            codec::FrameError::Io(message) => Self::Io(message),
            codec::FrameError::Json(message) => Self::Json(message),
            codec::FrameError::OversizedLine => Self::OversizedLine,
        }
    }
}

/// Cloneable JSON-RPC client over one MCP transport (child stdio, Streamable
/// HTTP, or classic HTTP+SSE). Method behavior (initialize, call, notify) is
/// transport-independent.
#[derive(Clone)]
pub struct McpClient {
    transport: Transport,
    closed: Arc<AtomicBool>,
    admission: Arc<RequestAdmission>,
}

#[derive(Clone)]
enum Transport {
    Stdio(Arc<ClientInner>),
    StreamableHttp(Arc<StreamableHttpTransport>),
    ClassicSse(Arc<ClassicSseTransport>),
}

struct ClientInner {
    writer: Mutex<Option<Box<dyn AsyncWrite + Send + Unpin>>>,
    next_id: AtomicU64,
    pending: Pending,
    reader_task: Mutex<Option<JoinHandle<()>>>,
}

impl ClientInner {
    async fn send(&self, frame: &impl serde::Serialize) -> Result<(), McpError> {
        let mut slot = self.writer.lock().await;
        let mut writer = slot.take().ok_or(McpError::Closed)?;
        // An interrupted write may leave a partial NDJSON frame on the wire.
        // Drop the pipe in that case so a later request cannot extend it.
        codec::write_frame(&mut writer, frame).await?;
        *slot = Some(writer);
        Ok(())
    }
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        if let Some(task) = self.reader_task.get_mut() {
            task.abort();
        }
    }
}

/// Owns a spawned MCP child process; on drop, kill through its process handle and wait.
///
/// Keep this guard alive for as long as the paired [`McpClient`] should talk to
/// the process. Dropping it tears down the server even if client clones remain.
pub struct ChildGuard {
    io_tasks: Option<tokio_util::task::TaskTracker>,
    child: Mutex<Option<Child>>,
    client: McpClient,
}

impl ChildGuard {
    /// Stop the connection and reap the process even if tool clients survive.
    pub async fn shutdown(&self) {
        self.client.shutdown().await;
        let mut child = self.child.lock().await;
        if let Some(child) = child.as_mut() {
            terminate_child(child).await;
        }
        child.take();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.client.stop_now();
        let child = self.child.get_mut().take();
        if let Some(mut child) = child {
            let _ = child.start_kill();
            match tokio::runtime::Handle::try_current() {
                Ok(_) => {
                    let client = self.client.clone();
                    io_tasks::spawn_in(self.io_tasks.clone(), async move {
                        client.shutdown().await;
                        terminate_child(&mut child).await;
                    });
                }
                Err(_) => {
                    let _ = child.start_kill();
                }
            }
        }
    }
}

async fn terminate_child(child: &mut Child) {
    let _ = child.start_kill();
    let _ = child.wait().await;
}

impl McpClient {
    /// Build a stdio client from existing async pipes and start the stdout demux task.
    ///
    /// Used by tests and by [`Self::spawn`] after taking the child stdio handles.
    pub fn new<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let pending = Arc::new(PendingReplies::default());
        let reader_task = spawn_reader(reader, Arc::clone(&pending));
        Self {
            closed: Arc::new(AtomicBool::new(false)),
            admission: Arc::default(),
            transport: Transport::Stdio(Arc::new(ClientInner {
                writer: Mutex::new(Some(Box::new(writer))),
                next_id: AtomicU64::new(1),
                pending,
                reader_task: Mutex::new(Some(reader_task)),
            })),
        }
    }

    /// Build a Streamable HTTP client pointed at `url` that sends `headers`
    /// with every request (session header is captured from the `initialize`
    /// response).
    pub fn connect_streamable_http(
        url: String,
        headers: &[(String, String)],
    ) -> Result<Self, McpError> {
        Ok(Self {
            closed: Arc::new(AtomicBool::new(false)),
            admission: Arc::default(),
            transport: Transport::StreamableHttp(Arc::new(StreamableHttpTransport::new(
                url, headers,
            )?)),
        })
    }

    /// Open a classic HTTP+SSE channel that sends `headers` with every
    /// request and wait for its `endpoint` event.
    pub async fn connect_classic_sse(
        url: &str,
        headers: &[(String, String)],
    ) -> Result<Self, McpError> {
        Ok(Self {
            closed: Arc::new(AtomicBool::new(false)),
            admission: Arc::default(),
            transport: Transport::ClassicSse(Arc::new(
                ClassicSseTransport::connect(url, headers).await?,
            )),
        })
    }

    /// Spawn `command[0]` with `command[1..]` as args, optional env, piped stdio.
    ///
    /// Returns the client plus a `ChildGuard` that must be retained for the
    /// process lifetime. Stderr is discarded. Fails with [`McpError::EmptyCommand`]
    /// when `command` is empty.
    pub fn spawn(
        command: &[String],
        env: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<(Self, ChildGuard), McpError> {
        Self::spawn_with_options(command, env, None, false)
    }

    /// Spawn a packaged MCP server in its private materialized root with only
    /// the explicitly supplied environment.
    pub fn spawn_bundle(
        command: &[String],
        root: &Path,
        env: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<(Self, ChildGuard), McpError> {
        Self::spawn_with_options(command, env, Some(root), true)
    }

    fn spawn_with_options(
        command: &[String],
        env: Option<&std::collections::BTreeMap<String, String>>,
        cwd: Option<&Path>,
        clear_env: bool,
    ) -> Result<(Self, ChildGuard), McpError> {
        let (program, args) = command.split_first().ok_or(McpError::EmptyCommand)?;
        let mut cmd = Command::new(program);
        if clear_env {
            cmd.env_clear();
        }
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(env) = env {
            cmd.envs(env);
        }
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd.spawn().map_err(|e| McpError::Io(e.to_string()))?;
        let stdout = child.stdout.take().ok_or(McpError::MissingPipe("stdout"))?;
        let stdin = child.stdin.take().ok_or(McpError::MissingPipe("stdin"))?;
        let client = Self::new(stdout, stdin);
        let guard = ChildGuard {
            io_tasks: io_tasks::current(),
            child: Mutex::new(Some(child)),
            client: client.clone(),
        };
        Ok((client, guard))
    }

    /// Cancel and join connection I/O. Retained clones cannot restart it.
    pub async fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        match &self.transport {
            Transport::Stdio(inner) => {
                let mut task = inner.reader_task.lock().await;
                if let Some(task) = task.as_mut() {
                    task.abort();
                    let _ = task.await;
                }
                task.take();
                inner.pending.close(Err(McpError::Closed));
            }
            Transport::ClassicSse(transport) => transport.shutdown().await,
            Transport::StreamableHttp(_) => {}
        }
    }

    pub(crate) fn stop_now(&self) {
        self.closed.store(true, Ordering::Release);
        match &self.transport {
            Transport::Stdio(inner) => {
                if let Ok(task) = inner.reader_task.try_lock()
                    && let Some(task) = task.as_ref()
                {
                    task.abort();
                }
            }
            Transport::ClassicSse(transport) => transport.stop_now(),
            Transport::StreamableHttp(_) => {}
        }
    }

    /// Send MCP `initialize` with hya client info; uses [`INITIALIZE_TIMEOUT`].
    pub async fn initialize(&self) -> Result<Value, McpError> {
        self.call(
            METHOD_INITIALIZE,
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "hya", "version": hya_version::BACKEND_VERSION }
            }),
            INITIALIZE_TIMEOUT,
        )
        .await
    }

    /// Send a JSON-RPC notification (no `id`, no response awaited). Used for the
    /// spec-required `notifications/initialized` handshake and other client → server
    /// notifications.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(McpError::Closed);
        }
        match &self.transport {
            Transport::Stdio(inner) => {
                let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
                inner.send(&message).await
            }
            Transport::StreamableHttp(transport) => transport.notify(method, params).await,
            Transport::ClassicSse(transport) => transport.notify(method, params).await,
        }
    }

    /// Send a JSON-RPC request and await the matching response within `timeout`.
    ///
    /// Returns `Overloaded` if all ordinary request slots are occupied.
    /// Cancellation or timeout removes the reply slot; late replies are dropped.
    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(McpError::Closed);
        }
        let _admission = self
            .admission
            .try_acquire(method)
            .map_err(|_| McpError::Overloaded)?;
        match &self.transport {
            Transport::Stdio(inner) => {
                let id = inner.next_id.fetch_add(1, Ordering::SeqCst);
                let request = JsonRpcRequest {
                    jsonrpc: "2.0".to_string(),
                    id,
                    method: method.to_string(),
                    params,
                };
                let operation = async {
                    let (tx, rx) = oneshot::channel();
                    let _pending = inner.pending.register(id, tx).ok_or(McpError::Closed)?;
                    inner.send(&request).await?;
                    rx.await.map_err(|_| McpError::Closed)?
                };
                tokio::time::timeout(timeout, operation)
                    .await
                    .map_err(|_| McpError::Timeout {
                        method: method.to_string(),
                    })?
            }
            Transport::StreamableHttp(transport) => transport.call(method, params, timeout).await,
            Transport::ClassicSse(transport) => transport.call(method, params, timeout).await,
        }
    }
}

fn spawn_reader<R>(reader: R, pending: Pending) -> JoinHandle<()>
where
    R: AsyncRead + Send + Unpin + 'static,
{
    io_tasks::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            match codec::read_bounded_line(&mut reader, &mut buf).await {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => {
                    pending.close(Err(error.into()));
                    return;
                }
            }
            let value: Value = match serde_json::from_slice(buf.trim_ascii_end()) {
                Ok(value) => value,
                Err(error) => {
                    pending.close(Err(McpError::Json(error.to_string())));
                    return;
                }
            };
            if value.get("method").is_some() && value.get("id").is_none() {
                continue;
            }
            let parsed = serde_json::from_value::<JsonRpcResponse>(value)
                .map_err(|e| McpError::Json(e.to_string()));
            let response = match parsed {
                Ok(response) => response,
                Err(err) => {
                    pending.close(Err(err));
                    return;
                }
            };
            if let Some(tx) = pending.take(response.id) {
                let result = match (response.result, response.error) {
                    (Some(value), None) => Ok(value),
                    (_, Some(error)) => Err(McpError::Rpc {
                        code: error.code,
                        message: error.message,
                    }),
                    (None, None) => Err(McpError::Closed),
                };
                let _ = tx.send(result);
            }
        }
        pending.close(Err(McpError::Closed));
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

    #[cfg(unix)]
    struct PendingReader(Option<tokio::sync::oneshot::Sender<()>>);

    impl tokio::io::AsyncRead for PendingReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl Drop for PendingReader {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    #[tokio::test]
    #[ignore = "serial release baseline"]
    async fn read_in_code_mcp_transport() {
        use std::time::Instant;
        const CALLS: usize = 128;
        let method = "tools/call";
        for sample in 0..5 {
            for concurrency in [1, 8, 32] {
                let (client_io, server_io) = duplex(16384);
                let (read, write) = tokio::io::split(client_io);
                let (peer_read, mut peer_write) = tokio::io::split(server_io);
                let client = McpClient::new(read, write);
                let server = tokio::spawn(async move {
                    let mut lines = BufReader::new(peer_read).lines();
                    for _ in 0..concurrency * CALLS {
                        let request: crate::protocol::JsonRpcRequest =
                            serde_json::from_str(&lines.next_line().await.unwrap().unwrap())
                                .unwrap();
                        assert_eq!(request.method, method);
                        assert_eq!(
                            request.params["arguments"]["text"].as_str().unwrap().len(),
                            1024
                        );
                        let reply =
                            json!({"jsonrpc":"2.0","id":request.id,"result":{"length":1024}});
                        peer_write
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    // Keep the transport open until the client has decoded the final reply.
                    assert!(lines.next_line().await.unwrap().is_none());
                });
                let mut workers = Vec::new();
                let params = json!({"name":"fixture","arguments":{"text":"x".repeat(1024)}});
                for _ in 0..concurrency {
                    let client = client.clone();
                    let params = params.clone();
                    workers.push(tokio::spawn(async move {
                        let mut latency = Vec::with_capacity(CALLS);
                        for _ in 0..CALLS {
                            let value = params.clone();
                            let t = Instant::now();
                            let result = client
                                .call(method, value, Duration::from_secs(3))
                                .await
                                .unwrap();
                            latency.push(t.elapsed().as_secs_f64() * 1e6);
                            assert_eq!(result["length"], 1024);
                        }
                        latency
                    }));
                }
                let mut latency = Vec::new();
                for worker in workers {
                    latency.extend(worker.await.unwrap());
                }
                latency.sort_by(f64::total_cmp);
                let at = |pct: usize| latency[(latency.len() * pct).div_ceil(100) - 1];
                println!(
                    "mcp_stdio sample={sample} concurrency={concurrency} p50_us={:.3} p99_us={:.3}",
                    at(50),
                    at(99)
                );
                client.shutdown().await;
                drop(client);
                server.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn shutdown_joins_idle_reader_while_client_clones_survive() {
        let (dropped, mut observed) = tokio::sync::oneshot::channel();
        let client = McpClient::new(PendingReader(Some(dropped)), tokio::io::sink());
        let retained = client.clone();
        tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
            .await
            .unwrap();
        assert!(
            observed.try_recv().is_ok(),
            "reader must be destroyed before shutdown returns"
        );
        assert!(matches!(
            retained
                .call("after-stop", json!({}), std::time::Duration::from_secs(1))
                .await,
            Err(McpError::Closed)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn dropping_guard_closes_child_stdout() {
        use tokio::io::AsyncReadExt;
        let mut child = Command::new("sh")
            .args(["-c", "exec sleep 60"])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let guard = ChildGuard {
            io_tasks: io_tasks::current(),
            child: Mutex::new(Some(child)),
            client: McpClient::new(tokio::io::empty(), tokio::io::sink()),
        };
        drop(guard);
        let mut output = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), stdout.read_to_end(&mut output))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn notifications_do_not_disconnect() {
        let (client_io, server_io) = duplex(4096);
        let (r, w) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);
        let client = McpClient::new(r, w);
        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(sr).lines();
            for _ in 0..2 {
                let request: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                sw.write_all(
                    format!(
                        "{}\n{}\n",
                        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
                        json!({"jsonrpc":"2.0","id":request.id,"result":true})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            }
        });
        for _ in 0..2 {
            assert_eq!(
                client
                    .call("test", json!({}), Duration::from_secs(1))
                    .await
                    .unwrap(),
                json!(true)
            );
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn oversized_unterminated_frame_fails_without_eof() {
        let (client_io, server_io) = duplex(8192);
        let (r, w) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);
        let client = McpClient::new(r, w);
        let server = tokio::spawn(async move {
            BufReader::new(sr).lines().next_line().await.unwrap();
            let _ = sw.write_all(&vec![b'x'; 1024 * 1024 + 1]).await;
            std::future::pending::<()>().await;
        });
        let result = client.call("test", json!({}), Duration::from_secs(1)).await;
        server.abort();
        let _ = server.await;
        assert!(matches!(result, Err(McpError::OversizedLine)), "{result:?}");
    }

    #[tokio::test]
    async fn demuxes_responses_by_id() {
        let (client_io, server_io) = duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, mut server_write) = tokio::io::split(server_io);
        let client = McpClient::new(client_read, client_write);
        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let first = lines.next_line().await.unwrap().unwrap();
            let second = lines.next_line().await.unwrap().unwrap();
            let first_req: JsonRpcRequest = serde_json::from_str(&first).unwrap();
            let second_req: JsonRpcRequest = serde_json::from_str(&second).unwrap();
            let second_response =
                json!({"jsonrpc":"2.0","id":second_req.id,"result":{"second":true}});
            let first_response = json!({"jsonrpc":"2.0","id":first_req.id,"result":{"first":true}});
            server_write
                .write_all(format!("{second_response}\n{first_response}\n").as_bytes())
                .await
                .unwrap();
        });

        let first = client.call("first", json!({}), DEFAULT_CALL_TIMEOUT);
        let second = client.call("second", json!({}), DEFAULT_CALL_TIMEOUT);
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.unwrap(), json!({"first": true}));
        assert_eq!(second.unwrap(), json!({"second": true}));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn notify_sends_notification_without_id() {
        let (client_io, server_io) = duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, _server_write) = tokio::io::split(server_io);
        let client = McpClient::new(client_read, client_write);
        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            lines.next_line().await.unwrap().unwrap()
        });
        client
            .notify("notifications/initialized", json!({}))
            .await
            .unwrap();
        let line = server.await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["method"], "notifications/initialized");
        assert_eq!(value["jsonrpc"], "2.0");
        assert!(value.get("id").is_none(), "notifications carry no id");
    }

    #[tokio::test]
    async fn saturated_client_admits_controls_and_reclaims_cancelled_requests() {
        use hya_child_io::rpc::{METHOD_SHUTDOWN, REQUEST_CAPACITY, scope_reverse_rpc};

        tokio::time::timeout(Duration::from_secs(5), async {
            let (client_io, server_io) = duplex(4096);
            let (r, w) = tokio::io::split(client_io);
            let (sr, mut sw) = tokio::io::split(server_io);
            let mut lines = BufReader::new(sr).lines();
            let client = McpClient::new(r, w);
            let Transport::Stdio(inner) = &client.transport else {
                unreachable!()
            };
            let mut ordinary = Vec::new();
            for _ in 0..REQUEST_CAPACITY {
                let task = tokio::spawn({
                    let client = client.clone();
                    async move {
                        client
                            .call("regular", json!({}), Duration::from_secs(60))
                            .await
                    }
                });
                let request: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request.method, "regular");
                ordinary.push(task);
            }
            assert_eq!(inner.pending.pending_count(), REQUEST_CAPACITY);
            assert!(matches!(
                client
                    .call("excess", json!({}), Duration::from_secs(60))
                    .await,
                Err(McpError::Overloaded)
            ));

            for method in [METHOD_INITIALIZE, METHOD_SHUTDOWN, "nested"] {
                let call = async {
                    let request = client.call(method, json!({}), Duration::from_secs(2));
                    if method == "nested" {
                        scope_reverse_rpc(request).await
                    } else {
                        request.await
                    }
                };
                let peer = async {
                    let request: JsonRpcRequest =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(request.method, method);
                    let reply = json!({"jsonrpc":"2.0","id":request.id,"result":true});
                    sw.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                };
                assert_eq!(tokio::join!(call, peer).0.unwrap(), json!(true));
            }

            // Join the cancelled future before reusing its request slot.
            for task in ordinary {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            }
            assert_eq!(inner.pending.pending_count(), 0);
            assert!(matches!(
                client
                    .call("replacement", json!({}), Duration::from_millis(1))
                    .await,
                Err(McpError::Timeout { .. })
            ));
            assert_eq!(inner.pending.pending_count(), 0);
        })
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn request_timeout_covers_waiting_for_stdio_writer() {
        use hya_child_io::rpc::REQUEST_CAPACITY;

        let (_peer, reader) = duplex(1);
        let client = McpClient::new(reader, tokio::io::sink());
        let Transport::Stdio(inner) = &client.transport else {
            unreachable!()
        };
        let writer_lock = inner.writer.lock().await;
        let timeout = Duration::from_secs(1);
        let requests = (0..REQUEST_CAPACITY).map(|_| client.call("blocked", json!({}), timeout));
        let started = tokio::time::Instant::now();
        let results = tokio::time::timeout(timeout * 2, futures::future::join_all(requests))
            .await
            .unwrap();
        assert_eq!(started.elapsed(), timeout);
        assert!(
            results
                .into_iter()
                .all(|result| matches!(result, Err(McpError::Timeout { .. })))
        );
        assert_eq!(inner.pending.pending_count(), 0);
        assert!(client.admission.try_acquire("next").is_ok());
        assert!(writer_lock.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn request_timeout_covers_a_partial_stdio_write() {
        let (_peer, io) = duplex(1);
        let (reader, writer) = tokio::io::split(io);
        let client = McpClient::new(reader, writer);
        let Transport::Stdio(inner) = &client.transport else {
            unreachable!()
        };
        let timeout = Duration::from_secs(1);
        let started = tokio::time::Instant::now();
        assert!(matches!(
            tokio::time::timeout(timeout * 2, client.call("blocked", json!({}), timeout))
                .await
                .unwrap(),
            Err(McpError::Timeout { .. })
        ));
        assert_eq!(started.elapsed(), timeout);
        assert_eq!(inner.pending.pending_count(), 0);
        assert!(client.admission.try_acquire("next").is_ok());
        assert!(matches!(
            client.call("next", json!({}), timeout).await,
            Err(McpError::Closed)
        ));
    }

    #[tokio::test]
    async fn returns_timeout_errors() {
        let (client_io, _server_io) = duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_io);
        let client = McpClient::new(client_read, client_write);
        let result = client
            .call("slow", json!({}), Duration::from_millis(10))
            .await;
        assert!(matches!(result, Err(McpError::Timeout { method }) if method == "slow"));
    }
}
