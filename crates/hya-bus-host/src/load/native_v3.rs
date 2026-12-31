//! Attach a negotiated native generation to runtime services, scoped APIs and hooks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::CoreError;
use crate::bundle::{Bundle, PreparedNativeCapability as Cap, RuntimeBundle};
use crate::tool::handle::{DynamicUriContent, DynamicUriCtx, DynamicUriHandler, HandleError};
use crate::tool::host_runtime::{
    BinaryDriverReport, BinaryDriverRequest, DriverReport, DriverRequest, HostError, NativeDriver,
};
use crate::tool_loader::{Attachment, HostRpc, Incoming, Reply, wire_finish_cause};
use crate::{
    ApiMethod, ApiPathTemplate, ApiScope, BundleApiProvider, BundleApiReply, BundleApiRequest,
    PushService, SourceApi,
};
use futures::future::BoxFuture;
use hya_domain::domain::{Event, FinishCause, SessionId};
use hya_native_v3_wire::{
    dispatch::{
        bundle::{bundle_api, driver, post_write, rewriter, service, uri_handler},
        host::{self, busy_leases, stream_governor},
    },
    ffi::*,
    rpc::{CallError, Packet},
    wire::{self as w, bundle as b, host as h},
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

mod driver_args;
mod drivers;
pub mod rewrite;
pub mod stream;

use super::files::lock_unpoison as lock;
use super::native_generation::{GOVERNOR_INTERFACE, Negotiated, declares_providers};
use super::native_rpc::{
    LazyLoaded, Peer, PeerSource, attach_json, attachment, decode_json, offer_host_rpc,
    offered_events, rpc_error,
};
use super::{HostServices, StreamGovernor};
use drivers::DriverBus;

/// A service-bound observer cannot replay events sent before its conduit exists.
/// Load it during preparation so the normal eager START precedes publication.
fn needs_eager_start(desc: &w::handshake::DescribeResponse, services: &[Arc<Service>]) -> bool {
    use w::handshake::registration::Descriptor;

    desc.registrations.iter().any(|registration| {
        let Some(Descriptor::Hook(hook)) = &registration.descriptor else {
            return false;
        };
        hook.health_service_handle
            .is_some_and(|id| services.iter().any(|s| s.handle == id))
            && hook
                .interests
                .iter()
                .any(|row| row.mode == b::HookMode::Observe as i32)
    })
}

pub async fn load_generation(
    source: &RuntimeBundle,
    host: &Arc<dyn HostServices>,
    official: bool,
    preload: Option<Arc<Negotiated>>,
    defer_cached_services: bool,
    skip_services: bool,
) -> anyhow::Result<(Arc<Negotiated>, Registrations, Vec<Arc<Service>>)> {
    let gen_ = match preload {
        Some(g) => g,
        None => match Negotiated::cached(source, official)? {
            Some(c) => Arc::new(c),
            None => {
                let source = source.clone();
                tokio::task::spawn_blocking(move || Negotiated::load(&source, official))
                    .await
                    .map_err(|e| anyhow::anyhow!("join native v3 load task: {e}"))??
                    .into()
            }
        },
    };
    let (gen_, regs, svcs) =
        attach_generation(source.bundle(), host, official, gen_, skip_services)?;
    let deferred = defer_cached_services
        && gen_.loaded.get_if_loaded().is_none()
        && !needs_eager_start(&gen_.loaded.description, &svcs);
    if !deferred && (!svcs.is_empty() || gen_.loaded.granted(host::stream_governor::ID)) {
        gen_.loaded
            .get_or_load_async()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    Ok((gen_, regs, svcs))
}

pub fn attach_generation(
    bundle: &Bundle,
    host: &Arc<dyn HostServices>,
    official: bool,
    gen_: Arc<Negotiated>,
    skip_services: bool,
) -> anyhow::Result<(Arc<Negotiated>, Registrations, Vec<Arc<Service>>)> {
    let (leases, rewrites, events) = (
        Arc::new(Leases::default()),
        Arc::new(rewrite::Scopes::default()),
        Arc::clone(host),
    );
    let rpc = crate::tool_loader::runtime_host_rpc_with_ports(
        &bundle.identity().id,
        host.clone().ports(),
        Some(host.clone().prepared_api()),
        Some(Arc::new(move |i| events.subscribe_events(i))),
    );
    let bus = gen_
        .loaded
        .description
        .requires
        .iter()
        .chain(&gen_.loaded.description.optional)
        .any(|r| r.interface == crate::tool_loader::BUS_INTERFACE.0)
        .then(|| {
            let caller = Arc::downgrade(&gen_.loaded);
            Arc::new(DriverBus {
                bus: host.clone().native_bus(caller.clone()),
                caller,
            })
        });
    let rpc = match &bus {
        Some(b) => crate::tool_loader::with_bus(rpc, b.bus.clone()),
        None => rpc,
    };
    let rpc = rewrites.offer(leases.offer(rpc, host.clone()));
    let (rpc, governor) = if official {
        let governor = host.stream_governor(&bundle.identity().id);
        let rpc = offer_dispatch!(
            rpc,
            Some(GOVERNOR_INTERFACE),
            stream_governor,
            GovHandler(Arc::clone(&governor))
        );
        (rpc, Some(governor))
    } else {
        (rpc, None)
    };
    let (mut regs, svcs) = collect_exports(
        bundle,
        &gen_.loaded,
        &leases,
        &rewrites,
        skip_services,
        bus.as_ref(),
    )?;
    gen_.runtime
        .set(rpc)
        .map_err(|_| anyhow::anyhow!("runtime already attached for {}", bundle.identity().id))?;
    regs.governor = governor;
    Ok((gen_, regs, svcs))
}

pub fn is_stateful(bundle: &Bundle, loaded: &LazyLoaded) -> bool {
    let stateful_exp = loaded.description.exports.iter().any(|e| {
        matches!(
            e.interface.as_str(),
            "hya.native.v3.bundle.Service" | "hya.native.v3.bundle.Driver"
        )
    }) || loaded.description.registrations.iter().any(|r| {
        matches!(
            r.descriptor,
            Some(w::handshake::registration::Descriptor::Reducer(_))
        )
    });
    declares_providers(bundle)
        || stateful_exp
        || [
            host::stream_governor::ID,
            host::bundle_storage::ID,
            host::event_bus::ID,
        ]
        .into_iter()
        .any(|id| loaded.granted(id))
}

fn require(bundle: &Bundle, cap: Cap) -> Result<(), HostError> {
    if bundle
        .runtime()
        .is_some_and(|r| r.capabilities.contains(&cap))
    {
        return Ok(());
    }
    Err(HostError::InvalidInput(format!(
        "{} registers an export without the {cap:?} capability",
        bundle.identity().id
    )))
}

// --- Bundle APIs ---

struct Provider {
    bundle: String,
    peer: Peer,
    handles: BTreeMap<String, u64>,
}
type BundleApis = (Vec<SourceApi>, Arc<dyn BundleApiProvider>);

impl PeerSource<'_> {
    pub fn apis(self, bundle: &Bundle) -> Result<Option<BundleApis>, CoreError> {
        let declares = bundle
            .runtime()
            .is_some_and(|r| r.capabilities.contains(&Cap::Apis));
        let id = &bundle.identity().id;
        let inv = |m: String| CoreError::Invalid(format!("bundle `{id}` native API: {m}"));
        let (mut apis, mut handles) = (Vec::<SourceApi>::new(), BTreeMap::new());
        for reg in &self.desc().registrations {
            let Some(w::handshake::registration::Descriptor::Api(desc)) = &reg.descriptor else {
                continue;
            };
            for ep in &desc.endpoints {
                if handles.insert(ep.id.clone(), reg.handle).is_some() || ep.id.is_empty() {
                    return Err(inv(format!("duplicate or empty endpoint id {:?}", ep.id)));
                }
                let method = match w::HttpMethod::try_from(ep.method) {
                    Ok(w::HttpMethod::Get) => ApiMethod::Get,
                    Ok(w::HttpMethod::Post) => ApiMethod::Post,
                    Ok(w::HttpMethod::Put) => ApiMethod::Put,
                    Ok(w::HttpMethod::Patch) => ApiMethod::Patch,
                    Ok(w::HttpMethod::Delete) => ApiMethod::Delete,
                    _ => return Err(inv(format!("unsupported method for {}", ep.id))),
                };
                let scope = match b::ApiScope::try_from(ep.scope) {
                    Ok(b::ApiScope::Session) => ApiScope::Session,
                    Ok(b::ApiScope::Global) => ApiScope::Global,
                    _ => return Err(inv(format!("missing scope for {}", ep.id))),
                };
                let path = ApiPathTemplate::parse(&ep.path).map_err(|r| inv(r.to_string()))?;
                if apis
                    .iter()
                    .any(|e| e.scope == scope && e.method == method && e.path.overlaps(&path))
                {
                    return Err(inv(format!("overlapping endpoint path {}", ep.path)));
                }
                apis.push(SourceApi {
                    id: ep.id.clone(),
                    method,
                    scope,
                    path,
                    description: ep.description.clone(),
                    request_schema: None,
                    response_schema: None,
                });
            }
        }
        if apis.is_empty() {
            return Ok(None);
        }
        if !declares {
            return Err(inv("registration requires the apis capability".into()));
        }
        apis.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(Some((
            apis,
            Arc::new(Provider {
                bundle: id.clone(),
                peer: self.peer(),
                handles,
            }),
        )))
    }
}

impl BundleApiProvider for Provider {
    box_async! { self;
        request(req: BundleApiRequest) -> Result<BundleApiReply, String> { self.request_with_offers(req).await.map(|(r, _)| r) }
        request_with_offers(req: BundleApiRequest) -> Result<(BundleApiReply, Vec<Event>), String> {
            let method = match req.method { ApiMethod::Get => w::HttpMethod::Get, ApiMethod::Post => w::HttpMethod::Post, ApiMethod::Put => w::HttpMethod::Put, ApiMethod::Patch => w::HttpMethod::Patch, ApiMethod::Delete => w::HttpMethod::Delete } as i32;
            let scope = if req.session.is_some() { b::ApiScope::Session } else { b::ApiScope::Global } as i32;
            let mut pkt = Packet::new(b::HandleRequest {
                handle: self.handles[&req.api], api: req.api, method, scope, path: req.path,
                path_params: req.path_params.into_iter().collect(), query: req.query.into_iter().collect(),
                session: req.session.map(|id| id.to_string()), body: None,
            });
            pkt.message.body = attach_json(&mut pkt, &req.body).map_err(|e| e.to_string())?;
            let res = self.peer.call(bundle_api::HANDLE, pkt, req.session, None).await.map_err(|e| e.to_string())?;
            let dec = |r: Option<&w::AttachmentRef>| decode_json(&res, r).map(|v| v.unwrap_or(Value::Null)).map_err(|e| e.to_string());
            let status = u16::try_from(res.message.status).map_err(|e| e.to_string())?;
            let body = dec(res.message.body.as_ref())?;
            let events = if (200..300).contains(&status) {
                offered_events(&res, &res.message.prepared_event_offers, &self.bundle)?
            } else {
                Vec::new()
            };
            Ok((BundleApiReply { status, body }, events))
        }
    }
}

// --- Exports: Services, Busy Leases, Drivers, URI Handlers ---

#[derive(Default)]
struct Leases(Mutex<LeaseState>);
#[derive(Default)]
struct LeaseState {
    live: HashSet<u64>,
    next: u64,
    held: HashMap<u64, (u64, Box<dyn Send>)>,
}

impl Leases {
    fn offer(self: &Arc<Self>, rpc: HostRpc, host: Arc<dyn HostServices>) -> HostRpc {
        offer_dispatch!(rpc, None, busy_leases, BusyHost(Arc::clone(self), host))
    }
    fn retire(&self, handle: u64) {
        let mut s = lock(&self.0);
        s.live.remove(&handle);
        s.held.retain(|_, (owner, _)| *owner != handle);
    }
}

struct BusyHost(Arc<Leases>, Arc<dyn HostServices>);
impl busy_leases::Handler<Incoming, Attachment> for BusyHost {
    rpc_handler! { self;
        acquire(input: h::AcquireRequest) -> h::AcquireResponse {
            let session: SessionId = input.message.session.parse().map_err(|_| STATUS_INVALID_ARGUMENT)?;
            let held = self.1.lease_session(session).await?;
            let mut s = lock(&self.0.0);
            let h = input.message.service_handle;
            if !s.live.contains(&h) { return Err(STATUS_FAILED_PRECONDITION.into()); }
            s.next += 1;
            let lease = s.next;
            s.held.insert(lease, (h, held));
            Ok(Packet::new(h::AcquireResponse { lease }))
        }
        release(input: h::ReleaseRequest) -> w::Empty {
            drop(lock(&self.0.0).held.remove(&input.message.lease).ok_or(STATUS_NOT_FOUND)?);
            Ok(Packet::default())
        }
    }
}

pub struct Service {
    name: String,
    handle: u64,
    peer: Peer,
    leases: Weak<Leases>,
    lifecycle: tokio::sync::Mutex<bool>,
}

impl Service {
    /// Whether the service holds no session lease and accepts no new one.
    pub fn leases_drained(&self) -> bool {
        self.leases.upgrade().is_none_or(|leases| {
            let state = lock(&leases.0);
            state.live.is_empty() && state.held.is_empty()
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub async fn start(&self, retired: &AtomicBool) -> Result<(), HostError> {
        let mut started = self.lifecycle.lock().await;
        // Retirement can happen after the generation checks its flag.
        if *started || retired.load(Ordering::Acquire) {
            return Ok(());
        }
        let leases = self
            .leases
            .upgrade()
            .ok_or_else(|| HostError::Unavailable("service generation is closed".into()))?;
        lock(&leases.0).live.insert(self.handle);
        if let Err(e) = self
            .peer
            .call_lifecycle(
                service::START,
                Packet::new(b::ExportRef {
                    handle: self.handle,
                }),
            )
            .await
        {
            leases.retire(self.handle);
            return Err(e);
        }
        if let Some((c, _)) = self.peer.try_resolved() {
            c.record_service_running(self.handle, true);
        }
        *started = true;
        // Retired while Start was in flight: `stop` may have given up on the lifecycle lock.
        if retired.load(Ordering::Acquire) {
            drop(started);
            let deadline = tokio::time::Instant::now() + crate::tool_loader::TEARDOWN_DEADLINE;
            return self.stop(FinishCause::Shutdown, deadline).await;
        }
        Ok(())
    }
    pub async fn stop(
        &self,
        cause: FinishCause,
        deadline: tokio::time::Instant,
    ) -> Result<(), HostError> {
        let mut started = tokio::time::timeout_at(deadline, self.lifecycle.lock())
            .await
            .map_err(|e| HostError::Unavailable(e.to_string()))?;
        if !*started {
            return Ok(());
        }
        let reply = tokio::time::timeout_at(
            deadline,
            self.peer.call_lifecycle(
                service::STOP,
                Packet::new(b::StopRequest {
                    handle: self.handle,
                    cause: Some(wire_finish_cause(cause)),
                }),
            ),
        )
        .await
        .unwrap_or_else(|e| Err(HostError::Unavailable(e.to_string())));
        if let Some(l) = self.leases.upgrade() {
            l.retire(self.handle);
        }
        *started = false;
        if reply.is_ok()
            && let Some((c, _)) = self.peer.try_resolved()
        {
            c.record_service_running(self.handle, false);
        }
        reply.map(|_| ())
    }
}

impl PushService for Service {
    box_async! { self;
        cancel_session(s: SessionId) -> Result<bool, HostError> {
            let p = Packet::new(b::ServiceSession { handle: self.handle, session: s.to_string() });
            Ok(self.peer.call_optional(service::CANCEL_SESSION, p, Some(s)).await?.is_some_and(|r| r.message.signalled))
        }
        wait_session_idle(s: SessionId) -> Result<(), HostError> {
            let p = Packet::new(b::ServiceSession { handle: self.handle, session: s.to_string() });
            self.peer.call_optional(service::WAIT_SESSION_IDLE, p, Some(s)).await?;
            Ok(())
        }
    }
}

struct Driver {
    bus: Option<Arc<DriverBus>>,
    peer: Peer,
    handle: u64,
    name: String,
}
impl NativeDriver for Driver {
    fn name(&self) -> &str {
        &self.name
    }
    box_async! { self;
        run_binary(req: BinaryDriverRequest, cancel: CancellationToken) -> Result<BinaryDriverReport, HostError> {
            let bus = self.bus.as_ref().ok_or_else(|| HostError::Unavailable("hya-bus disabled".into()))?;
            bus.run_binary(&self.peer, self.handle, req, cancel).await
        }
        run(req: DriverRequest, cancel: CancellationToken) -> Result<DriverReport, HostError> {
            let model = req.model.as_ref().map(|m| {
                let (p, n) = m.as_str().split_once('/').filter(|(p, n)| !p.is_empty() && !n.is_empty())
                    .ok_or_else(|| HostError::InvalidInput(format!("driver model `{m}` must have the form provider/model")))?;
                Ok::<_, HostError>(w::ModelRef { provider: p.into(), model: n.into(), reasoning: None })
            }).transpose()?;
            let mut req = req;
            if let Some(bus) = &self.bus
                && driver_args::can_project(&req)
                && let Some(report) = bus.try_json(&self.peer, self.handle, &mut req, &cancel).await?
            {
                return Ok(report);
            }
            let mut pkt = Packet::new(b::RunRequest {
                handle: self.handle, session: req.session.to_string(), agent: req.agent.map(|a| a.to_string()),
                model, workdir: req.workdir.into_os_string().into_vec(), args: None, read_only: false,
            });
            pkt.message.args = driver_args::attach(&mut pkt, req.args)?;
            let r = self.peer.call(driver::RUN, pkt, Some(req.session), Some(&cancel)).await?.message;
            Ok(DriverReport { stdout: r.stdout, stderr: r.stderr, exit_code: r.exit_code })
        }
    }
}

struct Uri {
    peer: Peer,
    handle: u64,
    desc: b::UriRegistration,
}
fn uri_ctx(ctx: &DynamicUriCtx<'_>, bundle: &str) -> b::UriContext {
    b::UriContext {
        session: ctx.session.map(|id| id.to_string()),
        fence: ctx
            .actor_claim
            .map(|c| crate::tool_loader::wire_actor_claim(c, bundle)),
        workdir: ctx.workdir.as_os_str().as_bytes().to_vec(),
    }
}
fn handle_err(e: HostError) -> HandleError {
    match e {
        HostError::NotFound(m) => HandleError::NotFound(m),
        HostError::InvalidInput(m) => HandleError::MalformedPath(m),
        HostError::PermissionDenied(m) => HandleError::PermissionDenied(m),
        other => HandleError::Handler(other.to_string()),
    }
}
impl DynamicUriHandler for Uri {
    fn scheme(&self) -> &str {
        &self.desc.scheme
    }
    fn writable(&self) -> bool {
        self.desc.writable
    }
    box_async! { self;
        read(ctx: DynamicUriCtx<'a>, uri: &'a str) -> Result<DynamicUriContent, HandleError> {
            let req = Packet::new(b::UriReadRequest { handle: self.handle, context: Some(uri_ctx(&ctx, self.peer.bundle())), uri: uri.into() });
            let r = self.peer.call(uri_handler::READ, req, ctx.session, None).await.map_err(handle_err)?;
            let bref = r.message.body.as_ref().ok_or_else(|| HandleError::MalformedPath("missing URI body".into()))?;
            let (_, data) = attachment(&r, bref, rpc_error).map_err(handle_err)?;
            let body = std::str::from_utf8(data).map_err(|e| HandleError::MalformedPath(e.to_string()))?.into();
            Ok(DynamicUriContent { body, media_type: r.message.media_type.clone(), metadata: decode_json(&r, r.message.metadata.as_ref()).map_err(handle_err)? })
        }
        write(ctx: DynamicUriCtx<'a>, uri: &'a str, content: &'a str) -> Result<Value, HandleError> {
            if !self.desc.writable { return Err(HandleError::PermissionDenied(format!("{uri} is read-only"))); }
            let mut pkt = Packet::new(b::WriteRequest { handle: self.handle, context: Some(uri_ctx(&ctx, self.peer.bundle())), uri: uri.into(), content: None });
            pkt.message.content = Some(pkt.attach(Attachment::Bytes { media: MEDIA_TEXT, data: content.as_bytes().to_vec() }).map_err(|e| handle_err(rpc_error(e)))?);
            let r = self.peer.call(uri_handler::WRITE, pkt, ctx.session, None).await.map_err(handle_err)?;
            Ok(decode_json(&r, r.message.result.as_ref()).map_err(handle_err)?.unwrap_or(Value::Null))
        }
    }
}

fn collect_exports(
    bundle: &Bundle,
    loaded: &Arc<LazyLoaded>,
    leases: &Arc<Leases>,
    rewrites: &Arc<rewrite::Scopes>,
    skip_services: bool,
    bus: Option<&Arc<DriverBus>>,
) -> Result<(Registrations, Vec<Arc<Service>>), HostError> {
    let (mut regs, mut svcs, mut names, peer) = (
        Registrations::default(),
        Vec::new(),
        HashSet::new(),
        Peer::Lazy(Arc::clone(loaded)),
    );
    for exp in &loaded.description.exports {
        let (iface, cap) = match exp.interface.as_str() {
            "hya.native.v3.bundle.Service" => (service::ID, Cap::Services),
            "hya.native.v3.bundle.Driver" => (driver::ID, Cap::Drivers),
            "hya.native.v3.bundle.Rewriter" => (rewriter::ID, Cap::Rewriters),
            "hya.native.v3.bundle.PostWrite" => (post_write::ID, Cap::Tools),
            _ => continue,
        };
        require(bundle, cap)?;
        if exp.name.trim().is_empty() || !names.insert((iface, &exp.name)) {
            return Err(HostError::InvalidInput(format!(
                "invalid or repeated {iface} export name {:?}",
                exp.name
            )));
        }
        match iface {
            service::ID if skip_services => {}
            service::ID => svcs.push(Arc::new(Service {
                name: exp.name.clone(),
                handle: exp.handle,
                peer: peer.clone(),
                leases: Arc::downgrade(leases),
                lifecycle: tokio::sync::Mutex::new(false),
            })),
            rewriter::ID => regs.rewriters.push((
                exp.name.clone(),
                Arc::new(rewrite::NativeRewriter {
                    peer: peer.clone(),
                    handle: exp.handle,
                    scopes: Arc::clone(rewrites),
                }),
            )),
            post_write::ID => regs.post_write_normalizers.push((
                exp.name.clone(),
                Arc::new(rewrite::Normalizer {
                    peer: peer.clone(),
                    handle: exp.handle,
                }),
            )),
            _ => regs.drivers.push(Arc::new(Driver {
                bus: bus.cloned(),
                peer: peer.clone(),
                handle: exp.handle,
                name: exp.name.clone(),
            })),
        }
    }
    for reg in &loaded.description.registrations {
        if let Some(w::handshake::registration::Descriptor::Uri(desc)) = &reg.descriptor {
            require(bundle, Cap::Schemas)?;
            regs.uri_handlers.push((
                desc.description.clone(),
                Arc::new(Uri {
                    peer: peer.clone(),
                    handle: reg.handle,
                    desc: desc.clone(),
                }),
            ));
        }
    }
    Ok((regs, svcs))
}

#[derive(Default)]
pub struct Registrations {
    pub governor: Option<Arc<dyn StreamGovernor>>,
    pub rewriters: Vec<(String, Arc<dyn crate::tool::rewrite::Rewriter>)>,
    pub post_write_normalizers: Vec<(String, Arc<dyn crate::tool::PostWriteNormalizer>)>,
    pub uri_handlers: Vec<(String, Arc<dyn DynamicUriHandler>)>,
    pub drivers: Vec<Arc<dyn NativeDriver>>,
}

struct GovHandler(Arc<dyn StreamGovernor>);
impl stream_governor::Handler<Incoming, Attachment> for GovHandler {
    rpc_handler! { self;
        configure(pkt: h::ConfigureRequest) -> w::Empty { self.0.configure(pkt.message)?; Ok(Packet::default()) }
    }
}
