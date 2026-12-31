//! Bidirectional `ProcessBus` v2 host integration:
//! - Outbound JS -> host `bus/discover`, `bus/invoke`, `bus/invoke_next`, and `bus/stream_open`
//! - Inbound host -> JS `bus/invoke` (`Endpoint`) and `bus/stream_open` (`StreamEndpoint`)
//! - Bidirectional `1..=16` bus status <-> `JsonRpcError` mapping and lossless payload codec

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use hya_domain::domain::{
    SessionId,
    bundle::{ApiMethod, ApiScope},
    bus_mount::{MountPoint, SystemMountKind},
    tool_error::{FailureKind, ToolFailure},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::bus_bridge;
use crate::app::host_runtime::AppHostRuntime;
use crate::engine::hya_bus::{
    self as bus, Error, LayerReply, Reply, Spec, StreamRequest, StreamTarget,
};
use crate::engine::mount_table::{
    MountStatus, ResolvedExclusiveStack, ResolvedMount, is_process_bus_instance,
};
use crate::engine::{BundleApiCall, SourceApis};
use crate::plugin::messages::{
    BusDiscoverParams, BusDiscoverResult, BusInvokeNextParams, BusInvokeParams, BusInvokeResult,
    BusMatchWire, BusSpecWire, BusStreamOpenParams, BusStreamOpenResult, METHOD_BUS_DISCOVER,
    METHOD_BUS_INVOKE, METHOD_BUS_INVOKE_NEXT, METHOD_BUS_STREAM_OPEN,
};
use crate::plugin::protocol::{JsonRpcError, codes};
use crate::plugin::{
    BusCallLayer, BusCallScope, BusReverseHandler, PluginClient, PluginError, ProcessBusFrame,
    monotonic_ns,
};
use crate::tool::NextToolError;
use crate::tool::host_runtime::{BundleApiInvocation, HostError, ports::ExtensionDispatch as _};

use hya_bus_host::load::process_bus::*;

static NEXT_PROCESS_STREAM_ID: AtomicU64 = AtomicU64::new(1);

fn next_stream_id() -> u64 {
    (1u64 << 63) | NEXT_PROCESS_STREAM_ID.fetch_add(1, Ordering::Relaxed)
}

fn bus_error_status(error: &Error) -> u32 {
    match error {
        Error::Invalid => STATUS_INVALID_ARGUMENT,
        Error::Limit => STATUS_RESOURCE_EXHAUSTED,
        Error::Missing => STATUS_NOT_FOUND,
        Error::Incompatible | Error::Ambiguous | Error::Conflict | Error::Refused => {
            STATUS_FAILED_PRECONDITION
        }
        Error::Unsupported => STATUS_UNIMPLEMENTED,
        Error::Denied => STATUS_PERMISSION_DENIED,
        Error::Unavailable => STATUS_UNAVAILABLE,
        Error::Cancelled => STATUS_CANCELLED,
        Error::Deadline => STATUS_DEADLINE_EXCEEDED,
        Error::BadReply | Error::PureEvents => STATUS_DATA_LOSS,
        Error::Provider(code) => *code,
    }
}

fn bus_error_to_rpc(error: Error) -> JsonRpcError {
    rpc_error(bus_error_status(&error), error.to_string())
}

fn failure_status(failure: &ToolFailure) -> u32 {
    match failure.kind() {
        FailureKind::Cancelled => STATUS_CANCELLED,
        FailureKind::Input => STATUS_INVALID_ARGUMENT,
        FailureKind::Permission => STATUS_PERMISSION_DENIED,
        FailureKind::Overloaded => STATUS_RESOURCE_EXHAUSTED,
        FailureKind::Conflict => STATUS_FAILED_PRECONDITION,
        FailureKind::Timeout => STATUS_DEADLINE_EXCEEDED,
        _ => STATUS_INTERNAL,
    }
}

fn host_error_status(err: &HostError) -> u32 {
    match err {
        HostError::NotFound(_) => STATUS_NOT_FOUND,
        HostError::InvalidInput(_) => STATUS_INVALID_ARGUMENT,
        HostError::PermissionDenied(_) => STATUS_PERMISSION_DENIED,
        HostError::Unavailable(_) => STATUS_UNAVAILABLE,
        HostError::Cancelled => STATUS_CANCELLED,
        HostError::Conflict(_) => STATUS_ABORTED,
        HostError::StaleClaim(_) => STATUS_FAILED_PRECONDITION,
        HostError::Storage(_) | HostError::Internal(_) => STATUS_INTERNAL,
    }
}

fn spec_from_wire(wire: BusSpecWire) -> Result<Spec, Error> {
    let hex_sha = wire.schema_sha256.as_deref().ok_or(Error::Invalid)?;
    let mut schema_sha256 = [0u8; 32];
    hex::decode_to_slice(hex_sha, &mut schema_sha256).map_err(|_| Error::Invalid)?;
    let spec = Spec {
        namespace: wire.namespace,
        operation: wire.operation,
        major: wire.major,
        revision: wire.revision,
        schema_sha256,
    };
    spec.validate()?;
    Ok(spec)
}

#[derive(Deserialize)]
struct ApiMountRequest {
    method: String,
    path: String,
    #[serde(default, deserialize_with = "deserialize_tri_session")]
    session: Option<Option<String>>,
    #[serde(default)]
    query: BTreeMap<String, String>,
    #[serde(default)]
    body: Value,
}

#[derive(Deserialize)]
struct HookMountRequest {
    #[serde(default, deserialize_with = "deserialize_tri_session")]
    session: Option<Option<String>>,
    #[serde(default)]
    input: Value,
}

fn deserialize_tri_session<'de, D>(de: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(de)?))
}

fn parse_http_method(raw: &str) -> Result<ApiMethod, JsonRpcError> {
    match raw.to_ascii_uppercase().as_str() {
        "GET" => Ok(ApiMethod::Get),
        "POST" => Ok(ApiMethod::Post),
        "PUT" => Ok(ApiMethod::Put),
        "PATCH" => Ok(ApiMethod::Patch),
        "DELETE" => Ok(ApiMethod::Delete),
        _ => Err(rpc_error(
            STATUS_INVALID_ARGUMENT,
            format!("unsupported HTTP method `{raw}`"),
        )),
    }
}

struct ApiLayer {
    provider: String,
    instance: u64,
    cursor: usize,
    below: Option<(SessionId, SourceApis)>,
}

/// Scope both `ProcessBusFrame` and (when `native-v3` is enabled) native `BusFrame`
/// around an adapter call (`api/request` or `hook/*`) so both JS and Native callees
/// inherit the exact call chain, stack layer, session, and deadline.
async fn scope_both_frames<F: Future>(
    process_frame: ProcessBusFrame,
    #[cfg(all(unix, feature = "native-v3"))] native_layer: Option<(String, String, u32)>,
    fut: F,
) -> F::Output {
    #[cfg(all(unix, feature = "native-v3"))]
    {
        let native_frame = crate::tool_loader::BusFrame {
            call_chain: process_frame.call_chain.clone(),
            api_layer: native_layer.map(|(provider, point, cursor)| {
                (
                    provider,
                    crate::tool_loader::BusLayer {
                        point,
                        cursor,
                        exact: None,
                    },
                )
            }),
            session: process_frame.session,
            deadline_mono_ns: process_frame.deadline_mono_ns,
        };
        process_frame.scope(native_frame.scope(fut)).await
    }
    #[cfg(not(all(unix, feature = "native-v3")))]
    {
        process_frame.scope(fut).await
    }
}

fn discover_stack(
    stack: &ResolvedExclusiveStack,
    point: &MountPoint,
    preferred: Option<&str>,
) -> Result<Option<BusDiscoverResult>, JsonRpcError> {
    if stack.status == MountStatus::Conflict {
        return Err(bus_error_to_rpc(Error::Conflict));
    }
    let (selected, providers) = match preferred {
        Some(id) => (
            0,
            stack.by_provider(id).map(|(_, n)| n).into_iter().collect(),
        ),
        None => {
            let first = stack.candidates().next();
            let providers: Vec<_> = stack.stack.iter().collect();
            (first.map_or(0, |(cursor, _)| cursor), providers)
        }
    };
    let matches: Vec<BusMatchWire> = providers
        .iter()
        .map(|n| BusMatchWire {
            provider: n.provider_id.clone(),
            mount_point: Some(point.clone()),
            spec: None,
        })
        .collect();
    Ok((!matches.is_empty()).then(|| BusDiscoverResult {
        matches,
        selected_index: u32::try_from(selected).ok(),
    }))
}

/// Outbound `BusReverseHandler` attached to every JS `mode: process` bundle.
pub(crate) struct ProcessBusReverseHandler {
    host: Arc<AppHostRuntime>,
    provider_id: String,
    bus_instance: u64,
}

impl ProcessBusReverseHandler {
    pub(crate) fn new(host: Arc<AppHostRuntime>, provider_id: String, bus_instance: u64) -> Self {
        Self {
            host,
            provider_id,
            bus_instance,
        }
    }

    fn check_scope(scope: Option<&BusCallScope>) -> Result<(), JsonRpcError> {
        let Some(scope) = scope else {
            return Ok(());
        };
        if scope.deadline_mono_ns != 0 && monotonic_ns() >= scope.deadline_mono_ns {
            return Err(rpc_error(
                STATUS_DEADLINE_EXCEEDED,
                "bus call deadline exceeded",
            ));
        }
        if scope.cancel.is_cancelled() {
            return Err(rpc_error(STATUS_CANCELLED, "bus call cancelled"));
        }
        Ok(())
    }

    fn resolve_session(
        scope: Option<&BusCallScope>,
        requested: Option<SessionId>,
    ) -> Result<Option<SessionId>, JsonRpcError> {
        match scope.and_then(|s| s.session) {
            Some(bound) => {
                if requested.is_some_and(|other| other != bound) {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        "cannot invoke bus in a different session than the scoped token",
                    ));
                }
                Ok(Some(bound))
            }
            None => {
                if requested.is_some() {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        "session-bound bus call requires a session-scoped host_capability token",
                    ));
                }
                Ok(None)
            }
        }
    }

    fn call_context(&self, scope: Option<&BusCallScope>, session: SessionId) -> bus::CallContext {
        let cancel = scope.map(|s| s.cancel.child_token()).unwrap_or_default();
        let deadline_mono_ns = scope.map_or(0, |s| s.deadline_mono_ns);
        let mut call = bus::CallContext::new(
            session,
            self.provider_id.clone(),
            self.bus_instance,
            deadline_mono_ns,
            cancel,
        );
        if let Some(s) = scope {
            call.call_chain = s.call_chain.clone();
        }
        call
    }

    async fn bounded<T>(
        scope: Option<&BusCallScope>,
        client: &PluginClient,
        work: impl Future<Output = T>,
    ) -> Result<T, JsonRpcError> {
        let cancel = scope.map(|s| s.cancel.clone()).unwrap_or_default();
        let closed = client.closed_token();
        let remaining = scope.and_then(BusCallScope::remaining);
        let fut = async {
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(rpc_error(STATUS_CANCELLED, "bus call cancelled")),
                () = closed.cancelled() => Err(rpc_error(STATUS_UNAVAILABLE, "plugin connection closed")),
                res = work => Ok(res),
            }
        };
        match remaining {
            Some(Duration::ZERO) => Err(rpc_error(
                STATUS_DEADLINE_EXCEEDED,
                "bus call deadline exceeded",
            )),
            Some(budget) => tokio::time::timeout(budget, fut).await.unwrap_or_else(|_| {
                Err(rpc_error(
                    STATUS_DEADLINE_EXCEEDED,
                    "bus call deadline exceeded",
                ))
            }),
            None => fut.await,
        }
    }

    async fn handle_discover(
        &self,
        params: Value,
        scope: Option<BusCallScope>,
    ) -> Result<Value, JsonRpcError> {
        Self::check_scope(scope.as_ref())?;
        let req: BusDiscoverParams = serde_json::from_value(params).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid bus/discover params: {e}"),
            )
        })?;
        let session = Self::resolve_session(scope.as_ref(), req.session)?;
        let engine = self
            .host
            .engine()
            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;

        let result = if let Some(point) = req.mount_point.as_ref()
            && req.accept.is_empty()
        {
            let point_str = point.canonical();
            let preferred = req.preferred_provider.as_deref();
            let binding = match session {
                Some(s) => Some(
                    engine
                        .acquire_session_catalog(s)
                        .await
                        .map_err(|_| bus_error_to_rpc(Error::Unavailable))?,
                ),
                None => None,
            };
            let global_table = binding
                .is_none()
                .then(|| engine.runtime_registry().mount_table());
            let mount_table = binding
                .as_ref()
                .map(|b| b.mount_table())
                .or(global_table.as_deref())
                .ok_or_else(|| bus_error_to_rpc(Error::Unavailable))?;

            match point {
                MountPoint::System {
                    kind: SystemMountKind::Hook,
                    target,
                } => {
                    let present = self.host.has_hook(session, target).await.unwrap_or(false)
                        || engine.runtime_registry().declares_native_hook(target);
                    if !present {
                        return Err(bus_error_to_rpc(Error::Missing));
                    }
                    let provider = target
                        .split_once(':')
                        .map_or_else(|| "hya/hooks".to_owned(), |(owner, _)| owner.to_owned());
                    if preferred.is_some_and(|p| p != provider) {
                        return Err(bus_error_to_rpc(Error::Missing));
                    }
                    BusDiscoverResult {
                        matches: vec![BusMatchWire {
                            provider,
                            mount_point: Some(point.clone()),
                            spec: None,
                        }],
                        selected_index: Some(0),
                    }
                }
                MountPoint::System {
                    kind: SystemMountKind::Api,
                    target,
                } => {
                    if let Some(stack) = mount_table.exclusive(&point_str)
                        && let Some(found) = discover_stack(stack, point, preferred)?
                    {
                        found
                    } else {
                        let published = match &binding {
                            Some(b) => b.published_bundle_apis(),
                            None => engine.runtime_registry().published_bundle_apis(),
                        };
                        let found: Vec<String> = published
                            .into_iter()
                            .map(|p| p.bundle)
                            .filter(|b| {
                                let svc = b.split_once('/').map_or(b.as_str(), |(_, n)| n);
                                (svc == target || b == target) && preferred.is_none_or(|p| p == b)
                            })
                            .collect();
                        if found.is_empty() {
                            return Err(bus_error_to_rpc(Error::Missing));
                        }
                        BusDiscoverResult {
                            selected_index: (found.len() == 1).then_some(0),
                            matches: found
                                .into_iter()
                                .map(|provider| BusMatchWire {
                                    provider,
                                    mount_point: Some(point.clone()),
                                    spec: None,
                                })
                                .collect(),
                        }
                    }
                }
                _ => {
                    if session.is_none() {
                        return Err(rpc_error(
                            STATUS_PERMISSION_DENIED,
                            "discovering non-API/hook mount points requires a session-scoped token",
                        ));
                    }
                    match mount_table.get(&point_str) {
                        Some(ResolvedMount::Exclusive(stack)) => {
                            discover_stack(stack, point, preferred)?
                                .ok_or_else(|| bus_error_to_rpc(Error::Missing))?
                        }
                        Some(ResolvedMount::Pipeline(pipe)) => {
                            let matches: Vec<_> = pipe
                                .chain
                                .iter()
                                .filter(|n| preferred.is_none_or(|p| p == n.provider_id))
                                .map(|n| BusMatchWire {
                                    provider: n.provider_id.clone(),
                                    mount_point: Some(point.clone()),
                                    spec: None,
                                })
                                .collect();
                            if matches.is_empty() {
                                return Err(bus_error_to_rpc(Error::Missing));
                            }
                            BusDiscoverResult {
                                matches,
                                selected_index: Some(0),
                            }
                        }
                        Some(ResolvedMount::FanOut(fan)) => {
                            let matches: Vec<_> = fan
                                .providers
                                .iter()
                                .filter(|n| preferred.is_none_or(|p| p == n.provider_id))
                                .map(|n| BusMatchWire {
                                    provider: n.provider_id.clone(),
                                    mount_point: Some(point.clone()),
                                    spec: None,
                                })
                                .collect();
                            if matches.is_empty() {
                                return Err(bus_error_to_rpc(Error::Missing));
                            }
                            BusDiscoverResult {
                                matches,
                                selected_index: Some(0),
                            }
                        }
                        None => return Err(bus_error_to_rpc(Error::Missing)),
                    }
                }
            }
        } else {
            let session = session.ok_or_else(|| {
                rpc_error(
                    STATUS_PERMISSION_DENIED,
                    "contract discovery requires a session-scoped host_capability token",
                )
            })?;
            if req.accept.len() > bus::MAX_ACCEPT {
                return Err(bus_error_to_rpc(Error::Limit));
            }
            let accept = req
                .accept
                .into_iter()
                .map(spec_from_wire)
                .collect::<Result<Vec<_>, _>>()
                .map_err(bus_error_to_rpc)?;
            let d = engine
                .discover_bus(
                    session,
                    &self.provider_id,
                    self.bus_instance,
                    &accept,
                    req.preferred_provider.as_deref(),
                )
                .await
                .map_err(bus_error_to_rpc)?;
            BusDiscoverResult {
                matches: d
                    .matches
                    .into_iter()
                    .map(|row| BusMatchWire {
                        provider: row.provider,
                        mount_point: MountPoint::parse(&format!(
                            "{}/{}",
                            row.spec.namespace, row.spec.operation
                        ))
                        .ok(),
                        spec: Some(spec_to_wire(row.spec)),
                    })
                    .collect(),
                selected_index: d.selected_index.and_then(|i| u32::try_from(i).ok()),
            }
        };

        serde_json::to_value(result)
            .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode discover result: {e}")))
    }

    fn finish_invoke_result(
        provider: String,
        mount_point: Option<MountPoint>,
        spec: Option<Spec>,
        reply: Reply,
    ) -> Result<Value, JsonRpcError> {
        if !reply.events.is_empty() {
            return Err(rpc_error(
                STATUS_FAILED_PRECONDITION,
                "this caller cannot receive prepared events",
            ));
        }
        let (payload, payload_base64) = encode_payload(&reply.payload);
        serde_json::to_value(BusInvokeResult {
            served_by: BusMatchWire {
                provider,
                mount_point,
                spec: spec.map(spec_to_wire),
            },
            payload,
            payload_base64,
        })
        .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode invoke result: {e}")))
    }

    async fn invoke_point(
        &self,
        scope: Option<&BusCallScope>,
        client: &PluginClient,
        session: SessionId,
        point: &MountPoint,
        preferred: Option<&str>,
        payload: Vec<u8>,
    ) -> Result<Value, JsonRpcError> {
        let point_str = point.canonical();
        let engine = self
            .host
            .engine()
            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
        let call = self.call_context(scope, session);
        let cancel = call.cancel.clone();
        let work = engine.invoke_bus_point(call, &point_str, preferred, payload);
        let res = Self::bounded(scope, client, work).await;
        if res.is_err() {
            cancel.cancel();
        }
        let reply = res?.map_err(bus_error_to_rpc)?;
        Self::check_scope(scope)?;
        match reply {
            LayerReply::Served {
                provider,
                spec,
                reply,
            } => Self::finish_invoke_result(provider, Some(point.clone()), spec, reply),
            LayerReply::Unhandled { provider, .. } => Err(rpc_error(
                STATUS_UNIMPLEMENTED,
                format!("mount `{point_str}` provider `{provider}` has no handler for bus calls"),
            )),
        }
    }

    async fn call_api(
        &self,
        scope: Option<&BusCallScope>,
        client: &PluginClient,
        bound_session: Option<SessionId>,
        point: &MountPoint,
        layer: ApiLayer,
        payload: Vec<u8>,
    ) -> Result<Value, JsonRpcError> {
        let point_str = point.canonical();
        let ApiLayer {
            provider,
            instance,
            cursor,
            below,
        } = layer;
        let chain = scope
            .map(|s| s.call_chain.clone())
            .unwrap_or_default()
            .enter_hop(instance, &point_str)
            .map_err(|e| bus_error_to_rpc(e.into()))?;
        let deadline_mono_ns = scope.map_or(0, |s| s.deadline_mono_ns);
        let process_frame = ProcessBusFrame {
            call_chain: chain,
            api_layer: Some((
                provider.clone(),
                BusCallLayer::Mount {
                    point: point_str.clone(),
                    cursor: cursor as u32,
                    exact: None,
                },
            )),
            session: below.as_ref().map(|(s, _)| *s),
            deadline_mono_ns,
        };
        let req_json: ApiMountRequest = serde_json::from_slice(&payload).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid hya.api request JSON: {e}"),
            )
        })?;
        let method = parse_http_method(&req_json.method)?;
        let session = match req_json.session {
            Some(Some(raw)) if !raw.is_empty() => {
                let named = raw
                    .parse::<SessionId>()
                    .map_err(|_| bus_error_to_rpc(Error::Invalid))?;
                if bound_session != Some(named) {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        "cannot invoke hya.api in a different session than the scoped token",
                    ));
                }
                Some(named)
            }
            Some(None) | Some(Some(_)) => None,
            None => match bound_session {
                None => None,
                Some(own) => {
                    let target_apis = match &below {
                        Some((_, apis)) => Some(apis.clone()),
                        None => {
                            let engine = self
                                .host
                                .engine()
                                .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
                            let binding = engine
                                .acquire_session_catalog(own)
                                .await
                                .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
                            binding.bundle_apis(&provider)
                        }
                    };
                    let probe = BundleApiCall {
                        bundle: provider.clone(),
                        method,
                        session: None,
                        path: req_json.path.clone(),
                        query: req_json.query.clone(),
                        body: Value::Null,
                    };
                    let global_only = target_apis.as_ref().is_some_and(|apis| {
                        !apis.serves(&probe, ApiScope::Session)
                            && apis.serves(&probe, ApiScope::Global)
                    });
                    if global_only { None } else { Some(own) }
                }
            },
        };
        if let (Some((own, _)), Some(named)) = (&below, session)
            && *own != named
        {
            return Err(rpc_error(
                STATUS_PERMISSION_DENIED,
                "a layer delegates only in its own session",
            ));
        }
        let inv = BundleApiInvocation {
            bundle: provider.clone(),
            method,
            session,
            path: req_json.path,
            query: req_json.query,
            body: req_json.body,
        };
        let work = scope_both_frames(
            process_frame,
            #[cfg(all(unix, feature = "native-v3"))]
            Some((provider.clone(), point_str, cursor as u32)),
            self.host.invoke_selected_api(inv, below),
        );
        let (res, offered) = Self::bounded(scope, client, work)
            .await?
            .map_err(|e| rpc_error(host_error_status(&e), e.to_string()))?;
        let events = if (200..300).contains(&res.status) {
            offered
        } else {
            Vec::new()
        };
        if !events.is_empty() {
            return Err(rpc_error(
                STATUS_FAILED_PRECONDITION,
                "this caller cannot receive prepared events",
            ));
        }
        serde_json::to_value(BusInvokeResult {
            served_by: BusMatchWire {
                provider,
                mount_point: Some(point.clone()),
                spec: None,
            },
            payload: Some(json!({
                "status": res.status,
                "body": res.body,
            })),
            payload_base64: None,
        })
        .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode api invoke result: {e}")))
    }

    async fn invoke_api_mount(
        &self,
        scope: Option<&BusCallScope>,
        client: &PluginClient,
        session: Option<SessionId>,
        point: &MountPoint,
        preferred: Option<&str>,
        payload: Vec<u8>,
    ) -> Result<Value, JsonRpcError> {
        let point_str = point.canonical();
        let engine = self
            .host
            .engine()
            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
        let binding = match session {
            Some(s) => Some(
                engine
                    .acquire_session_catalog(s)
                    .await
                    .map_err(|_| bus_error_to_rpc(Error::Unavailable))?,
            ),
            None => None,
        };
        let global_table = binding
            .is_none()
            .then(|| engine.runtime_registry().mount_table());
        let mount_table = binding
            .as_ref()
            .map(|b| b.mount_table())
            .or(global_table.as_deref())
            .ok_or_else(|| bus_error_to_rpc(Error::Unavailable))?;

        let layer = if let Some(stack) = mount_table.exclusive(&point_str) {
            if stack.status == MountStatus::Conflict {
                return Err(bus_error_to_rpc(Error::Conflict));
            }
            let (cursor, node) = match preferred {
                Some(provider) => stack.by_provider(provider),
                None => stack.active().map(|node| (0, node)),
            }
            .ok_or_else(|| bus_error_to_rpc(Error::Missing))?;
            ApiLayer {
                provider: node.provider_id.clone(),
                instance: node.instance_id,
                cursor,
                below: None,
            }
        } else {
            let service = point_str.trim_start_matches("hya.api/");
            let published = match &binding {
                Some(b) => b.published_bundle_apis(),
                None => engine.runtime_registry().published_bundle_apis(),
            };
            let provider = published
                .into_iter()
                .map(|p| p.bundle)
                .find(|b| {
                    let svc = b.split_once('/').map_or(b.as_str(), |(_, n)| n);
                    (svc == service || b == service) && preferred.is_none_or(|p| p == b)
                })
                .ok_or_else(|| bus_error_to_rpc(Error::Missing))?;
            ApiLayer {
                instance: binding.as_ref().map_or(0, |b| b.bus_instance(&provider)),
                provider,
                cursor: 0,
                below: None,
            }
        };

        match (&binding, session) {
            (Some(b), Some(s)) if b.mount_handler(&layer.provider, &point_str).is_some() => {
                let fallback_js_api = is_process_bus_instance(layer.instance)
                    && b.bundle_apis(&layer.provider).is_some();
                match self
                    .invoke_point(
                        scope,
                        client,
                        s,
                        point,
                        Some(layer.provider.as_str()),
                        payload.clone(),
                    )
                    .await
                {
                    Ok(v) => Ok(v),
                    Err(e) if fallback_js_api && e.code == codes::METHOD_NOT_FOUND => {
                        self.call_api(scope, client, session, point, layer, payload)
                            .await
                    }
                    Err(e) => Err(e),
                }
            }
            (None, None)
                if engine
                    .runtime_registry()
                    .handles_mount(&layer.provider, &point_str)
                    && !(is_process_bus_instance(layer.instance)
                        && engine
                            .runtime_registry()
                            .published_bundle_apis()
                            .iter()
                            .any(|p| p.bundle == layer.provider)) =>
            {
                Err(rpc_error(
                    STATUS_FAILED_PRECONDITION,
                    format!(
                        "mount `{point_str}` provider `{}` needs a session",
                        layer.provider
                    ),
                ))
            }
            _ => {
                self.call_api(scope, client, session, point, layer, payload)
                    .await
            }
        }
    }

    async fn invoke_hook_mount(
        &self,
        scope: Option<&BusCallScope>,
        client: &PluginClient,
        session: Option<SessionId>,
        point: &MountPoint,
        hook_point: &str,
        payload: Vec<u8>,
    ) -> Result<Value, JsonRpcError> {
        let point_str = point.canonical();
        let req_json: HookMountRequest = if payload.is_empty() {
            HookMountRequest {
                session: None,
                input: Value::Null,
            }
        } else {
            serde_json::from_slice(&payload).map_err(|e| {
                rpc_error(
                    STATUS_INVALID_ARGUMENT,
                    format!("invalid hya.hook request JSON: {e}"),
                )
            })?
        };
        let target_session = match req_json.session {
            None => session,
            Some(None) => None,
            Some(Some(raw)) => {
                let named = raw
                    .parse::<SessionId>()
                    .map_err(|_| bus_error_to_rpc(Error::Invalid))?;
                if session != Some(named) {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        "cannot invoke hya.hook in a different session than the scoped token",
                    ));
                }
                Some(named)
            }
        };
        let chain = scope
            .map(|s| s.call_chain.clone())
            .unwrap_or_default()
            .enter_hop(0, &point_str)
            .map_err(|e| bus_error_to_rpc(e.into()))?;
        let deadline_mono_ns = scope.map_or(0, |s| s.deadline_mono_ns);
        let process_frame = ProcessBusFrame {
            call_chain: chain,
            api_layer: None,
            session: target_session,
            deadline_mono_ns,
        };
        let work = scope_both_frames(
            process_frame,
            #[cfg(all(unix, feature = "native-v3"))]
            None,
            self.host
                .invoke_hook(target_session, hook_point, req_json.input),
        );
        let out = Self::bounded(scope, client, work)
            .await?
            .map_err(|e| rpc_error(STATUS_NOT_FOUND, e.to_string()))?;
        let provider = hook_point
            .split_once(':')
            .map_or_else(|| "hya/hooks".to_owned(), |(owner, _)| owner.to_owned());
        serde_json::to_value(BusInvokeResult {
            served_by: BusMatchWire {
                provider,
                mount_point: Some(point.clone()),
                spec: None,
            },
            payload: Some(json!({ "output": out })),
            payload_base64: None,
        })
        .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode hook invoke result: {e}")))
    }

    async fn handle_invoke(
        &self,
        params: Value,
        scope: Option<BusCallScope>,
        client: &PluginClient,
    ) -> Result<Value, JsonRpcError> {
        Self::check_scope(scope.as_ref())?;
        let req: BusInvokeParams = serde_json::from_value(params).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid bus/invoke params: {e}"),
            )
        })?;
        let session = Self::resolve_session(scope.as_ref(), req.session)?;
        let payload = decode_payload(&req.payload, req.payload_base64.as_deref())?;
        let preferred = req.preferred_provider.as_deref();

        if req.exact.is_none()
            && let Some(point) = req.mount_point.as_ref()
        {
            return match point {
                MountPoint::System {
                    kind: SystemMountKind::Api,
                    ..
                } => {
                    self.invoke_api_mount(
                        scope.as_ref(),
                        client,
                        session,
                        point,
                        preferred,
                        payload,
                    )
                    .await
                }
                MountPoint::System {
                    kind: SystemMountKind::Hook,
                    target,
                } => {
                    self.invoke_hook_mount(scope.as_ref(), client, session, point, target, payload)
                        .await
                }
                _ => {
                    let s = session.ok_or_else(|| {
                        rpc_error(
                            STATUS_PERMISSION_DENIED,
                            "invoking non-API/hook mounts requires a session-scoped host_capability token",
                        )
                    })?;
                    self.invoke_point(scope.as_ref(), client, s, point, preferred, payload)
                        .await
                }
            };
        }

        let session = session.ok_or_else(|| {
            rpc_error(
                STATUS_PERMISSION_DENIED,
                "exact contract invocation requires a session-scoped host_capability token",
            )
        })?;
        let exact = spec_from_wire(req.exact.ok_or_else(|| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                "missing exact contract or mount_point",
            )
        })?)
        .map_err(bus_error_to_rpc)?;
        let expected_point = format!("{}/{}", exact.namespace, exact.operation);
        if req
            .mount_point
            .as_ref()
            .is_some_and(|p| p.canonical() != expected_point)
        {
            return Err(rpc_error(
                STATUS_INVALID_ARGUMENT,
                "mount point does not name the requested contract",
            ));
        }
        let engine = self
            .host
            .engine()
            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
        let call = self.call_context(scope.as_ref(), session);
        let cancel = call.cancel.clone();
        let invocation = engine.invoke_bus(call, &exact, preferred, payload);
        let res = Self::bounded(scope.as_ref(), client, invocation).await;
        if res.is_err() {
            cancel.cancel();
        }
        let (who, reply) = res?.map_err(bus_error_to_rpc)?;
        Self::check_scope(scope.as_ref())?;
        Self::finish_invoke_result(
            who.provider,
            MountPoint::parse(&expected_point).ok(),
            Some(who.spec),
            reply,
        )
    }

    async fn handle_invoke_next(
        &self,
        params: Value,
        scope: Option<BusCallScope>,
        client: &PluginClient,
    ) -> Result<Value, JsonRpcError> {
        Self::check_scope(scope.as_ref())?;
        let req: BusInvokeNextParams = serde_json::from_value(params).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid bus/invoke_next params: {e}"),
            )
        })?;
        let session = Self::resolve_session(scope.as_ref(), req.session)?.ok_or_else(|| {
            rpc_error(
                STATUS_PERMISSION_DENIED,
                "bus/invoke_next requires a session-scoped host_capability token",
            )
        })?;
        let scope = scope.ok_or_else(|| {
            rpc_error(
                STATUS_PERMISSION_DENIED,
                "bus/invoke_next requires a scoped host_capability token",
            )
        })?;
        let layer = scope.layer.as_ref().ok_or_else(|| {
            rpc_error(
                STATUS_FAILED_PRECONDITION,
                "the caller is not serving a mount point",
            )
        })?;
        let payload = decode_payload(&req.payload, req.payload_base64.as_deref())?;

        match layer {
            BusCallLayer::Tool { nested } => {
                let point = nested.mount_point().ok_or_else(|| {
                    rpc_error(
                        STATUS_FAILED_PRECONDITION,
                        "the caller is not serving a mounted tool",
                    )
                })?;
                if let Some(other) = req
                    .mount_point
                    .as_ref()
                    .map(MountPoint::canonical)
                    .filter(|requested| *requested != point)
                {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        format!("cannot delegate on `{other}` while serving `{point}`"),
                    ));
                }
                let input: Value = serde_json::from_slice(&payload).map_err(|e| {
                    rpc_error(STATUS_INVALID_ARGUMENT, format!("invalid tool input: {e}"))
                })?;
                let next = Self::bounded(
                    Some(&scope),
                    client,
                    nested.call_next(&self.provider_id, self.bus_instance, input),
                )
                .await?
                .map_err(|e| {
                    let code = match &e {
                        NextToolError::NotMounted => STATUS_FAILED_PRECONDITION,
                        NextToolError::Bottom { .. } => STATUS_NOT_FOUND,
                        NextToolError::Unhandled { .. } => STATUS_UNIMPLEMENTED,
                        NextToolError::AboveCeiling { .. } => STATUS_PERMISSION_DENIED,
                        NextToolError::Tool(err) => failure_status(&err.failure()),
                    };
                    rpc_error(code, e.to_string())
                })?;
                serde_json::to_value(BusInvokeResult {
                    served_by: BusMatchWire {
                        provider: next.provider,
                        mount_point: MountPoint::parse(&point).ok(),
                        spec: None,
                    },
                    payload: Some(next.output),
                    payload_base64: None,
                })
                .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode next tool result: {e}")))
            }
            BusCallLayer::Mount {
                point,
                cursor,
                exact,
            } => {
                if let Some(other) = req
                    .mount_point
                    .as_ref()
                    .map(MountPoint::canonical)
                    .filter(|requested| requested != point)
                {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        format!("cannot delegate on `{other}` while serving `{point}`"),
                    ));
                }
                let exact_spec = exact
                    .clone()
                    .map(spec_from_wire)
                    .transpose()
                    .map_err(bus_error_to_rpc)?;
                let engine = self
                    .host
                    .engine()
                    .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
                let mut call = self.call_context(Some(&scope), session);
                call.stack_cursor = *cursor as usize;
                let cancel = call.cancel.clone();
                let work =
                    engine.invoke_bus_next(call, point, exact_spec.as_ref(), payload.clone());
                let res = Self::bounded(Some(&scope), client, work).await;
                if res.is_err() {
                    cancel.cancel();
                }
                let parsed_point =
                    MountPoint::parse(point).map_err(|_| bus_error_to_rpc(Error::Invalid))?;
                match res? {
                    Ok(LayerReply::Served {
                        provider,
                        spec,
                        reply,
                    }) => Self::finish_invoke_result(provider, Some(parsed_point), spec, reply),
                    Ok(LayerReply::Unhandled {
                        provider,
                        instance,
                        cursor,
                        apis: Some(apis),
                        payload,
                    }) => {
                        let api_layer = ApiLayer {
                            provider,
                            instance,
                            cursor,
                            below: Some((session, apis)),
                        };
                        self.call_api(
                            Some(&scope),
                            client,
                            Some(session),
                            &parsed_point,
                            api_layer,
                            payload,
                        )
                        .await
                    }
                    Ok(LayerReply::Unhandled { provider, .. }) => Err(rpc_error(
                        STATUS_UNIMPLEMENTED,
                        format!(
                            "mount `{point}` provider `{provider}` has no handler for bus calls"
                        ),
                    )),
                    Err(Error::Unsupported) if point.starts_with("hya.api/") => {
                        // A JS `hya.api/*` lower layer with `apis` and no `bus/invoke`
                        // handler returns `-32601` (`Unsupported`); fall back to `api/request`.
                        let binding = engine
                            .acquire_session_catalog(session)
                            .await
                            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
                        let (next_cursor, node) = binding
                            .resolve_mount_next(
                                &self.provider_id,
                                self.bus_instance,
                                point,
                                *cursor as usize,
                            )
                            .map_err(bus_error_to_rpc)?;
                        if !is_process_bus_instance(node.instance_id) {
                            return Err(bus_error_to_rpc(Error::Unsupported));
                        }
                        let Some(apis) = binding.bundle_apis(&node.provider_id) else {
                            return Err(bus_error_to_rpc(Error::Unsupported));
                        };
                        let api_layer = ApiLayer {
                            provider: node.provider_id.clone(),
                            instance: node.instance_id,
                            cursor: next_cursor,
                            below: Some((session, apis)),
                        };
                        self.call_api(
                            Some(&scope),
                            client,
                            Some(session),
                            &parsed_point,
                            api_layer,
                            payload,
                        )
                        .await
                    }
                    Err(err) => Err(bus_error_to_rpc(err)),
                }
            }
        }
    }

    async fn handle_stream_open(
        &self,
        params: Value,
        scope: Option<BusCallScope>,
        client: &PluginClient,
    ) -> Result<Value, JsonRpcError> {
        Self::check_scope(scope.as_ref())?;
        let req: BusStreamOpenParams = serde_json::from_value(params).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid bus/stream_open params: {e}"),
            )
        })?;
        let session = Self::resolve_session(scope.as_ref(), req.session)?.ok_or_else(|| {
            rpc_error(
                STATUS_PERMISSION_DENIED,
                "bus/stream_open requires a session-scoped host_capability token",
            )
        })?;
        let stream_id = req
            .stream_id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("bus-stream:{}", next_stream_id()));
        if client.has_bus_stream(&stream_id) {
            return Err(rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("duplicate bus stream_id `{stream_id}`"),
            ));
        }
        let exact = req
            .exact
            .map(spec_from_wire)
            .transpose()
            .map_err(bus_error_to_rpc)?;
        let point_str = req.mount_point.as_ref().map(MountPoint::canonical);
        let target = match (&exact, point_str.as_deref()) {
            (Some(exact), Some(point))
                if point != format!("{}/{}", exact.namespace, exact.operation) =>
            {
                return Err(rpc_error(
                    STATUS_INVALID_ARGUMENT,
                    "mount point does not name the requested contract",
                ));
            }
            (Some(exact), _) => StreamTarget::Contract(exact),
            (None, Some(point)) => StreamTarget::Point(point),
            (None, None) => {
                return Err(rpc_error(
                    STATUS_INVALID_ARGUMENT,
                    "bus/stream_open requires mount_point or exact contract",
                ));
            }
        };
        let metadata = if req.metadata.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&req.metadata).map_err(|e| {
                rpc_error(
                    STATUS_INVALID_ARGUMENT,
                    format!("invalid stream metadata JSON: {e}"),
                )
            })?
        };
        let limits = process_stream_limits(req.initial_byte_credit, req.initial_credit);
        let numeric_id = next_stream_id();
        let request = StreamRequest {
            stream_id: numeric_id,
            limits,
            metadata,
        };
        let engine = self
            .host
            .engine()
            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
        let call = self.call_context(scope.as_ref(), session);
        let cancel = call.cancel.clone();
        let open = engine.open_bus_stream(call, target, req.preferred_provider.as_deref(), request);
        let res = Self::bounded(scope.as_ref(), client, open).await;
        if res.is_err() {
            cancel.cancel();
        }
        let opened = res?.map_err(bus_error_to_rpc)?;
        Self::check_scope(scope.as_ref())?;
        let provider = opened
            .peer
            .downcast::<bus_bridge::Provider>()
            .map_err(|_| bus_error_to_rpc(Error::BadReply))?;

        let host_frame_window = process_frame_credit(&limits);
        let host_byte_window = process_byte_credit(&limits);
        let record_bytes = process_record_bytes(&limits);
        let (peer_frame_credit, peer_byte_credit) = clamp_peer_stream_credits(
            req.initial_credit,
            req.initial_byte_credit,
            host_byte_window,
        );
        let caller_stream = client
            .accept_incoming_bus_stream(
                stream_id.clone(),
                host_frame_window,
                Some(host_byte_window),
                peer_frame_credit,
                peer_byte_credit,
                record_bytes,
            )
            .map_err(|e| match e {
                PluginError::Json(msg) => rpc_error(STATUS_INVALID_ARGUMENT, msg),
                other => rpc_error(STATUS_UNAVAILABLE, other.to_string()),
            })?;

        let call_lifetime = scope.as_ref().map(|s| s.cancel.clone()).unwrap_or_default();
        let caller_closed = client.closed_token();
        let provider_retired = provider.retired();
        let mut work = opened.work;
        let work_cancelled = work.cancellation().clone();
        let ended_for_release = call_lifetime.clone();
        let revoked = async move {
            let release = async {
                ended_for_release.cancelled().await;
                work.release();
                std::future::pending::<()>().await
            };
            tokio::select! {
                () = caller_closed.cancelled() => "the caller disconnected",
                () = provider_retired.cancelled() => "the provider retired",
                () = work_cancelled.cancelled() => "the session's work was cancelled",
                () = release => unreachable!("it never resolves"),
            }
        };
        tokio::spawn(bus_bridge::run_process_caller(
            numeric_id,
            caller_stream,
            *provider,
            call_lifetime,
            revoked,
        ));

        let served_point = req.mount_point.or_else(|| {
            opened
                .spec
                .as_ref()
                .and_then(|s| MountPoint::parse(&format!("{}/{}", s.namespace, s.operation)).ok())
        });
        serde_json::to_value(BusStreamOpenResult {
            stream_id,
            served_by: Some(BusMatchWire {
                provider: opened.provider,
                mount_point: served_point,
                spec: opened.spec.map(spec_to_wire),
            }),
            initial_credit: host_frame_window,
            initial_byte_credit: Some(host_byte_window),
        })
        .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode stream_open result: {e}")))
    }
}

#[async_trait]
impl BusReverseHandler for ProcessBusReverseHandler {
    async fn handle_bus(
        &self,
        method: &str,
        params: Value,
        scope: Option<BusCallScope>,
        client: &PluginClient,
    ) -> Result<Value, JsonRpcError> {
        let host = Arc::clone(&self.host);
        host.on_host(async move {
            match method {
                METHOD_BUS_DISCOVER => self.handle_discover(params, scope).await,
                METHOD_BUS_INVOKE => self.handle_invoke(params, scope, client).await,
                METHOD_BUS_INVOKE_NEXT => self.handle_invoke_next(params, scope, client).await,
                METHOD_BUS_STREAM_OPEN => self.handle_stream_open(params, scope, client).await,
                _ => Err(rpc_error(
                    STATUS_UNIMPLEMENTED,
                    format!("unsupported bus method `{method}`"),
                )),
            }
        })
        .await
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invoke_api_mount_skips_skill_discovery() {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::AtomicUsize;

        use crate::engine::{
            AgentCatalog, CategoryRegistry, CreateSession, EventBus, RuntimeRegistry, SessionEngine,
        };
        use crate::permission::{PermissionPlane, PermissionPolicy};
        use crate::provider_test_support::FakeProvider;
        use crate::tool::{SkillDiscovery, ToolRegistry};
        use hya_domain::domain::{AgentName, ModelRef, OwnerRunId, SessionKind};
        use hya_store::store::SessionStore;

        static SCANS: AtomicUsize = AtomicUsize::new(0);
        fn count_skills(_dir: Option<&Path>, _roots: &[PathBuf]) -> SkillDiscovery {
            SCANS.fetch_add(1, Ordering::SeqCst);
            SkillDiscovery::default()
        }

        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let host = Arc::new(AppHostRuntime::new(
            store.clone(),
            OwnerRunId::new(),
            dir.path().join("config.toml"),
            #[cfg(all(unix, feature = "native-v3"))]
            Default::default(),
            crate::fixtures::agent(crate::engine::BARE_AGENT_ID, "fake", dir.path().into()),
            Arc::new(CategoryRegistry::default()),
        ));
        let catalog = crate::bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap();
        let registry = Arc::new(
            RuntimeRegistry::from_snapshot(
                ToolRegistry::default().snapshot(),
                Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
            )
            .with_skill_discovery(count_skills, Vec::new),
        );
        let engine = Arc::new(SessionEngine::new(
            store,
            FakeProvider::scripted(vec![]).router(),
            registry,
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        ));
        host.attach_engine(&engine);
        let sid = engine
            .create(CreateSession {
                parent: None,
                agent: AgentName::new(crate::engine::BARE_AGENT_ID),
                model: ModelRef::new("fake"),
                workdir: dir.path().to_string_lossy().into_owned(),
                additional_roots: vec![],
                project: None,
                kind: SessionKind::Project,
            })
            .await
            .unwrap();

        let (client_io, _server_io) = tokio::io::duplex(8 * 1024);
        let (read, write) = tokio::io::split(client_io);
        let client = PluginClient::new(read, write);
        let handler = ProcessBusReverseHandler::new(host, "test/caller".into(), 1);
        let point = MountPoint::parse("hya.api/ping").unwrap();

        SCANS.store(0, Ordering::SeqCst);
        let err = handler
            .invoke_api_mount(None, &client, Some(sid), &point, None, Vec::new())
            .await
            .unwrap_err();
        assert_eq!(err.code, bus_error_to_rpc(Error::Missing).code);
        assert_eq!(
            SCANS.load(Ordering::SeqCst),
            0,
            "invoke_api_mount must not trigger skill discovery"
        );

        client.shutdown().await;
    }
}
