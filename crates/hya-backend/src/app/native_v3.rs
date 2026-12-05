//! Compose native v3 reverse services and scope-routed bundle API endpoints.

use futures::future::BoxFuture;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::bundle::Bundle;
use crate::core_kernel::CoreError;
use crate::engine::{
    ApiMethod, ApiPathTemplate, ApiScope, BundleApiProvider, BundleApiReply, BundleApiRequest,
    SourceApi,
};
use crate::tool_loader::{Attachment, CallOptions, LoadedV3, Slab, V3Client, V3LoadError};
use hya_native_v3_wire::domain::Event;
use hya_native_v3_wire::{
    dispatch::bundle::bundle_api,
    ffi::{MEDIA_JSON, STATUS_RESOURCE_EXHAUSTED},
    rpc::Packet,
    wire::{self as w, bundle as b},
};
use serde_json::Value;

use crate::app::host_runtime::AppHostRuntime;

pub(crate) mod descriptor_cache;
mod exports;
pub(crate) mod governor;
pub(crate) mod hooks;
pub(crate) mod model_provider;
mod rewrite;

pub(crate) use exports::Service;

/// Deferred or eagerly loaded native ABI v3 bundle generation.
///
/// When constructed from a cached [`DescribeResponse`], dynamic loading
/// (`dlopen` + `Describe`/`Negotiate`) is deferred until the first actual RPC,
/// tool invocation, OAuth flow, or reducer replay.
pub(crate) struct LazyLoaded {
    pub(crate) description: Arc<w::handshake::DescribeResponse>,
    bundle: Bundle,
    official: bool,
    granted_interfaces: Vec<u32>,
    oauth: Arc<model_provider::Flows>,
    runtime: Arc<std::sync::OnceLock<crate::tool_loader::HostRpc>>,
    loaded: std::sync::OnceLock<Result<Arc<LoadedV3>, String>>,
    services_ready: std::sync::OnceLock<tokio::sync::watch::Receiver<bool>>,
}

impl LazyLoaded {
    fn from_eager(
        bundle: &Bundle,
        official: bool,
        loaded: Arc<LoadedV3>,
        oauth: Arc<model_provider::Flows>,
        runtime: Arc<std::sync::OnceLock<crate::tool_loader::HostRpc>>,
    ) -> Self {
        let description = Arc::new(loaded.description.clone());
        let granted_interfaces = granted_interfaces_of(&loaded);
        let cell = std::sync::OnceLock::new();
        let _ = cell.set(Ok(loaded));
        Self {
            description,
            bundle: bundle.clone(),
            official,
            granted_interfaces,
            oauth,
            runtime,
            loaded: cell,
            services_ready: std::sync::OnceLock::new(),
        }
    }

    fn from_cached(
        bundle: &Bundle,
        official: bool,
        cached: descriptor_cache::CachedDescriptor,
        oauth: Arc<model_provider::Flows>,
        runtime: Arc<std::sync::OnceLock<crate::tool_loader::HostRpc>>,
    ) -> Self {
        Self {
            description: cached.description,
            bundle: bundle.clone(),
            official,
            granted_interfaces: cached.granted_interfaces,
            oauth,
            runtime,
            loaded: std::sync::OnceLock::new(),
            services_ready: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn set_services_ready_rx(&self, rx: tokio::sync::watch::Receiver<bool>) {
        let _ = self.services_ready.set(rx);
    }

    pub(crate) async fn wait_services_ready(&self) {
        let Some(rx) = self.services_ready.get() else {
            return;
        };
        if *rx.borrow() {
            return;
        }
        let mut rx = rx.clone();
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }

    pub(crate) fn get_if_loaded(&self) -> Option<&Arc<LoadedV3>> {
        self.loaded.get().and_then(|res| res.as_ref().ok())
    }

    pub(crate) fn get_or_load_sync(&self) -> Result<Arc<LoadedV3>, String> {
        self.loaded
            .get_or_init(|| {
                load_native_v3_raw(&self.bundle, self.official, &self.oauth, &self.runtime)
                    .map(Arc::new)
                    .map_err(|error| error.to_string())
            })
            .clone()
    }

    pub(crate) async fn get_or_load_async(self: &Arc<Self>) -> Result<Arc<LoadedV3>, String> {
        if let Some(result) = self.loaded.get() {
            return result.clone();
        }
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.get_or_load_sync())
            .await
            .map_err(|error| format!("join native v3 load task: {error}"))?
    }

    pub(crate) fn granted(&self, id: u32) -> bool {
        if let Some(loaded) = self.get_if_loaded() {
            loaded.granted(id)
        } else {
            self.granted_interfaces.contains(&id)
        }
    }

    pub(crate) fn can_stay_lazy(&self) -> bool {
        use hya_native_v3_wire::dispatch::host;
        let has_service = self
            .description
            .exports
            .iter()
            .any(|export| export.interface == "hya.native.v3.bundle.Service");
        let has_governor = self.granted(host::stream_governor::ID);
        !has_service && !has_governor
    }

    pub(crate) async fn shutdown(&self) -> crate::tool_loader::ShutdownReport {
        match self.get_if_loaded() {
            Some(loaded) => loaded.shutdown().await,
            None => crate::tool_loader::ShutdownReport {
                finish_status: Some(hya_native_v3_wire::ffi::STATUS_OK),
                service_errors: Vec::new(),
                leaked_handles: 0,
                leaked_slabs: 0,
            },
        }
    }
}

impl crate::tool_loader::LazyV3Loader for LazyLoaded {
    fn load_v3(&self) -> Result<Arc<LoadedV3>, String> {
        self.get_or_load_sync()
    }
}

fn granted_interfaces_of(loaded: &LoadedV3) -> Vec<u32> {
    use hya_native_v3_wire::dispatch::host;
    [
        host::stream_governor::ID,
        host::bundle_storage::ID,
        host::event_bus::ID,
        host::rewrite_host::ID,
    ]
    .into_iter()
    .filter(|&id| loaded.granted(id))
    .collect()
}

fn load_native_v3_raw(
    bundle: &Bundle,
    official: bool,
    oauth: &Arc<model_provider::Flows>,
    runtime: &Arc<std::sync::OnceLock<crate::tool_loader::HostRpc>>,
) -> anyhow::Result<LoadedV3> {
    use crate::tool_loader::{HostRpc, RUNTIME_HOST_INTERFACES, Reply};
    use hya_native_v3_wire::dispatch::{host, provider::oauth_host};
    let dispatch_runtime = Arc::clone(runtime);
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
    let loaded = crate::tool_loader::load_bundle_v3_with_host(bundle, rpc)?;
    loaded.manage_services_externally();
    Ok(loaded)
}

pub(crate) fn load_read_only(
    bundle: &Bundle,
    host: Arc<dyn crate::tool::host_runtime::HostRuntime>,
) -> Result<LoadedV3, V3LoadError> {
    let loaded = crate::tool_loader::load_bundle_v3_with_host(
        bundle,
        crate::tool_loader::runtime_host_rpc(&bundle.identity().id, host, None),
    )?;
    loaded.manage_services_externally();
    Ok(loaded)
}

pub(crate) struct Negotiated {
    pub(crate) loaded: Arc<LazyLoaded>,
    pub(crate) kinds: Vec<crate::app::provider_kinds::NativeKind>,
    pub(crate) runtime: Arc<std::sync::OnceLock<crate::tool_loader::HostRpc>>,
}

impl Negotiated {
    pub(crate) fn load(bundle: &Bundle, official: bool) -> anyhow::Result<Self> {
        let (negotiated, pending) = Self::load_eager_with_pending(bundle, official)?;
        if let Some(pending) = pending {
            descriptor_cache::store_batch(vec![pending]);
        }
        Ok(negotiated)
    }

    pub(crate) fn load_eager_with_pending(
        bundle: &Bundle,
        official: bool,
    ) -> anyhow::Result<(Self, Option<descriptor_cache::PendingDescriptor>)> {
        let runtime = Arc::new(std::sync::OnceLock::<crate::tool_loader::HostRpc>::new());
        let oauth = Arc::new(model_provider::Flows::default());
        let raw = Arc::new(load_native_v3_raw(bundle, official, &oauth, &runtime)?);
        let granted = granted_interfaces_of(&raw);
        let pending = descriptor_cache::prepare_entry(bundle, official, &raw.description, granted);
        let loaded = Arc::new(LazyLoaded::from_eager(
            bundle,
            official,
            raw,
            Arc::clone(&oauth),
            Arc::clone(&runtime),
        ));
        let kinds = model_provider::registrations(bundle, &loaded, &oauth)?;
        Ok((
            Self {
                loaded,
                kinds,
                runtime,
            },
            pending,
        ))
    }

    /// Construct a lazy generation from a cached [`DescribeResponse`] without
    /// calling `dlopen`. Returns `Ok(None)` on cache miss so callers can load
    /// eagerly (possibly in parallel across bundles).
    pub(crate) fn try_load_cached(bundle: &Bundle, official: bool) -> anyhow::Result<Option<Self>> {
        crate::tool_loader::check_bundle_v3_compatibility(bundle)?;
        if !crate::tool_loader::has_v3_library_available(bundle) {
            return Ok(None);
        }
        let Some(cached) = descriptor_cache::lookup(bundle, official) else {
            return Ok(None);
        };
        let runtime = Arc::new(std::sync::OnceLock::<crate::tool_loader::HostRpc>::new());
        let oauth = Arc::new(model_provider::Flows::default());
        let loaded = Arc::new(LazyLoaded::from_cached(
            bundle,
            official,
            cached,
            Arc::clone(&oauth),
            Arc::clone(&runtime),
        ));
        let kinds = model_provider::registrations(bundle, &loaded, &oauth)?;
        Ok(Some(Self {
            loaded,
            kinds,
            runtime,
        }))
    }
}

#[cfg(test)]
pub(crate) fn load(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
) -> anyhow::Result<(Arc<LoadedV3>, Registrations, Vec<Arc<Service>>)> {
    let (negotiated, registrations, services) = load_generation(bundle, host, false, None)?;
    let raw = negotiated
        .loaded
        .get_or_load_sync()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok((raw, registrations, services))
}

#[cfg(test)]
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
    attach_generation(bundle, host, official, generation)
}

pub(crate) async fn load_generation_async(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
    official: bool,
    preload: Option<Arc<Negotiated>>,
    defer_cached_services: bool,
) -> anyhow::Result<(Arc<Negotiated>, Registrations, Vec<Arc<Service>>)> {
    let generation = match preload {
        Some(generation) => generation,
        None => match Negotiated::try_load_cached(bundle, official)? {
            Some(cached) => Arc::new(cached),
            None => {
                let bundle = bundle.clone();
                tokio::task::spawn_blocking(move || Negotiated::load(&bundle, official))
                    .await
                    .map_err(|error| anyhow::anyhow!("join native v3 load task: {error}"))??
                    .into()
            }
        },
    };
    let (generation, registrations, services) =
        attach_generation(bundle, host, official, generation)?;
    let defer_now = defer_cached_services && generation.loaded.get_if_loaded().is_none();
    if !generation.loaded.can_stay_lazy() && !defer_now {
        generation
            .loaded
            .get_or_load_async()
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    }
    Ok((generation, registrations, services))
}

fn attach_generation(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
    official: bool,
    generation: Arc<Negotiated>,
) -> anyhow::Result<(Arc<Negotiated>, Registrations, Vec<Arc<Service>>)> {
    let leases = Arc::new(exports::Leases::default());
    let rewrites = Arc::new(rewrite::Scopes::default());
    let events = Arc::clone(host);
    let rpc = crate::tool_loader::runtime_host_rpc_with_events(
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
pub(crate) fn is_stateful(bundle: &Bundle, loaded: &LazyLoaded) -> bool {
    use hya_native_v3_wire::dispatch::host;
    use w::handshake::registration::Descriptor;
    let has_stateful_export = loaded.description.exports.iter().any(|export| {
        matches!(
            export.interface.as_str(),
            "hya.native.v3.bundle.Service" | "hya.native.v3.bundle.Driver"
        )
    }) || loaded
        .description
        .registrations
        .iter()
        .any(|reg| matches!(reg.descriptor, Some(Descriptor::Reducer(_))));
    declares_providers(bundle)
        || has_stateful_export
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
            .contains(&crate::bundle::PreparedNativeCapability::Providers)
    })
}

fn require(
    bundle: &Bundle,
    capability: crate::bundle::PreparedNativeCapability,
) -> Result<(), crate::tool::host_runtime::HostError> {
    if bundle
        .runtime()
        .is_some_and(|runtime| runtime.capabilities.contains(&capability))
    {
        return Ok(());
    }
    Err(crate::tool::host_runtime::HostError::InvalidInput(format!(
        "{} registers an export without the {capability:?} capability",
        bundle.identity().id,
    )))
}

use crate::tool::host_runtime::HostError;
use hya_native_v3_wire::domain::SessionId;
use hya_native_v3_wire::rpc::{CallError, Encoded, Method, WireMessage};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
enum PeerTarget {
    Eager { client: V3Client, encoding: u32 },
    Lazy(Arc<LazyLoaded>),
}

pub(crate) trait PeerSource {
    fn into_peer(self) -> Peer;
    fn description_ref(&self) -> &w::handshake::DescribeResponse;
}

impl PeerSource for &LoadedV3 {
    fn into_peer(self) -> Peer {
        Peer {
            target: PeerTarget::Eager {
                client: self.client(),
                encoding: self.encoding as u32,
            },
            bundle: self.description.bundle_id.clone(),
        }
    }

    fn description_ref(&self) -> &w::handshake::DescribeResponse {
        &self.description
    }
}

impl PeerSource for &Arc<LoadedV3> {
    fn into_peer(self) -> Peer {
        self.as_ref().into_peer()
    }

    fn description_ref(&self) -> &w::handshake::DescribeResponse {
        &self.description
    }
}

impl PeerSource for &Arc<LazyLoaded> {
    fn into_peer(self) -> Peer {
        Peer {
            target: PeerTarget::Lazy(Arc::clone(self)),
            bundle: self.description.bundle_id.clone(),
        }
    }

    fn description_ref(&self) -> &w::handshake::DescribeResponse {
        &self.description
    }
}

#[derive(Clone)]
pub(crate) struct Peer {
    target: PeerTarget,
    bundle: String,
}

impl Peer {
    fn new(source: impl PeerSource) -> Self {
        source.into_peer()
    }

    async fn resolve(&self) -> Result<(V3Client, u32), HostError> {
        match &self.target {
            PeerTarget::Eager { client, encoding } => Ok((client.clone(), *encoding)),
            PeerTarget::Lazy(lazy) => {
                lazy.wait_services_ready().await;
                let loaded = lazy
                    .get_or_load_async()
                    .await
                    .map_err(HostError::Unavailable)?;
                Ok((loaded.client(), loaded.encoding as u32))
            }
        }
    }

    async fn resolve_for_service_lifecycle(&self) -> Result<(V3Client, u32), HostError> {
        match &self.target {
            PeerTarget::Eager { client, encoding } => Ok((client.clone(), *encoding)),
            PeerTarget::Lazy(lazy) => {
                let loaded = lazy
                    .get_or_load_async()
                    .await
                    .map_err(HostError::Unavailable)?;
                Ok((loaded.client(), loaded.encoding as u32))
            }
        }
    }

    async fn call_lifecycle<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        request: Packet<I, Attachment>,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let (client, encoding) = self.resolve_for_service_lifecycle().await?;
        let running = Self::start_with(&client, encoding, method, request, None, 0)?;
        self.finish_with(&client, encoding, running, None).await
    }

    fn try_resolved(&self) -> Option<(V3Client, u32)> {
        match &self.target {
            PeerTarget::Eager { client, encoding } => Some((client.clone(), *encoding)),
            PeerTarget::Lazy(lazy) => lazy
                .get_if_loaded()
                .map(|loaded| (loaded.client(), loaded.encoding as u32)),
        }
    }

    async fn call<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        request: Packet<I, Attachment>,
        session: Option<SessionId>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let (running, client, encoding) = self.start_async(method, request, session, 0).await?;
        self.finish_with(&client, encoding, running, cancel).await
    }

    /// Call a method the bundle may leave unimplemented; `None` when it does.
    async fn call_optional<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        request: Packet<I, Attachment>,
        session: Option<SessionId>,
    ) -> Result<Option<Packet<O, Attachment>>, HostError> {
        let (running, client, encoding) = self.start_async(method, request, session, 0).await?;
        let reply = Self::wait_with(&client, running, None).await;
        Self::optional_reply_with(encoding, reply)
    }

    #[cfg(test)]
    fn optional_reply<O: WireMessage>(
        &self,
        reply: crate::tool_loader::Reply,
    ) -> Result<Option<Packet<O, Attachment>>, HostError> {
        let encoding = self
            .try_resolved()
            .map_or(hya_native_v3_wire::ffi::ENCODING_PROTOBUF, |(_, enc)| enc);
        Self::optional_reply_with(encoding, reply)
    }

    fn optional_reply_with<O: WireMessage>(
        encoding: u32,
        reply: crate::tool_loader::Reply,
    ) -> Result<Option<Packet<O, Attachment>>, HostError> {
        if reply.code == hya_native_v3_wire::ffi::STATUS_UNIMPLEMENTED {
            return Ok(None);
        }
        Self::decode_reply_with(encoding, reply).map(Some)
    }

    async fn start_async<I: WireMessage, O>(
        &self,
        method: Method<I, O>,
        request: Packet<I, Attachment>,
        session: Option<SessionId>,
        context_token: u64,
    ) -> Result<(crate::tool_loader::Call, V3Client, u32), HostError> {
        let (client, encoding) = self.resolve().await?;
        let call = Self::start_with(&client, encoding, method, request, session, context_token)?;
        Ok((call, client, encoding))
    }

    fn start_if_loaded<I: WireMessage, O>(
        &self,
        method: Method<I, O>,
        request: Packet<I, Attachment>,
        session: Option<SessionId>,
        context_token: u64,
    ) -> Option<Result<crate::tool_loader::Call, HostError>> {
        let (client, encoding) = self.try_resolved()?;
        Some(Self::start_with(
            &client,
            encoding,
            method,
            request,
            session,
            context_token,
        ))
    }

    fn start_with<I: WireMessage, O>(
        client: &V3Client,
        encoding: u32,
        method: Method<I, O>,
        request: Packet<I, Attachment>,
        session: Option<SessionId>,
        context_token: u64,
    ) -> Result<crate::tool_loader::Call, HostError> {
        let options = CallOptions {
            interface_id: method.id.interface,
            method_id: method.id.method,
            encoding,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token,
        };
        let encoded = request.encode(encoding).map_err(rpc_error)?;
        if encoded.message.len() > crate::tool_loader::HOST_MESSAGE_BYTES {
            return Err(rpc_error(STATUS_RESOURCE_EXHAUSTED.into()));
        }
        match session {
            Some(session) => client.invoke_for_session(session, options, encoded, None),
            None => client.invoke(options, encoded, None),
        }
        .map_err(|code| rpc_error(code.into()))
    }

    async fn finish_with<O: WireMessage>(
        &self,
        client: &V3Client,
        encoding: u32,
        running: crate::tool_loader::Call,
        cancel: Option<&CancellationToken>,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let reply = Self::wait_with(client, running, cancel).await;
        Self::decode_reply_with(encoding, reply)
    }

    async fn wait_with(
        client: &V3Client,
        running: crate::tool_loader::Call,
        cancel: Option<&CancellationToken>,
    ) -> crate::tool_loader::Reply {
        let mut guard = CancelCall {
            client,
            id: Some(running.id()),
        };
        let reply = match cancel {
            None => running.wait().await,
            Some(cancel) => running.wait_cancellable(cancel).await,
        };
        guard.id = None;
        reply
    }

    fn decode_reply_with<O: WireMessage>(
        encoding: u32,
        reply: crate::tool_loader::Reply,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let reply: Result<Encoded<Attachment>, CallError> = reply.into();
        let reply = reply.map_err(rpc_error)?;
        if reply.message.len() > crate::tool_loader::HOST_MESSAGE_BYTES {
            return Err(rpc_error(STATUS_RESOURCE_EXHAUSTED.into()));
        }
        reply.decode(encoding).map_err(rpc_error)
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
    crate::tool_loader::reserve_v3_scope_token().expect("native v3 scope token space exhausted")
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

pub(crate) fn apis(
    bundle: &Bundle,
    loaded: impl PeerSource,
) -> Result<Option<BundleApis>, CoreError> {
    let declares_apis = bundle.runtime().is_some_and(|runtime| {
        runtime
            .capabilities
            .contains(&crate::bundle::PreparedNativeCapability::Apis)
    });
    let bundle = &bundle.identity().id;
    let invalid = |message| CoreError::Invalid(format!("bundle `{bundle}` native API: {message}"));
    let mut apis: Vec<SourceApi> = Vec::new();
    let mut handles = BTreeMap::new();
    for registration in &loaded.description_ref().registrations {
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
                            .parse::<hya_native_v3_wire::domain::SessionId>()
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
    pub rewriters: Vec<Arc<dyn crate::tool::rewrite::Rewriter>>,
    pub post_write_normalizers: Vec<Arc<dyn crate::tool::PostWriteNormalizer>>,
    /// URI handlers with the model-facing description of their scheme.
    pub uri_handlers: Vec<(String, Arc<dyn crate::tool::handle::DynamicUriHandler>)>,
    pub drivers: Vec<Arc<dyn crate::tool::host_runtime::NativeDriver>>,
}
