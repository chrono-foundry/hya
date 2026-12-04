//! Per-plugin JSON-RPC client and child-process lifecycle.
//!
//! [`PluginClient`] speaks NDJSON requests/notifications over async stdio.
//! `ChildGuard` owns the spawned process, stderr tail, and shutdown/terminate.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::child_io::codec::{FrameError, MAX_LINE_BYTES, read_line_with_limit, response_id};
use crate::child_io::rpc::{PendingReplies, RequestAdmission, scope_reverse_rpc};
use crate::child_io::writer::{self, WriterLane};
use crate::error::PluginError;
use crate::messages::{
    ActivationMetadata, ApiRequestParams, ApiRequestResult, HostCapabilityParams, HostInfo,
    InitializeParams, InitializeResult, METHOD_API_REQUEST, METHOD_HOST_CAPABILITY,
    METHOD_INITIALIZE, METHOD_SHUTDOWN, METHOD_TOOL_CALL, PROTOCOL_VERSION, ToolCallParams,
    ToolCallReply,
};
use crate::protocol::{
    Frame, JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, codes,
};
use hya_native_v3_wire::domain::{SessionId, ToolCallId};

/// Default timeout for ordinary host→plugin requests (30s).
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout for the `initialize` handshake (5s).
pub const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for the `shutdown` request before the child is terminated (1s).
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const STDERR_TAIL_BYTES: usize = 64 * 1024;

type Pending = Arc<PendingReplies<Result<Value, PluginError>>>;
type Capabilities = Arc<StdMutex<HashMap<String, RegisteredCapability>>>;

/// Host-owned operations available to one explicitly authorized request: a
/// bundle-process tool call or an `api/request` bundle API request.
///
/// The transport validates the opaque token, session, and call id before this
/// handler sees the operation. Implementations must still enforce their own
/// operation-specific permission and resource checks.
#[async_trait]
pub trait HostCapabilityHandler: Send + Sync {
    /// Dispatch a validated call-scoped host operation.
    async fn handle(&self, method: &str, params: Value) -> Result<Value, JsonRpcError>;
}

#[derive(Clone)]
struct RegisteredCapability {
    /// Bound session; `None` only for a global API request.
    session: Option<SessionId>,
    call: ToolCallId,
    handler: Arc<dyn HostCapabilityHandler>,
    cancelled: CancellationToken,
}

struct CapabilityLease {
    capabilities: Capabilities,
    token: String,
}

impl Drop for CapabilityLease {
    fn drop(&mut self) {
        if let Some(entry) = lock_capabilities(&self.capabilities).remove(&self.token) {
            entry.cancelled.cancel();
        }
    }
}

fn lock_capabilities(
    capabilities: &Capabilities,
) -> std::sync::MutexGuard<'_, HashMap<String, RegisteredCapability>> {
    match capabilities.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Cloneable JSON-RPC client bound to one plugin's stdin/stdout.
///
/// Multiplexes concurrent calls by request id, with optional timeouts and a
/// closed-token for cancellation when the child dies.
#[derive(Clone)]
pub struct PluginClient {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    writer: WriterLane,
    next_id: AtomicU64,
    pending: Pending,
    admission: RequestAdmission,
    capabilities: Capabilities,
    closed: Arc<std::sync::atomic::AtomicBool>,
    closed_token: CancellationToken,
    stdio_tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        self.closed_token.cancel();
    }
}

/// Owns a spawned plugin process and its paired [`PluginClient`].
///
/// Drop schedules shutdown and reaping on the current runtime; without one it kills.
/// Prefer explicit shutdown to await reaping.
pub struct ChildGuard {
    io_tasks: Option<tokio_util::task::TaskTracker>,
    child: StdMutex<Option<Child>>,
    client: PluginClient,
    stderr_tail: Option<StderrTail>,
    stderr_task: StdMutex<Option<StderrTask>>,
}

type StderrTail = Arc<StdMutex<Vec<u8>>>;
type StderrTask = tokio_util::task::AbortOnDropHandle<Result<(), std::io::Error>>;

#[derive(Clone, Copy)]
enum SpawnMode {
    Standard,
    Bundle,
}

#[derive(Serialize)]
struct ActivationInitializeParams {
    #[serde(flatten)]
    initialize: InitializeParams,
    #[serde(flatten)]
    activation: ActivationMetadata,
}

impl ChildGuard {
    /// OS process id of the child, if still held.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        let guard = match self.child.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.as_ref().and_then(Child::id)
    }

    /// Snapshot of the rolling stderr capture (up to the configured tail size).
    #[must_use]
    pub fn stderr_tail(&self) -> Vec<u8> {
        let Some(tail) = &self.stderr_tail else {
            return Vec::new();
        };
        match tail.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// # Errors
    /// Returns `Closed` if the child was already taken, or an I/O/transport
    /// error if shutdown, termination, or stderr collection fails.
    pub async fn shutdown(&mut self) -> Result<ExitStatus, PluginError> {
        let child = self.take_child();
        let stderr_task = self.take_stderr_task();
        let Some(mut child) = child else {
            self.client.shutdown().await;
            let _ = await_stderr_task(stderr_task).await;
            return Err(PluginError::Closed);
        };
        let shutdown_result = self
            .client
            .call(METHOD_SHUTDOWN, json!({}), SHUTDOWN_TIMEOUT)
            .await;
        let status_result = terminate_child(&mut child).await;
        self.client.shutdown().await;
        let stderr_result = await_stderr_task(stderr_task).await;

        let status = status_result?;
        stderr_result?;
        shutdown_result?;
        Ok(status)
    }

    /// # Errors
    /// Returns `Closed` if the child was already taken, or an I/O error if
    /// termination, reaping, or stderr collection fails.
    pub async fn terminate(&mut self) -> Result<ExitStatus, PluginError> {
        let child = self.take_child();
        let stderr_task = self.take_stderr_task();
        let Some(mut child) = child else {
            self.client.shutdown().await;
            let _ = await_stderr_task(stderr_task).await;
            return Err(PluginError::Closed);
        };

        let kill_result = child
            .start_kill()
            .map_err(|error| PluginError::Io(error.to_string()));
        let status_result = child
            .wait()
            .await
            .map_err(|error| PluginError::Io(error.to_string()));
        self.client.shutdown().await;
        let stderr_result = await_stderr_task(stderr_task).await;

        kill_result?;
        let status = status_result?;
        stderr_result?;
        Ok(status)
    }

    /// # Errors
    /// Returns `Closed` if the child was already taken, or an I/O error if
    /// waiting or stderr collection fails.
    pub async fn wait_for_exit(&mut self) -> Result<ExitStatus, PluginError> {
        let child = self.take_child();
        let stderr_task = self.take_stderr_task();
        let Some(mut child) = child else {
            self.client.shutdown().await;
            let _ = await_stderr_task(stderr_task).await;
            return Err(PluginError::Closed);
        };

        let status_result = child
            .wait()
            .await
            .map_err(|error| PluginError::Io(error.to_string()));
        self.client.shutdown().await;
        let stderr_result = await_stderr_task(stderr_task).await;

        let status = status_result?;
        stderr_result?;
        Ok(status)
    }

    /// Signal closure and kill synchronously; retain handles for shutdown or drop to join.
    pub(crate) fn stop_now(&mut self) {
        self.client.mark_closed(PluginError::Closed);
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(child) = child.as_mut() {
            let _ = child.start_kill();
        }
    }

    fn take_child(&self) -> Option<Child> {
        match self.child.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    fn take_stderr_task(&self) -> Option<StderrTask> {
        match self.stderr_task.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.stop_now();
        let child = self.take_child();
        let stderr_task = self.take_stderr_task();
        match child {
            Some(mut child) => {
                let client = self.client.clone();
                match tokio::runtime::Handle::try_current() {
                    Ok(_) => {
                        crate::child_io::io_tasks::spawn_in(self.io_tasks.clone(), async move {
                            let _ = child.wait().await;
                            client.shutdown().await;
                            let _ = await_stderr_task(stderr_task).await;
                        });
                    }
                    Err(_) => {
                        if let Some(task) = stderr_task {
                            task.abort();
                        }
                    }
                }
            }
            None => {
                if let Some(task) = stderr_task {
                    let client = self.client.clone();
                    match tokio::runtime::Handle::try_current() {
                        Ok(_) => {
                            crate::child_io::io_tasks::spawn_in(
                                self.io_tasks.clone(),
                                async move {
                                    client.shutdown().await;
                                    let _ = await_stderr_task(Some(task)).await;
                                },
                            );
                        }
                        Err(_) => task.abort(),
                    }
                }
            }
        }
    }
}

async fn terminate_child(child: &mut Child) -> Result<ExitStatus, PluginError> {
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(_)) | Err(_) => {
            let _ = child.start_kill();
            child
                .wait()
                .await
                .map_err(|error| PluginError::Io(error.to_string()))
        }
    }
}

async fn await_stderr_task(task: Option<StderrTask>) -> Result<(), PluginError> {
    let Some(task) = task else {
        return Ok(());
    };
    match task.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(PluginError::Io(error.to_string())),
        Err(error) => Err(PluginError::Io(error.to_string())),
    }
}

impl PluginClient {
    /// Build a client over already-connected reader/writer halves (tests and custom pipes).
    ///
    /// Spawns a background reader task that completes pending request futures.
    pub fn new<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        Self::new_with_protocol(reader, writer, false)
    }

    fn new_with_protocol<R, W>(reader: R, writer: W, strict_protocol: bool) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let pending = Arc::new(PendingReplies::default());
        let capabilities: Capabilities = Arc::new(StdMutex::new(HashMap::new()));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed_token = CancellationToken::new();
        let (writer, priority, writer_task) = writer::spawn(writer, closed_token.clone(), {
            let closed = closed.clone();
            let closed_token = closed_token.clone();
            let pending = pending.clone();
            move |error| {
                close_transport(
                    &closed,
                    &closed_token,
                    &pending,
                    crate::codec::framing_error(error),
                );
            }
        });
        let reader_task = spawn_reader(
            reader,
            priority,
            pending.clone(),
            capabilities.clone(),
            closed.clone(),
            closed_token.clone(),
            strict_protocol,
        );
        Self {
            inner: Arc::new(ClientInner {
                writer,
                next_id: AtomicU64::new(1),
                pending,
                admission: RequestAdmission::default(),
                capabilities,
                closed,
                closed_token,
                stdio_tasks: Mutex::new(vec![reader_task, writer_task]),
            }),
        }
    }

    /// Close the transport and join its stdin, stdout and host-capability tasks.
    pub async fn shutdown(&self) {
        self.mark_closed(PluginError::Closed);
        let mut tasks = self.inner.stdio_tasks.lock().await;
        while let Some(task) = tasks.last_mut() {
            let _ = task.await;
            tasks.pop();
        }
    }

    /// # Errors
    /// `EmptyCommand` if `command` is empty, `Io` on spawn failure, or
    /// `MissingPipe` if the child's stdio could not be captured.
    pub fn spawn(
        command: &[String],
        env: Option<&BTreeMap<String, String>>,
    ) -> Result<(Self, ChildGuard), PluginError> {
        Self::spawn_with_options(command, env, None, SpawnMode::Standard)
    }

    /// Spawns a plugin with `cwd` as its current directory, otherwise using
    /// the same environment handling as [`PluginClient::spawn`] (the standard
    /// inherited environment plus any explicitly supplied `env`).
    ///
    /// # Errors
    /// `EmptyCommand` if `command` is empty, `Io` on spawn failure, or
    /// `MissingPipe` if the child's stdio could not be captured.
    pub fn spawn_in(
        command: &[String],
        cwd: &Path,
        env: Option<&BTreeMap<String, String>>,
    ) -> Result<(Self, ChildGuard), PluginError> {
        Self::spawn_with_options(command, env, Some(cwd), SpawnMode::Standard)
    }

    /// Spawns a bundle plugin in its activation directory while retaining a
    /// bounded stderr tail and only the explicitly supplied host environment.
    ///
    /// # Errors
    /// `EmptyCommand` if `command` is empty, `Io` on spawn failure, or
    /// `MissingPipe` if the child's stdio could not be captured.
    pub fn spawn_bundle(
        command: &[String],
        cwd: &Path,
        env: Option<&BTreeMap<String, String>>,
    ) -> Result<(Self, ChildGuard), PluginError> {
        Self::spawn_with_options(command, env, Some(cwd), SpawnMode::Bundle)
    }

    fn spawn_with_options(
        command: &[String],
        env: Option<&BTreeMap<String, String>>,
        cwd: Option<&Path>,
        mode: SpawnMode,
    ) -> Result<(Self, ChildGuard), PluginError> {
        let (program, args) = command.split_first().ok_or(PluginError::EmptyCommand)?;
        let mut cmd = Command::new(program);
        let bundle = matches!(mode, SpawnMode::Bundle);
        if bundle {
            cmd.env_clear();
        }
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if bundle {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .kill_on_drop(true);
        if let Some(env) = env {
            cmd.envs(env);
        }
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd.spawn().map_err(|e| PluginError::Io(e.to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or(PluginError::MissingPipe("stdout"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or(PluginError::MissingPipe("stdin"))?;
        let stderr = if bundle {
            Some(
                child
                    .stderr
                    .take()
                    .ok_or(PluginError::MissingPipe("stderr"))?,
            )
        } else {
            None
        };
        let client = Self::new_with_protocol(stdout, stdin, bundle);
        let (stderr_tail, stderr_task) = match stderr {
            Some(stderr) => {
                let tail = Arc::new(StdMutex::new(Vec::new()));
                let task = spawn_stderr_reader(stderr, tail.clone());
                (Some(tail), Some(task))
            }
            None => (None, None),
        };
        let guard = ChildGuard {
            io_tasks: crate::child_io::io_tasks::current(),
            child: StdMutex::new(Some(child)),
            client: client.clone(),
            stderr_tail,
            stderr_task: StdMutex::new(stderr_task),
        };
        Ok((client, guard))
    }

    /// # Errors
    /// `Json` on a (de)serialization failure or the call-level errors from
    /// [`PluginClient::call`].
    pub async fn initialize(&self, host: HostInfo) -> Result<InitializeResult, PluginError> {
        self.initialize_with_params(InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            host,
        })
        .await
    }

    /// # Errors
    /// `Json` on a (de)serialization failure or the call-level errors from
    /// [`PluginClient::call`].
    pub async fn initialize_activation(
        &self,
        host: HostInfo,
        activation: ActivationMetadata,
    ) -> Result<InitializeResult, PluginError> {
        self.initialize_with_params(ActivationInitializeParams {
            initialize: InitializeParams {
                protocol_version: PROTOCOL_VERSION,
                host,
            },
            activation,
        })
        .await
    }

    /// # Errors
    /// `Json` on serialize failure, `Io` on write failure, `Timeout` if no reply
    /// arrives in `timeout`, `Closed` if the connection ends, or `Rpc` on a plugin
    /// error reply. `Overloaded` means all ordinary request slots are occupied.
    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, PluginError> {
        self.call_with_limit(method, params, timeout, MAX_LINE_BYTES)
            .await
    }

    pub(crate) async fn call_with_limit(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        limit: usize,
    ) -> Result<Value, PluginError> {
        if self.is_closed() {
            return Err(PluginError::Closed);
        }
        let _admission = self
            .inner
            .admission
            .try_acquire(method)
            .map_err(|_| PluginError::Overloaded)?;
        self.call_admitted(method, params, timeout, limit).await
    }

    pub(crate) async fn call_observation(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, PluginError> {
        let closed = self.closed_token();
        let _admission = tokio::select! {
            biased;
            () = closed.cancelled() => return Err(PluginError::Closed),
            permit = self.inner.admission.wait() => permit,
        };
        self.call_admitted(method, params, timeout, MAX_LINE_BYTES)
            .await
    }

    async fn call_admitted(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        limit: usize,
    ) -> Result<Value, PluginError> {
        let operation = async {
            let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
            let request = JsonRpcRequest::new(id, method, params);
            let (tx, rx) = oneshot::channel();
            let _pending = self
                .inner
                .pending
                .register_with_limit(id, tx, limit)
                .ok_or(PluginError::Closed)?;
            self.inner
                .writer
                .request(&request, rx, limit, crate::codec::framing_error)
                .await
        };
        match tokio::time::timeout(timeout, operation).await {
            Ok(result) => result,
            Err(_) => {
                if matches!(method, METHOD_INITIALIZE | METHOD_SHUTDOWN) {
                    self.mark_closed(PluginError::Closed);
                }
                Err(PluginError::Timeout {
                    method: method.to_string(),
                })
            }
        }
    }

    /// Calls a Bundle-local tool through the existing request/reply method.
    ///
    /// # Errors
    /// `Json` on serialization/deserialization failure or the call-level
    /// errors from [`PluginClient::call`].
    pub async fn call_tool(
        &self,
        tool: &str,
        session: SessionId,
        call: ToolCallId,
        input: Value,
    ) -> Result<ToolCallReply, PluginError> {
        self.call_tool_with_timeout(tool, session, call, input, DEFAULT_CALL_TIMEOUT)
            .await
    }

    /// Call a native tool with a temporary, session-bound reverse-RPC authority.
    ///
    /// The authority is revoked on success, error, timeout, and caller
    /// cancellation. Ordinary plugin tool calls do not receive this field.
    ///
    /// # Errors
    /// Returns a plugin transport or JSON error as for [`Self::call_tool`].
    pub async fn call_tool_with_capability(
        &self,
        tool: &str,
        session: SessionId,
        call: ToolCallId,
        input: Value,
        handler: Arc<dyn HostCapabilityHandler>,
    ) -> Result<ToolCallReply, PluginError> {
        self.call_tool_with_capability_timeout(
            tool,
            session,
            call,
            input,
            handler,
            DEFAULT_CALL_TIMEOUT,
        )
        .await
    }

    pub(crate) async fn call_tool_with_capability_timeout(
        &self,
        tool: &str,
        session: SessionId,
        call: ToolCallId,
        input: Value,
        handler: Arc<dyn HostCapabilityHandler>,
        timeout: Duration,
    ) -> Result<ToolCallReply, PluginError> {
        let lease = self.register_capability(Some(session), call, handler)?;
        let result = self
            .call_tool_with_timeout_and_capability(
                tool,
                session,
                call,
                input,
                timeout,
                Some(lease.token.clone()),
            )
            .await;
        drop(lease);
        result
    }

    /// Forward one routed bundle API request (`api/request`).
    ///
    /// A capability lease bound to `(this connection, params.session,
    /// params.call)` is handed to the plugin as `host_capability` (the field
    /// of `params` is overwritten); it is revoked on reply, error, timeout,
    /// and caller cancellation, exactly like a tool-call lease. `params.call`
    /// must be a fresh synthetic id per request.
    ///
    /// # Errors
    /// Returns the call-level errors from [`Self::call`] or `Json` when the
    /// reply is not a `{ "status"?, "body"? }` object.
    pub async fn request_api(
        &self,
        mut params: ApiRequestParams,
        handler: Arc<dyn HostCapabilityHandler>,
        timeout: Duration,
    ) -> Result<ApiRequestResult, PluginError> {
        let lease = self.register_capability(params.session, params.call, handler)?;
        params.host_capability = lease.token.clone();
        let params =
            serde_json::to_value(params).map_err(|error| PluginError::Json(error.to_string()))?;
        let result = self.call(METHOD_API_REQUEST, params, timeout).await;
        drop(lease);
        serde_json::from_value(result?).map_err(|error| PluginError::Json(error.to_string()))
    }

    fn register_capability(
        &self,
        session: Option<SessionId>,
        call: ToolCallId,
        handler: Arc<dyn HostCapabilityHandler>,
    ) -> Result<CapabilityLease, PluginError> {
        if self.is_closed() {
            return Err(PluginError::Closed);
        }
        let mut capabilities = lock_capabilities(&self.inner.capabilities);
        let token = loop {
            let candidate = ToolCallId::new().to_string();
            if !capabilities.contains_key(&candidate) {
                break candidate;
            }
        };
        capabilities.insert(
            token.clone(),
            RegisteredCapability {
                session,
                call,
                handler,
                cancelled: CancellationToken::new(),
            },
        );
        Ok(CapabilityLease {
            capabilities: self.inner.capabilities.clone(),
            token,
        })
    }

    pub(crate) async fn call_tool_with_timeout(
        &self,
        tool: &str,
        session: SessionId,
        call: ToolCallId,
        input: Value,
        timeout: Duration,
    ) -> Result<ToolCallReply, PluginError> {
        self.call_tool_with_timeout_and_capability(tool, session, call, input, timeout, None)
            .await
    }

    async fn call_tool_with_timeout_and_capability(
        &self,
        tool: &str,
        session: SessionId,
        call: ToolCallId,
        input: Value,
        timeout: Duration,
        host_capability: Option<String>,
    ) -> Result<ToolCallReply, PluginError> {
        let params = serde_json::to_value(ToolCallParams {
            tool: tool.to_string(),
            session,
            call,
            input,
            host_capability,
        })
        .map_err(|error| PluginError::Json(error.to_string()))?;
        let value = self.call(METHOD_TOOL_CALL, params, timeout).await?;
        serde_json::from_value(value).map_err(|error| PluginError::Json(error.to_string()))
    }

    /// # Errors
    /// `Json` on serialize failure, `Io` on write failure, or `Closed` on shutdown.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), PluginError> {
        if self.is_closed() {
            return Err(PluginError::Closed);
        }
        let notification = JsonRpcNotification::new(method, params);
        self.inner
            .writer
            .send(&notification)
            .await
            .map_err(crate::codec::framing_error)
    }

    /// Whether this client has been marked closed (EOF, crash, or explicit mark).
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Cancellation token fired when the client is marked closed.
    #[must_use]
    pub fn closed_token(&self) -> CancellationToken {
        self.inner.closed_token.clone()
    }

    fn mark_closed(&self, error: PluginError) {
        close_transport(
            &self.inner.closed,
            &self.inner.closed_token,
            &self.inner.pending,
            error,
        );
    }

    async fn initialize_with_params<T: Serialize>(
        &self,
        params: T,
    ) -> Result<InitializeResult, PluginError> {
        let params = serde_json::to_value(params).map_err(|e| PluginError::Json(e.to_string()))?;
        let value = self
            .call(METHOD_INITIALIZE, params, INITIALIZE_TIMEOUT)
            .await?;
        let result = serde_json::from_value::<InitializeResult>(value)
            .map_err(|error| PluginError::Json(error.to_string()))?;
        result.contributions.validate(&result.plugin.id)?;
        Ok(result)
    }
}

fn spawn_reader<R>(
    reader: R,
    writer: WriterLane,
    pending: Pending,
    capabilities: Capabilities,
    closed: Arc<std::sync::atomic::AtomicBool>,
    closed_token: CancellationToken,
    strict_protocol: bool,
) -> JoinHandle<()>
where
    R: AsyncRead + Send + Unpin + 'static,
{
    crate::child_io::io_tasks::spawn(async move {
        let mut requests = JoinSet::new();
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            while requests.try_join_next().is_some() {}
            let next = tokio::select! {
                biased;
                () = closed_token.cancelled() => break,
                next = read_line_with_limit(&mut reader, &mut buf, || pending.max_reply_limit()) => next,
            };
            match next {
                Ok(0) => break,
                Ok(size) if size > MAX_LINE_BYTES => {
                    let id = response_id(&buf);
                    let limit = id.map_or(MAX_LINE_BYTES, |id| pending.reply_limit(id));
                    if size > limit {
                        fail_oversized_reply(&pending, id, limit);
                        buf.clear();
                        buf.shrink_to_fit();
                        continue;
                    }
                }
                Ok(_) => {}
                Err(FrameError::OversizedLine { id, limit }) => {
                    let limit = id.map_or(limit, |id| pending.reply_limit(id));
                    fail_oversized_reply(&pending, id, limit);
                    continue;
                }
                Err(error) => {
                    close_transport(
                        &closed,
                        &closed_token,
                        &pending,
                        crate::codec::framing_error(error),
                    );
                    break;
                }
            }
            let line = match std::str::from_utf8(buf.trim_ascii_end()) {
                Ok(line) => line,
                Err(e) => {
                    close_transport(
                        &closed,
                        &closed_token,
                        &pending,
                        PluginError::Json(e.to_string()),
                    );
                    break;
                }
            };
            if line.is_empty() {
                if strict_protocol {
                    close_transport(
                        &closed,
                        &closed_token,
                        &pending,
                        PluginError::Json("blank child stdout".to_string()),
                    );
                    break;
                }
                continue;
            }
            let frame = Frame::parse(line);
            if buf.capacity() > MAX_LINE_BYTES {
                buf.clear();
                buf.shrink_to_fit();
            }
            match frame {
                Ok(Frame::Response(resp)) => {
                    if let Some(tx) = pending.take(resp.id) {
                        let result = match (resp.result, resp.error) {
                            (Some(value), _) => Ok(value),
                            (None, Some(err)) => Err(PluginError::Rpc {
                                code: err.code,
                                message: err.message,
                            }),
                            (None, None) => Ok(Value::Null),
                        };
                        let _ = tx.send(result);
                    }
                }
                Ok(Frame::Notification(_)) => {
                    close_transport(
                        &closed,
                        &closed_token,
                        &pending,
                        PluginError::Json("unexpected child notification".to_string()),
                    );
                    break;
                }
                Ok(Frame::Request(request)) => {
                    if request.method != METHOD_HOST_CAPABILITY {
                        close_transport(
                            &closed,
                            &closed_token,
                            &pending,
                            PluginError::Json("unexpected child request".to_string()),
                        );
                        break;
                    }
                    let writer = writer.clone();
                    let pending = pending.clone();
                    let capabilities = capabilities.clone();
                    let closed = closed.clone();
                    let closed_token = closed_token.clone();
                    requests.spawn(async move {
                        let response =
                            dispatch_host_capability(request, &capabilities, &closed_token).await;
                        if let Err(error) = writer.reply(&response).await {
                            close_transport(
                                &closed,
                                &closed_token,
                                &pending,
                                crate::codec::framing_error(error),
                            );
                        }
                    });
                }
                Err(e) => {
                    close_transport(&closed, &closed_token, &pending, PluginError::Json(e));
                    break;
                }
            }
        }
        close_transport(&closed, &closed_token, &pending, PluginError::Closed);
        requests.abort_all();
        while requests.join_next().await.is_some() {}
    })
}

fn fail_oversized_reply(pending: &Pending, id: Option<u64>, limit: usize) {
    if let Some(tx) = id.and_then(|id| pending.take(id)) {
        let _ = tx.send(Err(PluginError::OversizedLine(limit)));
    } else {
        tracing::warn!(
            ?id,
            limit,
            "discarding oversized plugin frame without a pending reply"
        );
    }
}

async fn dispatch_host_capability(
    request: JsonRpcRequest,
    capabilities: &Capabilities,
    closed_token: &CancellationToken,
) -> JsonRpcResponse {
    let params: HostCapabilityParams = match serde_json::from_value(request.params) {
        Ok(params) => params,
        Err(error) => {
            return JsonRpcResponse::err(request.id, codes::INVALID_PARAMS, error.to_string());
        }
    };
    let entry = lock_capabilities(capabilities)
        .get(&params.capability)
        .cloned();
    let Some(entry) =
        entry.filter(|entry| entry.session == params.session && entry.call == params.call)
    else {
        return JsonRpcResponse::err(
            request.id,
            codes::CAPABILITY_DENIED,
            "capability is not active for this call",
        );
    };
    let result = tokio::select! {
        biased;
        () = entry.cancelled.cancelled() => Err(JsonRpcError {
            code: codes::CAPABILITY_DENIED,
            message: "capability expired".to_string(),
            data: None,
        }),
        () = closed_token.cancelled() => Err(JsonRpcError {
            code: codes::CAPABILITY_DENIED,
            message: "plugin connection closed".to_string(),
            data: None,
        }),
        result = scope_reverse_rpc(entry.handler.handle(&params.method, params.params)) => result,
    };
    match result {
        Ok(value) => JsonRpcResponse::ok(request.id, value),
        Err(error) => JsonRpcResponse {
            jsonrpc: crate::protocol::JSONRPC_VERSION.to_string(),
            id: request.id,
            result: None,
            error: Some(error),
        },
    }
}

fn spawn_stderr_reader<R>(mut reader: R, tail: StderrTail) -> StderrTask
where
    R: AsyncRead + Send + Unpin + 'static,
{
    tokio_util::task::AbortOnDropHandle::new(crate::child_io::io_tasks::spawn(async move {
        let mut buf = [0_u8; 8192];
        loop {
            let read = reader.read(&mut buf).await?;
            if read == 0 {
                return Ok(());
            }
            append_stderr_tail(&tail, &buf[..read]);
        }
    }))
}

fn append_stderr_tail(tail: &StderrTail, chunk: &[u8]) {
    let mut tail = match tail.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if chunk.len() >= STDERR_TAIL_BYTES {
        tail.clear();
        tail.extend_from_slice(&chunk[chunk.len() - STDERR_TAIL_BYTES..]);
        return;
    }
    let excess = tail
        .len()
        .saturating_add(chunk.len())
        .saturating_sub(STDERR_TAIL_BYTES);
    if excess > 0 {
        tail.drain(..excess);
    }
    tail.extend_from_slice(chunk);
}

fn close_transport(
    closed: &std::sync::atomic::AtomicBool,
    closed_token: &CancellationToken,
    pending: &Pending,
    error: PluginError,
) {
    if !closed.swap(true, Ordering::SeqCst) {
        pending.close(Err(error));
        closed_token.cancel();
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use crate::error::PluginError;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

    use super::PluginClient;

    #[tokio::test]
    async fn oversized_tail_id_fails_only_its_pipelined_plugin_call() {
        use std::time::{Duration, Instant};

        use crate::child_io::codec::{MAX_LINE_BYTES, write_frame};
        use crate::messages::FULL_HISTORY_FRAME_BYTES;
        use crate::protocol::JsonRpcRequest;

        for large_peer in [false, true] {
            let (client_io, server_io) = duplex(8192);
            let (read, write) = tokio::io::split(client_io);
            let client = PluginClient::new(read, write);
            let (peer_read, mut peer_write) = tokio::io::split(server_io);
            let server = tokio::spawn(async move {
                let mut lines = BufReader::new(peer_read).lines();
                let first: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let second: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let (big, peer) = if first.method == "big" {
                    (first, second)
                } else {
                    (second, first)
                };
                peer_write
                    .write_all(br#"{"jsonrpc":"2.0","result":{"id":9999,"text":""#)
                    .await
                    .unwrap();
                peer_write.write_all(&vec![b'x'; 2_410_000]).await.unwrap();
                peer_write
                    .write_all(format!("\"}},\"id\":{}}}\n", big.id).as_bytes())
                    .await
                    .unwrap();

                let result = if large_peer {
                    json!("x".repeat(2_410_000))
                } else {
                    json!(true)
                };
                write_frame(
                    &mut peer_write,
                    &json!({"jsonrpc":"2.0","id":peer.id,"result":result}),
                )
                .await
                .unwrap();

                let next: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                write_frame(
                    &mut peer_write,
                    &json!({"jsonrpc":"2.0","id":next.id,"result":true}),
                )
                .await
                .unwrap();
            });
            let start = Instant::now();
            let deadline = Duration::from_secs(30);
            let big = async {
                let result = client.call("big", json!({}), deadline).await;
                println!(
                    "plugin oversized tail-ID recovery (full-history peer={large_peer}): {:.2?}",
                    start.elapsed()
                );
                result
            };
            let limit = if large_peer {
                FULL_HISTORY_FRAME_BYTES
            } else {
                MAX_LINE_BYTES
            };
            let (big, peer) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(
                    big,
                    client.call_with_limit("peer", json!({}), deadline, limit)
                )
            })
            .await
            .unwrap();
            assert!(
                matches!(big, Err(PluginError::OversizedLine(MAX_LINE_BYTES))),
                "{big:?}"
            );
            let peer = peer.unwrap();
            if large_peer {
                assert_eq!(peer.as_str().unwrap().len(), 2_410_000);
            } else {
                assert_eq!(peer, json!(true));
            }
            assert_eq!(
                client
                    .call("next", json!({}), Duration::from_secs(3))
                    .await
                    .unwrap(),
                json!(true)
            );
            server.await.unwrap();
            client.shutdown().await;
        }
    }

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

    struct BlockingCapability {
        entered: tokio::sync::Notify,
        dropped: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait::async_trait]
    impl super::HostCapabilityHandler for BlockingCapability {
        async fn handle(
            &self,
            _method: &str,
            _params: serde_json::Value,
        ) -> Result<serde_json::Value, super::JsonRpcError> {
            let _probe = PendingReader(self.dropped.lock().unwrap().take());
            self.entered.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    #[ignore = "serial release baseline"]
    async fn read_in_code_plugin_transport() {
        use std::time::{Duration, Instant};
        const CALLS: usize = 128;
        let method = "tool/call";
        for sample in 0..5 {
            for concurrency in [1, 8, 32] {
                let (client_io, server_io) = duplex(16384);
                let (read, write) = tokio::io::split(client_io);
                let (peer_read, mut peer_write) = tokio::io::split(server_io);
                let client = PluginClient::new(read, write);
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
                    "plugin_stdio sample={sample} concurrency={concurrency} p50_us={:.3} p99_us={:.3}",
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
    async fn canceled_stderr_join_stops_its_reader() {
        let tasks = tokio_util::task::TaskTracker::new();
        let (dropped, mut observed) = tokio::sync::oneshot::channel();
        let reader = crate::child_io::io_tasks::scope(Some(tasks.clone()), async {
            let task = super::spawn_stderr_reader(
                PendingReader(Some(dropped)),
                std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            );
            let reader = task.abort_handle();
            let mut join = Box::pin(super::await_stderr_task(Some(task)));
            tokio::select! {
                biased;
                result = &mut join => panic!("stderr reader must still be pending: {result:?}"),
                () = std::future::ready(()) => {}
            }
            drop(join);
            reader
        })
        .await;
        tasks.close();
        tokio::time::timeout(std::time::Duration::from_secs(2), tasks.wait())
            .await
            .unwrap();
        assert!(reader.is_finished());
        assert!(observed.try_recv().is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn completion_tracker_joins_dropped_unpublished_connection() {
        let tasks = tokio_util::task::TaskTracker::new();
        let (client, guard) = crate::child_io::io_tasks::scope(Some(tasks.clone()), async {
            PluginClient::spawn(&["sh".into(), "-c".into(), "exec sleep 60".into()], None).unwrap()
        })
        .await;
        assert!(!tasks.is_empty());
        let reader = client.inner.stdio_tasks.lock().await[0].abort_handle();
        // Drop outside the scoped future: cleanup must use the captured tracker.
        drop(guard);
        tasks.close();
        tokio::time::timeout(std::time::Duration::from_secs(1), tasks.wait())
            .await
            .unwrap();
        assert!(reader.is_finished());
        assert!(client.is_closed());
    }

    #[tokio::test]
    async fn shutdown_joins_child_host_capability_requests() {
        let (reader, mut server) = duplex(4096);
        let client = PluginClient::new(reader, tokio::io::sink());
        let (dropped, mut observed) = tokio::sync::oneshot::channel();
        let capability = std::sync::Arc::new(BlockingCapability {
            entered: tokio::sync::Notify::new(),
            dropped: std::sync::Mutex::new(Some(dropped)),
        });
        let session = hya_native_v3_wire::domain::SessionId::new();
        let call = hya_native_v3_wire::domain::ToolCallId::new();
        let _lease = client
            .register_capability(Some(session), call, capability.clone())
            .unwrap();
        let request = json!({
            "jsonrpc":"2.0", "id":7, "method":"host/capability",
            "params": {"capability":_lease.token,"session":session,"call":call,"method":"context.describe","params":{}}
        });
        server
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            capability.entered.notified(),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
            .await
            .unwrap();
        assert!(
            observed.try_recv().is_ok(),
            "host request task must be destroyed before shutdown returns"
        );
    }

    #[tokio::test]
    async fn shutdown_joins_idle_reader_while_client_clones_survive() {
        let (dropped, mut observed) = tokio::sync::oneshot::channel();
        let client = PluginClient::new(PendingReader(Some(dropped)), tokio::io::sink());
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
            Err(PluginError::Closed)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn saturated_client_admits_controls_and_validated_reverse_rpc() {
        use crate::child_io::rpc::REQUEST_CAPACITY;
        use crate::messages::{METHOD_INITIALIZE, METHOD_SHUTDOWN};
        use serde_json::Value;
        use std::sync::Arc;
        use std::time::Duration;

        struct NestedCall(PluginClient);

        #[async_trait::async_trait]
        impl super::HostCapabilityHandler for NestedCall {
            async fn handle(
                &self,
                _method: &str,
                _params: Value,
            ) -> Result<Value, crate::protocol::JsonRpcError> {
                self.0
                    .call("nested", json!({}), Duration::from_secs(2))
                    .await
                    .map_err(|error| crate::protocol::JsonRpcError {
                        code: crate::protocol::codes::INTERNAL_ERROR,
                        message: error.to_string(),
                        data: None,
                    })
            }
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut server_writer, client_reader) = duplex(4096);
            let (client_writer, server_reader) = duplex(4096);
            let client = PluginClient::new(client_reader, client_writer);
            let mut lines = BufReader::new(server_reader).lines();

            let session = hya_native_v3_wire::domain::SessionId::new();
            let call = hya_native_v3_wire::domain::ToolCallId::new();
            let outer = tokio::spawn({
                let client = client.clone();
                async move {
                    client.call_tool_with_capability(
                        "outer", session, call, json!({}), Arc::new(NestedCall(client.clone()))
                    ).await
                }
            });
            let outer_request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let mut ordinary = Vec::new();
            for _ in 1..REQUEST_CAPACITY {
                ordinary.push(tokio::spawn({
                    let client = client.clone();
                    async move { client.call("regular", json!({}), Duration::from_secs(60)).await }
                }));
                let request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request["method"], "regular");
            }
            assert_eq!(client.inner.pending.pending_count(), REQUEST_CAPACITY);
            assert!(matches!(
                client.call("excess", json!({}), Duration::from_secs(60)).await,
                Err(PluginError::Overloaded)
            ));

            for method in [METHOD_INITIALIZE, METHOD_SHUTDOWN] {
                let control = client.call(method, json!({}), Duration::from_secs(2));
                let peer = async {
                    let req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(req["method"], method);
                    let reply = json!({"jsonrpc":"2.0","id":req["id"],"result":true});
                    server_writer.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                };
                assert_eq!(tokio::join!(control, peer).0.unwrap(), json!(true));
            }

            let reverse_request = json!({
                "jsonrpc":"2.0", "id":9000, "method":"host/capability",
                "params":{
                    "capability":outer_request["params"]["host_capability"],"session":session,
                    "call":call,"method":"tools.call","params":{}
                }
            });
            server_writer.write_all(format!("{reverse_request}\n").as_bytes()).await.unwrap();
            let nested: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(nested["method"], "nested");
            let reply = json!({"jsonrpc":"2.0","id":nested["id"],"result":42});
            server_writer.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            let host_reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(host_reply["id"], 9000);
            assert_eq!(host_reply["result"], 42);
            assert_eq!(client.inner.pending.pending_count(), REQUEST_CAPACITY);

            for task in ordinary {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            }
            assert_eq!(client.inner.pending.pending_count(), 1);
            let reply = json!({"jsonrpc":"2.0","id":outer_request["id"],"result":{"ok":true,"output":null}});
            server_writer.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            assert!(outer.await.unwrap().unwrap().ok);
            assert_eq!(client.inner.pending.pending_count(), 0);

            let call = client.call("reused slot", json!({}), Duration::from_millis(1));
            assert!(matches!(call.await, Err(PluginError::Timeout { .. })));
            assert_eq!(client.inner.pending.pending_count(), 0);
            assert!(client.inner.admission.try_acquire("regular").unwrap().is_some());
        }).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn response_wins_over_a_stalled_batch_flush() {
        use std::time::Duration;

        let (writer, peer_read) = duplex(256);
        let (mut peer_write, reader) = duplex(256);
        let client = PluginClient::new(reader, writer);
        let call = client.call("first", json!({}), Duration::from_secs(1));
        let later = client.notify("later", json!("x".repeat(4096)));
        let mut later = std::pin::pin!(later);
        let mut call = std::pin::pin!(call);

        // Poll both producers before the writer can form its batch.
        tokio::select! {
            biased;
            result = &mut call => panic!("request completed early: {result:?}"),
            () = std::future::ready(()) => {}
        }
        tokio::select! {
            biased;
            result = &mut later => panic!("notification completed early: {result:?}"),
            () = std::future::ready(()) => {}
        }

        let peer = async {
            let mut lines = BufReader::new(peer_read).lines();
            let request: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["method"], "first");
            let reply = json!({"jsonrpc":"2.0", "id":request["id"], "result":true});
            peer_write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            // Keep the peer alive without reading the rest of the larger frame.
            lines
        };
        let (result, _unread) = tokio::join!(call, peer);
        assert_eq!(result.unwrap(), json!(true));
        tokio::select! {
            biased;
            result = &mut later => panic!("later frame should still be blocked: {result:?}"),
            () = std::future::ready(()) => {}
        }
    }

    #[tokio::test]
    async fn notifications_preserve_broken_pipe_errors() {
        let (writer, peer_read) = duplex(256);
        let (_peer_write, reader) = duplex(256);
        drop(peer_read);
        let client = PluginClient::new(reader, writer);
        let (first, second) = tokio::join!(
            client.notify("first", json!({})),
            client.notify("second", json!("x".repeat(8192))),
        );
        for result in [first, second] {
            assert!(
                matches!(result, Err(PluginError::Io(message)) if message.contains("broken pipe"))
            );
        }
    }

    #[tokio::test]
    async fn close_signal_fires_after_successful_reply_followed_by_eof() {
        let (mut server_writer, client_reader) = duplex(1024);
        let (client_writer, server_reader) = duplex(1024);
        let client = PluginClient::new(client_reader, client_writer);
        let call_client = client.clone();
        let call_task = tokio::spawn(async move {
            call_client
                .call("test/method", json!({}), std::time::Duration::from_secs(60))
                .await
        });

        let mut lines = BufReader::new(server_reader).lines();
        let line = lines.next_line().await.unwrap().unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        let response = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"ok": true},
        }))
        .unwrap();
        server_writer.write_all(&response).await.unwrap();
        server_writer.write_all(b"\n").await.unwrap();
        server_writer.shutdown().await.unwrap();

        let result = call_task.await.unwrap().unwrap();
        assert_eq!(result, json!({"ok": true}));

        let closed = client.closed_token();
        tokio::time::timeout(std::time::Duration::from_millis(250), closed.cancelled())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn lifecycle_timeout_closes_bundle_during_blocked_write() {
        let (_reader_peer, client_reader) = duplex(1);
        let (client_writer, _writer_peer) = duplex(1);
        let client = PluginClient::new_with_protocol(client_reader, client_writer, true);
        let method = super::METHOD_INITIALIZE;
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            client.call(
                method,
                json!({"payload": "x".repeat(4096)}),
                std::time::Duration::from_millis(20),
            ),
        )
        .await
        .unwrap();

        assert!(matches!(
            result,
            Err(PluginError::Timeout { method: timed_out_method })
                if timed_out_method == method
        ));
        assert!(client.is_closed());
    }

    #[tokio::test]
    async fn bundle_timeout_revokes_capability_and_preserves_in_flight_sibling() {
        use std::{sync::Arc, time::Duration};

        let command = [
            "python3",
            "-u",
            "-c",
            r#"
import json, sys

def send(**frame):
    print(json.dumps(dict(jsonrpc="2.0", **frame)))

slow = sibling = None
for line in sys.stdin:
    req = json.loads(line)
    method = req.get("method")
    if method == "initialize":
        send(id=req["id"], result={
            "protocol_version": 1,
            "plugin": {"id": "timeout-fixture", "version": "0.1.0", "kind": "rust"},
            "hooks": [], "tools": []
        })
    elif method == "tool/call":
        slow = req["id"]
        p = req["params"]
        send(id=9000, method="host/capability", params={
            "capability": p["host_capability"], "session": p["session"],
            "call": p["call"], "method": "context.describe", "params": {}
        })
    elif method == "sibling":
        sibling = req["id"]
    elif req.get("id") == 9000:
        assert req["error"]["code"] == -32001 and slow is not None and sibling is not None
        send(id=slow, result={"ok": True, "output": "late"})
        send(id=sibling, result={"done": True})
    elif method == "shutdown":
        send(id=req["id"], result={})
        break
"#,
        ]
        .map(str::to_owned);
        let cwd = std::env::current_dir().unwrap();
        let (client, mut guard) = PluginClient::spawn_bundle(&command, &cwd, None).unwrap();
        client
            .initialize(super::HostInfo {
                name: "hya".into(),
                version: "test".into(),
            })
            .await
            .unwrap();

        let (dropped, mut observed) = tokio::sync::oneshot::channel();
        let capability = Arc::new(BlockingCapability {
            entered: tokio::sync::Notify::new(),
            dropped: std::sync::Mutex::new(Some(dropped)),
        });
        let slow = client.call_tool_with_capability_timeout(
            "slow",
            hya_native_v3_wire::domain::SessionId::new(),
            hya_native_v3_wire::domain::ToolCallId::new(),
            json!({}),
            capability.clone(),
            Duration::from_millis(500),
        );
        let sibling = client.call("sibling", json!({}), Duration::from_secs(3));
        let inspect = async {
            tokio::time::timeout(Duration::from_secs(2), capability.entered.notified())
                .await
                .unwrap();
            assert_eq!(client.inner.pending.pending_count(), 2);
            assert_eq!(
                super::lock_capabilities(&client.inner.capabilities).len(),
                1
            );
        };
        let (slow, sibling, ()) = tokio::join!(slow, sibling, inspect);
        assert!(matches!(slow, Err(PluginError::Timeout { .. })));
        assert_eq!(sibling.unwrap(), json!({"done": true}));
        assert!(!client.is_closed());
        assert_eq!(client.inner.pending.pending_count(), 0);
        assert!(super::lock_capabilities(&client.inner.capabilities).is_empty());
        assert!(
            observed.try_recv().is_ok(),
            "expired host operation must be dropped"
        );
        guard.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn tool_waves_receive_priority_replies_with_a_full_request_lane() {
        use crate::child_io::rpc::REQUEST_CAPACITY;
        use serde_json::Value;
        use std::{sync::Arc, time::Duration};

        struct Echo(tokio::sync::mpsc::UnboundedSender<()>);

        #[async_trait::async_trait]
        impl super::HostCapabilityHandler for Echo {
            async fn handle(
                &self,
                _method: &str,
                params: Value,
            ) -> Result<Value, super::JsonRpcError> {
                self.0.send(()).unwrap();
                Ok(params)
            }
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            let (client_write, child_read) = duplex(1024);
            let (mut child_write, client_read) = duplex(4096);
            let client = PluginClient::new_with_protocol(client_read, client_write, true);
            let mut lines = BufReader::new(child_read);
            let (handled, mut observed) = tokio::sync::mpsc::unbounded_channel();
            let handler = Arc::new(Echo(handled));
            for _ in 0..2 {
                let calls = (0..4)
                    .map(|_| {
                        tokio::spawn({
                            let client = client.clone();
                            let handler = handler.clone();
                            async move {
                                client
                                    .call_tool_with_capability(
                                        "outer",
                                        hya_native_v3_wire::domain::SessionId::new(),
                                        hya_native_v3_wire::domain::ToolCallId::new(),
                                        json!({}),
                                        handler,
                                    )
                                    .await
                            }
                        })
                    })
                    .collect::<Vec<_>>();

                let mut tool_ids = Vec::new();
                let mut reverses = String::new();
                let mut line = String::new();
                for reverse_id in 9000..9004 {
                    line.clear();
                    lines.read_line(&mut line).await.unwrap();
                    let tool: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(tool["method"], "tool/call");
                    tool_ids.push(tool["id"].clone());
                    let p = &tool["params"];
                    let reverse = json!({
                        "jsonrpc": "2.0", "id": reverse_id, "method": "host/capability",
                        "params": {"capability": p["host_capability"], "call": p["call"],
                            "session": p["session"], "method": "echo", "params": reverse_id}
                    });
                    reverses.push_str(&format!("{reverse}\n"));
                }

                let blocking = tokio::spawn({
                    let client = client.clone();
                    async move { client.notify("block", json!("x".repeat(16384))).await }
                });
                // Wait until the writer is stuck in the large frame on the 1 KiB pipe.
                assert_eq!(
                    tokio::io::AsyncReadExt::read_u8(&mut lines).await.unwrap(),
                    b'{'
                );
                let params = json!({});
                let mut queued = (0..REQUEST_CAPACITY)
                    .map(|_| Box::pin(client.notify("queued", params.clone())))
                    .collect::<Vec<_>>();
                // Poll each producer once while the writer is blocked. Each queues a
                // frame and waits for its flush, occupying every request-lane slot.
                for call in &mut queued {
                    tokio::select! {
                        biased;
                        result = call => panic!("queued frame completed early: {result:?}"),
                        () = std::future::ready(()) => {}
                    }
                }
                child_write.write_all(reverses.as_bytes()).await.unwrap();
                for _ in 0..4 {
                    observed.recv().await.unwrap();
                }

                line.clear();
                lines.read_line(&mut line).await.unwrap(); // finish the active large frame
                blocking.await.unwrap().unwrap();
                let mut ids = Vec::new();
                for _ in 0..4 {
                    line.clear();
                    lines.read_line(&mut line).await.unwrap();
                    let reply: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(reply["id"], reply["result"]);
                    ids.push(reply["id"].as_u64().unwrap());
                }
                ids.sort_unstable();
                assert_eq!(ids, [9000, 9001, 9002, 9003]);

                for id in tool_ids {
                    let reply =
                        json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true, "output": null}});
                    child_write
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                }
                for call in calls {
                    assert!(call.await.unwrap().unwrap().ok);
                }
                for _ in 0..REQUEST_CAPACITY {
                    line.clear();
                    lines.read_line(&mut line).await.unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["method"], "queued");
                }
                for call in queued {
                    call.await.unwrap();
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn bundle_transport_rejects_child_originated_request() {
        let (mut server_writer, client_reader) = duplex(1024);
        let (client_writer, _server_reader) = duplex(1024);
        let client = PluginClient::new_with_protocol(client_reader, client_writer, true);
        let request = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "child/request",
            "params": {"value": true},
        }))
        .unwrap();

        server_writer.write_all(&request).await.unwrap();
        server_writer.write_all(b"\n").await.unwrap();

        let closed = client.closed_token();
        tokio::time::timeout(std::time::Duration::from_millis(250), closed.cancelled())
            .await
            .unwrap();
        assert!(client.is_closed());
    }

    #[tokio::test]
    async fn bundle_transport_rejects_child_originated_notification() {
        let (mut server_writer, client_reader) = duplex(1024);
        let (client_writer, _server_reader) = duplex(1024);
        let client = PluginClient::new_with_protocol(client_reader, client_writer, true);
        let notification = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": "child/notification",
            "params": {"value": true},
        }))
        .unwrap();

        server_writer.write_all(&notification).await.unwrap();
        server_writer.write_all(b"\n").await.unwrap();

        let closed = client.closed_token();
        tokio::time::timeout(std::time::Duration::from_millis(250), closed.cancelled())
            .await
            .unwrap();
        assert!(client.is_closed());
    }

    #[tokio::test]
    async fn bundle_transport_rejects_blank_stdout_frame() {
        let (mut server_writer, client_reader) = duplex(1024);
        let (client_writer, _server_reader) = duplex(1024);
        let client = PluginClient::new_with_protocol(client_reader, client_writer, true);

        server_writer.write_all(b"\n").await.unwrap();

        let closed = client.closed_token();
        tokio::time::timeout(std::time::Duration::from_millis(250), closed.cancelled())
            .await
            .unwrap();
        assert!(client.is_closed());
    }
}
