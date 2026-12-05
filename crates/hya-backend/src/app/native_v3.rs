//! Compose native v3 reverse services and scope-routed bundle API endpoints.

use futures::future::BoxFuture;
use std::collections::BTreeMap;
use std::sync::Arc;

use hya_bundle::Bundle;
use hya_core::CoreError;
use hya_domain::Event;
use hya_engine::{
    ApiMethod, ApiPathTemplate, ApiScope, BundleApiProvider, BundleApiReply, BundleApiRequest,
    SourceApi,
};
use hya_native_v3_wire::{
    dispatch::bundle::bundle_api,
    ffi::{MEDIA_JSON, STATUS_RESOURCE_EXHAUSTED},
    rpc::Packet,
    wire::{self as w, bundle as b},
};
use hya_tool_loader::{Attachment, CallOptions, LoadedV3, Slab, V3Client, V3LoadError};
use serde_json::Value;

use crate::app::host_runtime::AppHostRuntime;

mod exports;
pub(crate) mod governor;
pub(crate) mod hooks;
pub(crate) mod model_provider;
mod rewrite;

pub(crate) use exports::Service;

pub(crate) fn load_read_only(
    bundle: &Bundle,
    host: Arc<dyn hya_tool::host_runtime::HostRuntime>,
) -> Result<LoadedV3, V3LoadError> {
    let loaded = hya_tool_loader::load_bundle_v3_with_host(
        bundle,
        hya_tool_loader::runtime_host_rpc(&bundle.identity().id, host, None),
    )?;
    loaded.manage_services_externally();
    Ok(loaded)
}

pub(crate) struct Negotiated {
    pub(crate) loaded: Arc<LoadedV3>,
    pub(crate) kinds: Vec<crate::app::provider_kinds::NativeKind>,
    runtime: Arc<std::sync::OnceLock<hya_tool_loader::HostRpc>>,
}

impl Negotiated {
    pub(crate) fn load(bundle: &Bundle, official: bool) -> anyhow::Result<Self> {
        use hya_native_v3_wire::dispatch::{host, provider::oauth_host};
        use hya_tool_loader::{HostRpc, RUNTIME_HOST_INTERFACES, Reply};
        let runtime = Arc::new(std::sync::OnceLock::<HostRpc>::new());
        let dispatch_runtime = Arc::clone(&runtime);
        let mut interfaces = RUNTIME_HOST_INTERFACES.to_vec();
        interfaces.push((
            "hya.native.v3.host.RewriteHost",
            host::rewrite_host::ID,
            host::rewrite_host::REVISION,
        ));
        if official {
            interfaces.push((
                "hya.native.v3.host.StreamGovernor",
                host::stream_governor::ID,
                host::stream_governor::REVISION,
            ));
        }
        let oauth = Arc::new(model_provider::Flows::default());
        let mut oauth_rpc = if declares_providers(bundle) {
            oauth.offer()
        } else {
            HostRpc::default()
        };
        interfaces.append(&mut oauth_rpc.interfaces);
        let rpc = HostRpc {
            interfaces,
            dispatch: Some(Arc::new(move |call, packet| {
                let dispatch = if call.options.interface_id == oauth_host::ID {
                    oauth_rpc.dispatch.clone()
                } else {
                    dispatch_runtime.get().and_then(|rpc| rpc.dispatch.clone())
                };
                match dispatch {
                    Some(dispatch) => dispatch(call, packet),
                    None => Box::pin(async {
                        Reply::new(hya_native_v3_wire::ffi::STATUS_UNAVAILABLE, vec![])
                    }),
                }
            })),
        };
        let loaded = Arc::new(hya_tool_loader::load_bundle_v3_with_host(bundle, rpc)?);
        loaded.manage_services_externally();
        let kinds = model_provider::registrations(bundle, &loaded, &oauth)?;
        Ok(Self {
            loaded,
            kinds,
            runtime,
        })
    }
}

#[cfg(test)]
pub(crate) fn load(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
) -> anyhow::Result<(Arc<LoadedV3>, Registrations, Vec<Arc<Service>>)> {
    let (loaded, registrations, services) = load_generation(bundle, host, false, None)?;
    Ok((Arc::clone(&loaded.loaded), registrations, services))
}

pub(crate) fn load_generation(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
    official: bool,
    preload: Option<Arc<Negotiated>>,
) -> anyhow::Result<(Arc<Negotiated>, Registrations, Vec<Arc<Service>>)> {
    let generation = match preload {
        Some(generation) => generation,
        None => Arc::new(Negotiated::load(bundle, official)?),
    };
    let leases = Arc::new(exports::Leases::default());
    let rewrites = Arc::new(rewrite::Scopes::default());
    let events = Arc::clone(host);
    let rpc = hya_tool_loader::runtime_host_rpc_with_events(
        &bundle.identity().id,
        host.clone(),
        Some(host.clone()),
        Some(Arc::new(move |interest| {
            events.subscribe_native_events(interest)
        })),
    );
    let rpc = rewrites.offer(leases.offer(rpc, host.clone()));
    let (rpc, governor) = if official {
        let (rpc, instance) = host.governor().offer(&bundle.identity().id, rpc);
        (rpc, Some(instance))
    } else {
        (rpc, None)
    };
    let (mut registrations, services) =
        exports::exports(bundle, &generation.loaded, &leases, &rewrites)?;
    generation
        .runtime
        .set(rpc)
        .map_err(|_| anyhow::anyhow!("runtime already attached for {}", bundle.identity().id))?;
    registrations.governor = governor;
    Ok((generation, registrations, services))
}

/// Whether a negotiated native instance uses a process-wide capability.
pub(crate) fn is_stateful(bundle: &Bundle, loaded: &LoadedV3) -> bool {
    use hya_native_v3_wire::dispatch::{bundle, host};
    declares_providers(bundle)
        || loaded.registrations.iter().any(|&(id, _)| {
            matches!(
                id,
                bundle::service::ID | bundle::reducer::ID | bundle::driver::ID
            )
        })
        || [
            host::stream_governor::ID,
            host::bundle_storage::ID,
            host::event_bus::ID,
        ]
        .into_iter()
        .any(|id| loaded.granted(id))
}

pub(crate) fn declares_providers(bundle: &Bundle) -> bool {
    bundle.runtime().is_some_and(|runtime| {
        runtime
            .capabilities
            .contains(&hya_bundle::PreparedNativeCapability::Providers)
    })
}

fn require(
    bundle: &Bundle,
    capability: hya_bundle::PreparedNativeCapability,
) -> Result<(), hya_tool::host_runtime::HostError> {
    if bundle
        .runtime()
        .is_some_and(|runtime| runtime.capabilities.contains(&capability))
    {
        return Ok(());
    }
    Err(hya_tool::host_runtime::HostError::InvalidInput(format!(
        "{} registers an export without the {capability:?} capability",
        bundle.identity().id,
    )))
}

use hya_domain::SessionId;
use hya_native_v3_wire::rpc::{CallError, Encoded, Method, WireMessage};
use hya_tool::host_runtime::HostError;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct Peer {
    client: V3Client,
    encoding: u32,
    bundle: String,
}

impl Peer {
    fn new(loaded: &LoadedV3) -> Self {
        Self {
            client: loaded.client(),
            encoding: loaded.encoding as u32,
            bundle: loaded.description.bundle_id.clone(),
        }
    }

    async fn call<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        request: Packet<I, Attachment>,
        session: Option<SessionId>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let running = self.start(method, request, session, 0)?;
        self.finish(running, cancel).await
    }

    /// Call a method the bundle may leave unimplemented; `None` when it does.
    async fn call_optional<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        request: Packet<I, Attachment>,
        session: Option<SessionId>,
    ) -> Result<Option<Packet<O, Attachment>>, HostError> {
        let running = self.start(method, request, session, 0)?;
        let reply = self.wait(running, None).await;
        self.optional_reply(reply)
    }

    fn optional_reply<O: WireMessage>(
        &self,
        reply: hya_tool_loader::Reply,
    ) -> Result<Option<Packet<O, Attachment>>, HostError> {
        if reply.code == hya_native_v3_wire::ffi::STATUS_UNIMPLEMENTED {
            return Ok(None);
        }
        self.decode_reply(reply).map(Some)
    }

    fn start<I: WireMessage, O>(
        &self,
        method: Method<I, O>,
        request: Packet<I, Attachment>,
        session: Option<SessionId>,
        context_token: u64,
    ) -> Result<hya_tool_loader::Call, HostError> {
        let options = CallOptions {
            interface_id: method.id.interface,
            method_id: method.id.method,
            encoding: self.encoding,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token,
        };
        let encoded = request.encode(self.encoding).map_err(rpc_error)?;
        if encoded.message.len() > hya_tool_loader::HOST_MESSAGE_BYTES {
            return Err(rpc_error(STATUS_RESOURCE_EXHAUSTED.into()));
        }
        match session {
            Some(session) => self
                .client
                .invoke_for_session(session, options, encoded, None),
            None => self.client.invoke(options, encoded, None),
        }
        .map_err(|code| rpc_error(code.into()))
    }

    async fn finish<O: WireMessage>(
        &self,
        running: hya_tool_loader::Call,
        cancel: Option<&CancellationToken>,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let reply = self.wait(running, cancel).await;
        self.decode_reply(reply)
    }

    async fn wait(
        &self,
        running: hya_tool_loader::Call,
        cancel: Option<&CancellationToken>,
    ) -> hya_tool_loader::Reply {
        let mut guard = CancelCall {
            client: &self.client,
            id: Some(running.id()),
        };
        let reply = match cancel {
            None => running.wait().await,
            Some(cancel) => running.wait_cancellable(cancel).await,
        };
        guard.id = None;
        reply
    }

    fn decode_reply<O: WireMessage>(
        &self,
        reply: hya_tool_loader::Reply,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let reply: Result<Encoded<Attachment>, CallError> = reply.into();
        let reply = reply.map_err(rpc_error)?;
        if reply.message.len() > hya_tool_loader::HOST_MESSAGE_BYTES {
            return Err(rpc_error(STATUS_RESOURCE_EXHAUSTED.into()));
        }
        reply.decode(self.encoding).map_err(rpc_error)
    }
}

struct CancelCall<'a> {
    client: &'a V3Client,
    id: Option<u64>,
}

impl Drop for CancelCall<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.client.cancel(id);
        }
    }
}

#[allow(
    clippy::expect_used,
    reason = "the process cannot issue u64::MAX scope tokens"
)]
fn scope_token() -> u64 {
    hya_tool_loader::reserve_v3_scope_token().expect("native v3 scope token space exhausted")
}

fn rpc_error(error: CallError) -> HostError {
    use hya_native_v3_wire::ffi::*;
    let message = error.to_string();
    match error.code {
        STATUS_NOT_FOUND => HostError::NotFound(message),
        STATUS_INVALID_ARGUMENT => HostError::InvalidInput(message),
        STATUS_PERMISSION_DENIED => HostError::PermissionDenied(message),
        STATUS_CANCELLED => HostError::Cancelled,
        STATUS_UNAVAILABLE => HostError::Unavailable(message),
        _ => HostError::Internal(message),
    }
}

fn attach_json<M>(
    packet: &mut Packet<M, Attachment>,
    body: &Value,
) -> Result<Option<w::AttachmentRef>, HostError> {
    if body.is_null() {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(body).map_err(|err| HostError::InvalidInput(err.to_string()))?;
    packet
        .attach(Attachment::Slab(Slab::new(
            MEDIA_JSON,
            bytes.into_boxed_slice(),
        )))
        .map(Some)
        .map_err(rpc_error)
}

fn attachment<'a, M>(
    packet: &'a Packet<M, Attachment>,
    reference: &w::AttachmentRef,
) -> Result<(u32, &'a [u8]), HostError> {
    Ok(match packet.attachment(reference).map_err(rpc_error)? {
        Attachment::Bytes { media, data } => (*media, data),
        Attachment::Slab(slab) => (slab.media(), slab.bytes()),
    })
}

fn decode_json<M>(
    packet: &Packet<M, Attachment>,
    reference: Option<&w::AttachmentRef>,
) -> Result<Option<Value>, HostError> {
    reference
        .map(|r| {
            let (media, bytes) = attachment(packet, r)?;
            if media != MEDIA_JSON {
                return Err(HostError::InvalidInput("expected JSON attachment".into()));
            }
            serde_json::from_slice(bytes).map_err(|err| HostError::InvalidInput(err.to_string()))
        })
        .transpose()
}

struct Provider {
    bundle: String,
    peer: Peer,
    handles: BTreeMap<String, u64>,
}

/// The APIs a v3 bundle declares and the provider that serves them.
type BundleApis = (Vec<SourceApi>, Arc<dyn BundleApiProvider>);

pub(crate) fn apis(bundle: &Bundle, loaded: &LoadedV3) -> Result<Option<BundleApis>, CoreError> {
    let declares_apis = bundle.runtime().is_some_and(|runtime| {
        runtime
            .capabilities
            .contains(&hya_bundle::PreparedNativeCapability::Apis)
    });
    let bundle = &bundle.identity().id;
    let invalid = |message| CoreError::Invalid(format!("bundle `{bundle}` native API: {message}"));
    let mut apis: Vec<SourceApi> = Vec::new();
    let mut handles = BTreeMap::new();
    for registration in &loaded.description.registrations {
        let Some(w::handshake::registration::Descriptor::Api(descriptor)) =
            &registration.descriptor
        else {
            continue;
        };
        for endpoint in &descriptor.endpoints {
            if handles
                .insert(endpoint.id.clone(), registration.handle)
                .is_some()
                || endpoint.id.is_empty()
            {
                return Err(invalid(format!(
                    "duplicate or empty endpoint id {:?}",
                    endpoint.id
                )));
            }
            let method = match w::HttpMethod::try_from(endpoint.method) {
                Ok(w::HttpMethod::Get) => ApiMethod::Get,
                Ok(w::HttpMethod::Post) => ApiMethod::Post,
                Ok(w::HttpMethod::Put) => ApiMethod::Put,
                Ok(w::HttpMethod::Patch) => ApiMethod::Patch,
                Ok(w::HttpMethod::Delete) => ApiMethod::Delete,
                _ => return Err(invalid(format!("unsupported method for {}", endpoint.id))),
            };
            let scope = match b::ApiScope::try_from(endpoint.scope) {
                Ok(b::ApiScope::Session) => ApiScope::Session,
                Ok(b::ApiScope::Global) => ApiScope::Global,
                _ => return Err(invalid(format!("missing scope for {}", endpoint.id))),
            };
            let path = ApiPathTemplate::parse(&endpoint.path)
                .map_err(|reason| invalid(reason.to_string()))?;
            if apis.iter().any(|existing| {
                existing.scope == scope
                    && existing.method == method
                    && existing.path.overlaps(&path)
            }) {
                return Err(invalid(format!(
                    "overlapping endpoint path {}",
                    endpoint.path
                )));
            }
            apis.push(SourceApi {
                id: endpoint.id.clone(),
                method,
                scope,
                path,
                description: endpoint.description.clone(),
                request_schema: None,
                response_schema: None,
            });
        }
    }
    if apis.is_empty() {
        return Ok(None);
    }
    if !declares_apis {
        return Err(invalid("registration requires the apis capability".into()));
    }
    apis.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Some((
        apis,
        Arc::new(Provider {
            bundle: bundle.clone(),
            peer: Peer::new(loaded),
            handles,
        }),
    )))
}

impl BundleApiProvider for Provider {
    fn request<'a>(
        &'a self,
        request: BundleApiRequest,
    ) -> BoxFuture<'a, Result<BundleApiReply, String>> {
        Box::pin(async move {
            self.request_with_offers(request)
                .await
                .map(|(reply, _)| reply)
        })
    }

    fn request_with_offers<'a>(
        &'a self,
        request: BundleApiRequest,
    ) -> BoxFuture<'a, Result<(BundleApiReply, Vec<Event>), String>> {
        Box::pin(async move {
            let mut packet = Packet::new(b::HandleRequest {
                handle: self.handles[&request.api],
                api: request.api,
                method: match request.method {
                    ApiMethod::Get => w::HttpMethod::Get,
                    ApiMethod::Post => w::HttpMethod::Post,
                    ApiMethod::Put => w::HttpMethod::Put,
                    ApiMethod::Patch => w::HttpMethod::Patch,
                    ApiMethod::Delete => w::HttpMethod::Delete,
                } as i32,
                scope: if request.session.is_some() {
                    b::ApiScope::Session
                } else {
                    b::ApiScope::Global
                } as i32,
                path: request.path,
                path_params: request.path_params.into_iter().collect(),
                query: request.query.into_iter().collect(),
                session: request.session.map(|id| id.to_string()),
                body: None,
            });
            packet.message.body =
                attach_json(&mut packet, &request.body).map_err(|err| err.to_string())?;
            let response = self
                .peer
                .call(bundle_api::HANDLE, packet, request.session, None)
                .await
                .map_err(|err| err.to_string())?;
            let decode = |reference: Option<&w::AttachmentRef>| {
                decode_json(&response, reference)
                    .map(|body| body.unwrap_or(Value::Null))
                    .map_err(|err| err.to_string())
            };
            let status = u16::try_from(response.message.status).map_err(|err| err.to_string())?;
            let body = decode(response.message.body.as_ref())?;
            let mut events = Vec::new();
            if (200..300).contains(&status) {
                for event in &response.message.prepared_event_offers {
                    events.push(Event::Extension {
                        session: event
                            .session
                            .parse::<hya_domain::SessionId>()
                            .map_err(|err| err.to_string())?,
                        bundle: self.bundle.clone(),
                        kind: event.kind.clone(),
                        payload: decode(event.payload.as_ref())?,
                    });
                }
            }
            Ok((BundleApiReply { status, body }, events))
        })
    }
}

#[cfg(test)]
#[path = "native_v3_tests.rs"]
mod tests;

#[cfg(test)]
pub(crate) mod conformance;

#[derive(Default)]
pub(crate) struct Registrations {
    pub governor: Option<Arc<governor::Instance>>,
    pub rewriters: Vec<Arc<dyn hya_tool::rewrite::Rewriter>>,
    pub post_write_normalizers: Vec<Arc<dyn hya_tool::PostWriteNormalizer>>,
    /// URI handlers with the model-facing description of their scheme.
    pub uri_handlers: Vec<(String, Arc<dyn hya_tool::handle::DynamicUriHandler>)>,
    pub drivers: Vec<Arc<dyn hya_tool::host_runtime::NativeDriver>>,
}
