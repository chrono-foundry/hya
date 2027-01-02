//! Bidirectional `ProcessBus` v2 host integration:
//! - Outbound JS -> host `bus/discover`, `bus/invoke`, `bus/invoke_next`, and `bus/stream_open`
//! - Inbound host -> JS `bus/invoke` (`Endpoint`) and `bus/stream_open` (`StreamEndpoint`)
//! - Bidirectional `1..=16` bus status <-> `JsonRpcError` mapping and lossless payload codec

use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use base64::Engine as _;
use futures::future::BoxFuture;
use hya_domain::domain::bus_mount::{
    CapabilitySpecDecl, MountExportDecl, MountPoint, SystemMountKind,
};
use serde_json::{Value, json};

use crate::hya_bus::{
    self as bus, CallContext, Endpoint, Error, MountHandler, Offer, Reply, Spec, StreamEndpoint,
    StreamHandler, StreamLimits, StreamPeer, StreamRequest,
};
use crate::load::bus_bridge;
use crate::mount_table::{ExecutionMode, MountNode, PROCESS_INSTANCE_BIT};
use crate::plugin::messages::{
    BusInvokeParams, BusInvokeReply, BusSpecWire, BusStreamOpenParams,
    DEFAULT_BUS_STREAM_CREDIT_WINDOW,
};
use crate::plugin::protocol::{JsonRpcError, codes};
use crate::plugin::{
    BUS_STREAM_RECORD_BYTES, BusCallLayer, BusCallScope, PluginConn, PluginError, monotonic_ns,
};

/// Canonical hya-bus / gRPC status codes (`1..=16`).
pub const STATUS_CANCELLED: u32 = 1;
pub const STATUS_UNKNOWN: u32 = 2;
pub const STATUS_INVALID_ARGUMENT: u32 = 3;
pub const STATUS_DEADLINE_EXCEEDED: u32 = 4;
pub const STATUS_NOT_FOUND: u32 = 5;
pub const STATUS_ALREADY_EXISTS: u32 = 6;
pub const STATUS_PERMISSION_DENIED: u32 = 7;
pub const STATUS_RESOURCE_EXHAUSTED: u32 = 8;
pub const STATUS_FAILED_PRECONDITION: u32 = 9;
pub const STATUS_ABORTED: u32 = 10;
pub const STATUS_OUT_OF_RANGE: u32 = 11;
pub const STATUS_UNIMPLEMENTED: u32 = 12;
pub const STATUS_INTERNAL: u32 = 13;
pub const STATUS_UNAVAILABLE: u32 = 14;
pub const STATUS_DATA_LOSS: u32 = 15;
pub const STATUS_UNAUTHENTICATED: u32 = 16;

#[cfg(all(unix, feature = "native-v3"))]
const _: () = {
    use hya_native_v3_wire::ffi;
    assert!(STATUS_CANCELLED == ffi::STATUS_CANCELLED);
    assert!(STATUS_UNKNOWN == ffi::STATUS_UNKNOWN);
    assert!(STATUS_INVALID_ARGUMENT == ffi::STATUS_INVALID_ARGUMENT);
    assert!(STATUS_DEADLINE_EXCEEDED == ffi::STATUS_DEADLINE_EXCEEDED);
    assert!(STATUS_NOT_FOUND == ffi::STATUS_NOT_FOUND);
    assert!(STATUS_ALREADY_EXISTS == ffi::STATUS_ALREADY_EXISTS);
    assert!(STATUS_PERMISSION_DENIED == ffi::STATUS_PERMISSION_DENIED);
    assert!(STATUS_RESOURCE_EXHAUSTED == ffi::STATUS_RESOURCE_EXHAUSTED);
    assert!(STATUS_FAILED_PRECONDITION == ffi::STATUS_FAILED_PRECONDITION);
    assert!(STATUS_ABORTED == ffi::STATUS_ABORTED);
    assert!(STATUS_OUT_OF_RANGE == ffi::STATUS_OUT_OF_RANGE);
    assert!(STATUS_UNIMPLEMENTED == ffi::STATUS_UNIMPLEMENTED);
    assert!(STATUS_INTERNAL == ffi::STATUS_INTERNAL);
    assert!(STATUS_UNAVAILABLE == ffi::STATUS_UNAVAILABLE);
    assert!(STATUS_DATA_LOSS == ffi::STATUS_DATA_LOSS);
    assert!(STATUS_UNAUTHENTICATED == ffi::STATUS_UNAUTHENTICATED);
};

#[cfg(all(unix, feature = "native-v3"))]
const CONDUIT_HEADER_BYTES: u64 = size_of::<hya_native_v3_wire::ffi::ConduitRecordHeader>() as u64;
#[cfg(not(all(unix, feature = "native-v3")))]
const CONDUIT_HEADER_BYTES: u64 = 64;

static NEXT_PROCESS_STREAM_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_stream_id() -> u64 {
    (1u64 << 63) | NEXT_PROCESS_STREAM_ID.fetch_add(1, Ordering::Relaxed)
}

const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
const INVOKE_TIMEOUT: Duration = Duration::from_secs(30);

static NEXT_PROCESS_BUS_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// Allocate a unique non-zero bus instance ID for one JS `mode: process` bundle generation.
#[must_use]
pub fn next_process_bus_instance() -> u64 {
    PROCESS_INSTANCE_BIT | NEXT_PROCESS_BUS_INSTANCE.fetch_add(1, Ordering::Relaxed)
}

#[must_use]
pub fn status_name(code: u32) -> &'static str {
    match code {
        STATUS_CANCELLED => "CANCELLED",
        STATUS_UNKNOWN => "UNKNOWN",
        STATUS_INVALID_ARGUMENT => "INVALID_ARGUMENT",
        STATUS_DEADLINE_EXCEEDED => "DEADLINE_EXCEEDED",
        STATUS_NOT_FOUND => "NOT_FOUND",
        STATUS_ALREADY_EXISTS => "ALREADY_EXISTS",
        STATUS_PERMISSION_DENIED => "PERMISSION_DENIED",
        STATUS_RESOURCE_EXHAUSTED => "RESOURCE_EXHAUSTED",
        STATUS_FAILED_PRECONDITION => "FAILED_PRECONDITION",
        STATUS_ABORTED => "ABORTED",
        STATUS_OUT_OF_RANGE => "OUT_OF_RANGE",
        STATUS_UNIMPLEMENTED => "UNIMPLEMENTED",
        STATUS_INTERNAL => "INTERNAL",
        STATUS_UNAVAILABLE => "UNAVAILABLE",
        STATUS_DATA_LOSS => "DATA_LOSS",
        STATUS_UNAUTHENTICATED => "UNAUTHENTICATED",
        _ => "UNKNOWN",
    }
}

#[must_use]
pub fn status_rpc_code(code: u32) -> i64 {
    match code {
        STATUS_CANCELLED => -32004,
        STATUS_UNKNOWN | STATUS_INTERNAL => codes::INTERNAL_ERROR,
        STATUS_INVALID_ARGUMENT => codes::INVALID_PARAMS,
        STATUS_DEADLINE_EXCEEDED => -32005,
        STATUS_NOT_FOUND => -32006,
        STATUS_ALREADY_EXISTS => -32007,
        STATUS_PERMISSION_DENIED => codes::PERMISSION_DENIED,
        STATUS_RESOURCE_EXHAUSTED => -32008,
        STATUS_FAILED_PRECONDITION => -32009,
        STATUS_ABORTED => -32010,
        STATUS_OUT_OF_RANGE => -32011,
        STATUS_UNIMPLEMENTED => codes::METHOD_NOT_FOUND,
        STATUS_UNAVAILABLE => -32014,
        STATUS_DATA_LOSS => -32015,
        STATUS_UNAUTHENTICATED => -32016,
        _ => codes::INTERNAL_ERROR,
    }
}

pub fn rpc_error(bus_status: u32, message: impl Into<String>) -> JsonRpcError {
    JsonRpcError {
        code: status_rpc_code(bus_status),
        message: message.into(),
        data: Some(json!({
            "bus_status": bus_status,
            "status_name": status_name(bus_status),
        })),
    }
}

fn plugin_error_to_bus(error: PluginError, is_stream_open: bool) -> Error {
    match error {
        PluginError::Rpc { code, data, .. } => {
            if let Some(status) = data
                .as_ref()
                .and_then(|d| d.get("bus_status"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&s| (STATUS_CANCELLED..=STATUS_UNAUTHENTICATED).contains(&s))
            {
                return Error::Provider(status);
            }
            match code {
                c if c == codes::METHOD_NOT_FOUND => Error::Unsupported,
                c if c == codes::INVALID_PARAMS => Error::Invalid,
                c if c == codes::PERMISSION_DENIED => Error::Denied,
                _ if is_stream_open => Error::Refused,
                c if c == codes::INTERNAL_ERROR => Error::Provider(STATUS_INTERNAL),
                _ => Error::Refused,
            }
        }
        PluginError::OversizedLine(_) => Error::Limit,
        PluginError::Timeout { .. } => Error::Deadline,
        PluginError::Json(_) => Error::BadReply,
        _ => Error::Unavailable,
    }
}

/// Decode a JS `ProcessBus` v2 payload (`payload_base64` wins over JSON `payload`;
/// absent both produces empty bytes, explicit JSON `null` encodes as `b"null"`).
pub fn decode_payload(
    payload: &Option<Value>,
    payload_base64: Option<&str>,
) -> Result<Vec<u8>, JsonRpcError> {
    if let Some(b64) = payload_base64 {
        return base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .map_err(|e| {
                rpc_error(
                    STATUS_INVALID_ARGUMENT,
                    format!("invalid payload_base64: {e}"),
                )
            });
    }
    match payload {
        Some(value) => serde_json::to_vec(value).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid JSON payload: {e}"),
            )
        }),
        None => Ok(Vec::new()),
    }
}

/// Encode raw bytes for JS `ProcessBus` v2: valid UTF-8 JSON populates `payload`,
/// empty bytes omit both fields, and arbitrary binary round-trips via `payload_base64`.
#[must_use]
pub fn encode_payload(bytes: &[u8]) -> (Option<Value>, Option<String>) {
    if bytes.is_empty() {
        return (None, None);
    }
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        return (Some(value), None);
    }
    (
        None,
        Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
    )
}

pub fn spec_to_wire(spec: Spec) -> BusSpecWire {
    BusSpecWire {
        namespace: spec.namespace,
        operation: spec.operation,
        major: spec.major,
        revision: spec.revision,
        schema_sha256: Some(hex::encode(spec.schema_sha256)),
    }
}

fn spec_from_decl(decl: &CapabilitySpecDecl) -> Option<Spec> {
    let mut schema_sha256 = [0u8; 32];
    hex::decode_to_slice(decl.schema_sha256.as_deref()?, &mut schema_sha256).ok()?;
    let spec = Spec {
        namespace: decl.namespace.clone(),
        operation: decl.operation.clone(),
        major: decl.major,
        revision: decl.revision?,
        schema_sha256,
    };
    spec.validate().ok()?;
    Some(spec)
}

/// Frame credit advertised to a JS `ProcessBus` v2 peer (up to 64 frames in flight).
#[must_use]
pub fn process_frame_credit(limits: &StreamLimits) -> u32 {
    limits
        .total_records
        .clamp(1, DEFAULT_BUS_STREAM_CREDIT_WINDOW as usize) as u32
}

/// Byte credit advertised to a JS `ProcessBus` v2 peer, bounding in-flight bytes.
#[must_use]
pub fn process_byte_credit(limits: &StreamLimits) -> u64 {
    limits.total_bytes
}

/// Maximum single-frame payload bytes permitted for a process stream.
#[must_use]
pub fn process_record_bytes(limits: &StreamLimits) -> usize {
    limits
        .session_bytes
        .saturating_sub(CONDUIT_HEADER_BYTES)
        .min(BUS_STREAM_RECORD_BYTES as u64) as usize
}

/// Clamp peer-advertised initial send credits on caller-initiated `bus/stream_open`
/// so an untrusted peer cannot bypass the host's 64-frame or byte-window bounds.
/// Preserves `None` for legacy frame-only peers.
#[must_use]
pub fn clamp_peer_stream_credits(
    initial_credit: u32,
    initial_byte_credit: Option<u64>,
    host_byte_window: u64,
) -> (u32, Option<u64>) {
    let frame_credit = initial_credit.clamp(1, DEFAULT_BUS_STREAM_CREDIT_WINDOW);
    let byte_credit = initial_byte_credit.map(|b| b.clamp(1, host_byte_window.max(1)));
    (frame_credit, byte_credit)
}

/// Build validated `StreamLimits` for a JS caller's `bus/stream_open` request.
#[must_use]
pub fn process_stream_limits(
    initial_byte_credit: Option<u64>,
    initial_credit: u32,
) -> StreamLimits {
    const DEFAULT_SESSION_BYTES: u64 = 1024 * 1024;
    const MAX_SESSION_BYTES: u64 = 16 * DEFAULT_SESSION_BYTES;
    const DEFAULT_SESSION_RECORDS: u32 = 256;
    const MAX_SESSION_RECORDS: u32 = 4096;

    let (session_bytes, total_bytes) = match initial_byte_credit.filter(|&b| b > 0) {
        Some(req_total) => {
            let total = req_total.clamp(2 * 1024, 4 * MAX_SESSION_BYTES);
            let session = (total / 2).clamp(1024, MAX_SESSION_BYTES);
            (session, total.max(2 * session))
        }
        None => (DEFAULT_SESSION_BYTES, 2 * DEFAULT_SESSION_BYTES),
    };
    let (session_records, total_records) = if initial_credit > 0 {
        let total = u64::from(initial_credit)
            .saturating_mul(2)
            .clamp(32, u64::from(4 * MAX_SESSION_RECORDS)) as usize;
        let session = (total / 2).clamp(16, MAX_SESSION_RECORDS as usize);
        (session, total.max(2 * session))
    } else {
        (
            DEFAULT_SESSION_RECORDS as usize,
            (2 * DEFAULT_SESSION_RECORDS) as usize,
        )
    };
    StreamLimits {
        delivery_class: 1,
        session_bytes,
        total_bytes,
        session_records,
        total_records,
    }
}

fn call_budget(deadline_mono_ns: u64, default_timeout: Duration) -> Result<Duration, Error> {
    if deadline_mono_ns == 0 {
        return Ok(default_timeout);
    }
    let now = monotonic_ns();
    if now >= deadline_mono_ns {
        return Err(Error::Deadline);
    }
    Ok(Duration::from_nanos(deadline_mono_ns - now).min(default_timeout))
}

/// Whether a mount point is a callable exclusive system mount (excluding tools,
/// hooks, and static declarative resource domains).
fn is_callable_system_mount(point: &str) -> bool {
    matches!(
        MountPoint::parse(point),
        Ok(MountPoint::System {
            kind: SystemMountKind::Api
                | SystemMountKind::Driver
                | SystemMountKind::Uri
                | SystemMountKind::Provider
                | SystemMountKind::OAuth
                | SystemMountKind::Reducer,
            ..
        })
    )
}

fn is_tool(point: &str) -> bool {
    matches!(
        MountPoint::parse(point),
        Ok(MountPoint::System {
            kind: SystemMountKind::Tool,
            ..
        })
    )
}

/// Registered bus endpoints for one JS `mode: process` bundle.
#[derive(Default)]
pub struct ProcessOffers {
    pub contracts: Vec<Offer>,
    pub mounts: Vec<MountHandler>,
    pub streams: Vec<StreamHandler>,
}

struct PureProcess(crate::plugin::PluginClient);

struct ProcessEndpoint {
    conn: Weak<PluginConn>,
    mode: ExecutionMode,
}

/// Build `Offer`, `MountHandler`, and `StreamHandler` registrations for a JS
/// `mode: process` connection from its declared and runtime mount nodes.
pub fn process_endpoints(
    conn: &Arc<PluginConn>,
    declared: &[MountExportDecl],
    nodes: &[MountNode],
) -> ProcessOffers {
    let mut out = ProcessOffers::default();
    let mut seen_contracts = std::collections::HashSet::new();
    let mut seen_mounts = std::collections::HashSet::new();
    let mut seen_streams = std::collections::HashSet::new();

    for node in nodes {
        let endpoint = Arc::new(ProcessEndpoint {
            conn: Arc::downgrade(conn),
            mode: node.mode,
        });
        let spec = conn
            .contributions()
            .mounts
            .iter()
            .find(|m| m.point.canonical() == node.point)
            .and_then(|m| m.contract.as_ref())
            .or_else(|| {
                declared
                    .iter()
                    .find(|d| d.point.canonical() == node.point)?
                    .contract
                    .as_ref()
            })
            .and_then(spec_from_decl);

        if matches!(
            MountPoint::parse(&node.point),
            Ok(MountPoint::Contract { .. })
        ) && let Some(spec_val) = spec.clone()
            && seen_contracts.insert((
                spec_val.namespace.clone(),
                spec_val.operation.clone(),
                spec_val.major,
                spec_val.revision,
            ))
        {
            out.contracts.push(Offer {
                spec: spec_val,
                endpoint: endpoint.clone(),
            });
        }

        if is_callable_system_mount(&node.point) && seen_mounts.insert(node.point.clone()) {
            out.mounts.push(MountHandler {
                point: node.point.clone(),
                endpoint: endpoint.clone(),
            });
        }

        if node.supports_stream && !is_tool(&node.point) && seen_streams.insert(node.point.clone())
        {
            out.streams.push(StreamHandler {
                point: node.point.clone(),
                spec,
                endpoint,
            });
        }
    }
    out
}

impl ProcessEndpoint {
    fn build_scope(&self, ctx: &CallContext, spec: Option<&Spec>) -> BusCallScope {
        match self.mode {
            ExecutionMode::Pure => BusCallScope {
                session: None,
                call_chain: ctx.call_chain.clone(),
                layer: None,
                deadline_mono_ns: ctx.deadline_mono_ns,
                cancel: ctx.cancel.child_token(),
            },
            ExecutionMode::Scoped => BusCallScope {
                session: Some(ctx.session),
                call_chain: ctx.call_chain.clone(),
                layer: ctx.mount_point.clone().map(|point| BusCallLayer::Mount {
                    point,
                    cursor: ctx.stack_cursor as u32,
                    exact: spec.cloned().map(spec_to_wire),
                }),
                deadline_mono_ns: ctx.deadline_mono_ns,
                cancel: ctx.cancel.child_token(),
            },
        }
    }
}

impl ProcessEndpoint {
    fn pin(&self) -> Result<Arc<PureProcess>, Error> {
        if self.mode != ExecutionMode::Pure {
            return Err(Error::Incompatible);
        }
        let client = self
            .conn
            .upgrade()
            .and_then(|c| c.pin_client())
            .ok_or(Error::Unavailable)?;
        Ok(Arc::new(PureProcess(client)))
    }
}

impl PureProcess {
    fn reply(&self, raw: Value) -> Result<Reply, Error> {
        if self.0.is_closed() {
            return Err(Error::Unavailable);
        }
        let reply: BusInvokeReply = serde_json::from_value(raw).map_err(|_| Error::BadReply)?;
        if reply.payload.is_some() {
            return Err(Error::BadReply);
        }
        let payload =
            decode_payload(&None, reply.payload_base64.as_deref()).map_err(|_| Error::BadReply)?;
        Ok(Reply {
            payload,
            events: Vec::new(),
        })
    }
}

impl Endpoint for PureProcess {
    fn execute_if_fits<'a>(
        &'a self,
        ctx: CallContext,
        spec: &'a Spec,
        body: bus::UnaryPayload<'a>,
    ) -> BoxFuture<'a, Result<Option<Reply>, Error>> {
        Box::pin(async move {
            let budget = call_budget(ctx.deadline_mono_ns, INVOKE_TIMEOUT)?;
            if self.0.is_closed() {
                return Err(Error::Unavailable);
            }
            let params =
                json!({"exact":spec_to_wire(spec.clone()),"call_chain_id":ctx.call_chain.id});
            self.0
                .try_bus_invoke_binary(params, budget, body.input_bytes, body.reply_bytes, || {
                    base64::engine::general_purpose::STANDARD.encode((body.encode)())
                })
                .await
                .map_err(|e| plugin_error_to_bus(e, false))?
                .map(|raw| self.reply(raw))
                .transpose()
        })
    }

    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Reply, Error>> {
        Box::pin(async move {
            let budget = call_budget(ctx.deadline_mono_ns, INVOKE_TIMEOUT)?;
            if self.0.is_closed() {
                return Err(Error::Unavailable);
            }
            // Never issue a reverse RPC token. Protobuf is opaque even if the
            // bytes also happen to be valid JSON.
            let params = json!({
                "exact": spec_to_wire(spec.ok_or(Error::Invalid)?.clone()),
                "payload_base64": base64::engine::general_purpose::STANDARD.encode(payload),
                "call_chain_id": ctx.call_chain.id,
            });
            let raw = self
                .0
                .bus_invoke(params, budget)
                .await
                .map_err(|e| plugin_error_to_bus(e, false))?;
            self.reply(raw)
        })
    }
}

impl Endpoint for ProcessEndpoint {
    fn bind_pure(self: Arc<Self>) -> Result<Arc<dyn Endpoint>, Error> {
        Ok(self.pin()?)
    }

    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Reply, Error>> {
        Box::pin(async move {
            if payload.len() > bus::MAX_PAYLOAD {
                return Err(Error::Limit);
            }
            if ctx.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let conn = self.conn.upgrade().ok_or(Error::Unavailable)?;
            let budget = call_budget(ctx.deadline_mono_ns, INVOKE_TIMEOUT)?;
            let (json_payload, payload_base64) = encode_payload(&payload);
            let mount_point = ctx
                .mount_point
                .as_deref()
                .map(MountPoint::parse)
                .transpose()
                .map_err(|_| Error::Invalid)?;
            let scope = self.build_scope(&ctx, spec);
            let params = BusInvokeParams {
                mount_point,
                exact: spec.cloned().map(spec_to_wire),
                preferred_provider: None,
                payload: json_payload,
                payload_base64,
                session: (self.mode == ExecutionMode::Scoped).then_some(ctx.session),
                stack_cursor: (self.mode == ExecutionMode::Scoped)
                    .then_some(ctx.stack_cursor as u32),
                call_chain_id: Some(ctx.call_chain.id),
                host_capability: None,
            };
            let invoking = tokio::time::timeout(budget, conn.bus_invoke(params, scope, budget));
            let raw = tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => return Err(Error::Cancelled),
                res = invoking => res
                    .map_err(|_| Error::Deadline)?
                    .map_err(|e| plugin_error_to_bus(e, false))?,
            };
            let reply: BusInvokeReply = serde_json::from_value(raw).map_err(|_| Error::BadReply)?;
            let bytes = decode_payload(&reply.payload, reply.payload_base64.as_deref())
                .map_err(|_| Error::BadReply)?;
            if bytes.len() > bus::MAX_PAYLOAD {
                return Err(Error::Limit);
            }
            Ok(Reply {
                payload: bytes,
                events: Vec::new(),
            })
        })
    }
}

fn open_params(
    ctx: &CallContext,
    spec: Option<&Spec>,
    request: &StreamRequest,
    scoped: bool,
) -> Result<BusStreamOpenParams, Error> {
    let metadata = if request.metadata.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&request.metadata).map_err(|_| Error::Invalid)?
    };
    let frame_credit = process_frame_credit(&request.limits);
    let byte_credit = process_byte_credit(&request.limits);
    Ok(BusStreamOpenParams {
        stream_id: Some(format!("host-stream:{}", request.stream_id)),
        mount_point: ctx
            .mount_point
            .as_deref()
            .map(MountPoint::parse)
            .transpose()
            .map_err(|_| Error::Invalid)?,
        exact: spec.cloned().map(spec_to_wire),
        preferred_provider: None,
        initial_credit: frame_credit,
        initial_byte_credit: Some(byte_credit),
        metadata,
        session: scoped.then_some(ctx.session),
        host_capability: None,
    })
}

impl StreamEndpoint for PureProcess {
    fn open_stream<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        request: StreamRequest,
    ) -> BoxFuture<'a, Result<StreamPeer, Error>> {
        Box::pin(async move {
            let budget = call_budget(ctx.deadline_mono_ns, ACCEPT_TIMEOUT)?;
            let params = open_params(&ctx, spec, &request, false)?;
            let opening = tokio::time::timeout(
                budget,
                self.0
                    .open_bus_stream(params, process_record_bytes(&request.limits), budget),
            );
            let stream = tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => return Err(Error::Cancelled),
                opened = opening => opened
                    .map_err(|_| Error::Deadline)?
                    .map_err(|e| plugin_error_to_bus(e, true))?,
            };
            Ok(Box::new(bus_bridge::Provider::Process(stream)) as StreamPeer)
        })
    }
}

impl StreamEndpoint for ProcessEndpoint {
    fn bind_pure_stream(self: Arc<Self>) -> Result<Arc<dyn StreamEndpoint>, Error> {
        Ok(self.pin()?)
    }

    fn open_stream<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        request: StreamRequest,
    ) -> BoxFuture<'a, Result<StreamPeer, Error>> {
        Box::pin(async move {
            if ctx.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let conn = self.conn.upgrade().ok_or(Error::Unavailable)?;
            let params = open_params(&ctx, spec, &request, self.mode == ExecutionMode::Scoped)?;
            let record_bytes = process_record_bytes(&request.limits);
            let byte_credit = process_byte_credit(&request.limits);
            let scope = self.build_scope(&ctx, spec);
            let budget = call_budget(ctx.deadline_mono_ns, ACCEPT_TIMEOUT)?;
            let opening = tokio::time::timeout(
                budget,
                conn.open_bus_stream_scoped(
                    params,
                    Some(scope),
                    record_bytes,
                    Some(byte_credit),
                    budget,
                ),
            );
            let stream = tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => return Err(Error::Cancelled),
                opened = opening => opened
                    .map_err(|_| Error::Deadline)?
                    .map_err(|e| plugin_error_to_bus(e, true))?,
            };
            Ok(Box::new(bus_bridge::Provider::Process(stream)) as StreamPeer)
        })
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::plugin::BusStreamFrame;
    use crate::plugin::PluginClient;
    use tokio::io::{AsyncBufReadExt, BufReader, duplex};

    #[test]
    fn clamp_peer_stream_credits_bounds_oversized_and_zero_values() {
        let host_bytes = 64 * 1024;
        assert_eq!(
            clamp_peer_stream_credits(u32::MAX, Some(u64::MAX), host_bytes),
            (DEFAULT_BUS_STREAM_CREDIT_WINDOW, Some(host_bytes))
        );
        assert_eq!(
            clamp_peer_stream_credits(0, Some(0), host_bytes),
            (1, Some(1))
        );
        assert_eq!(clamp_peer_stream_credits(16, None, host_bytes), (16, None));
        assert_eq!(
            clamp_peer_stream_credits(u32::MAX, None, host_bytes),
            (DEFAULT_BUS_STREAM_CREDIT_WINDOW, None)
        );
    }

    #[tokio::test]
    async fn accept_incoming_bus_stream_with_clamped_credits_caps_host_sends() {
        let (client_io, server_io) = duplex(512 * 1024);
        let (read, write) = tokio::io::split(client_io);
        let client = PluginClient::new(read, write);
        let (peer_read, _peer_write) = tokio::io::split(server_io);
        let drain = tokio::spawn(async move {
            let mut lines = BufReader::new(peer_read).lines();
            while let Ok(Some(_)) = lines.next_line().await {}
        });

        // 1) Oversized frame & byte credits must clamp to 64 frames and host_byte_window (2048 B).
        let host_byte_window = 2048u64;
        let (peer_frame_credit, peer_byte_credit) =
            clamp_peer_stream_credits(u32::MAX, Some(u64::MAX), host_byte_window);
        let frame_stream = client
            .accept_incoming_bus_stream(
                "clamp-frames".into(),
                DEFAULT_BUS_STREAM_CREDIT_WINDOW,
                Some(host_byte_window),
                peer_frame_credit,
                peer_byte_credit,
                1024,
            )
            .unwrap();
        let small = |seq| BusStreamFrame {
            seq,
            flags: 0,
            payload: vec![b'x'; 8],
        };
        for seq in 1..=u64::from(DEFAULT_BUS_STREAM_CREDIT_WINDOW) {
            frame_stream.send(&small(seq)).await.unwrap();
        }
        let blocked_frame = tokio::time::timeout(
            Duration::from_millis(60),
            frame_stream.send(&small(u64::from(DEFAULT_BUS_STREAM_CREDIT_WINDOW) + 1)),
        )
        .await;
        assert!(
            blocked_frame.is_err(),
            "65th frame must block when peer initial_credit was u32::MAX"
        );
        frame_stream.close(0, None);

        // 2) Oversized byte credit clamps to host_byte_window even when frame permits remain.
        let byte_stream = client
            .accept_incoming_bus_stream(
                "clamp-bytes".into(),
                DEFAULT_BUS_STREAM_CREDIT_WINDOW,
                Some(host_byte_window),
                peer_frame_credit,
                peer_byte_credit,
                1024,
            )
            .unwrap();
        let large = |seq| BusStreamFrame {
            seq,
            flags: 0,
            payload: vec![b'y'; 1024],
        };
        byte_stream.send(&large(1)).await.unwrap();
        byte_stream.send(&large(2)).await.unwrap();
        let blocked_bytes =
            tokio::time::timeout(Duration::from_millis(60), byte_stream.send(&large(3))).await;
        assert!(
            blocked_bytes.is_err(),
            "3rd 1024-byte frame must block when peer initial_byte_credit was u64::MAX"
        );
        byte_stream.close(0, None);

        // 3) Legacy frame-only peer (initial_byte_credit: None) stays frame-only while clamping frames.
        let (legacy_frames, legacy_bytes) =
            clamp_peer_stream_credits(u32::MAX, None, host_byte_window);
        assert_eq!(legacy_frames, DEFAULT_BUS_STREAM_CREDIT_WINDOW);
        assert_eq!(legacy_bytes, None);
        let legacy_stream = client
            .accept_incoming_bus_stream(
                "clamp-legacy".into(),
                DEFAULT_BUS_STREAM_CREDIT_WINDOW,
                Some(host_byte_window),
                legacy_frames,
                legacy_bytes,
                1024,
            )
            .unwrap();
        legacy_stream.send(&large(1)).await.unwrap();
        legacy_stream.send(&large(2)).await.unwrap();
        legacy_stream.send(&large(3)).await.unwrap();
        legacy_stream.close(0, None);

        client.shutdown().await;
        drain.abort();
    }
}
