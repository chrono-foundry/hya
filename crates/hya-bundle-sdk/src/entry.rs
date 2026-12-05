use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use hya_native_v3_wire::bundle_runtime::{self as rt, Callbacks, Config, Request, Response};
use hya_native_v3_wire::ffi;
use hya_native_v3_wire::rpc::{Encoded, MethodId};
use tokio_util::sync::CancellationToken;

use crate::conduit::{Conduit, ConduitConfig, Conduits};
use crate::status::*;
use crate::wire::handshake::{Concurrency, DescribeResponse, InterfaceGrant, NegotiateRequest};
use crate::{
    AttachmentData, CallError, Method, P, Packet, R, Res, WireMessage, dispatch, lock, ok, wire,
};

pub(crate) type FutureReply<'a, T> = Pin<Box<dyn Future<Output = Res<T>> + Send + 'a>>;
type Disp = Encoded<AttachmentData>;
type Ctx<'a> = CallContext<'a>;
type Req<'a> = Request<'a>;

pub(crate) fn error(code: u32, msg: impl Into<String>) -> CallError {
    CallError {
        code,
        message: msg.into(),
        detail: Vec::new(),
    }
}

/// A generation's authoring entry point; implement generated handler traits for routed interfaces.
pub trait BundleAuthor: Send + Sync + 'static {
    /// Construct the generation's implementation.
    fn new() -> Self;
    /// Declare exports, registrations, and reverse interface requirements.
    fn describe(&self) -> DescribeResponse;
    /// Register the handlers for the declared interfaces.
    fn route(router: &mut Router<Self>)
    where
        Self: Sized;
    /// Receive the negotiated interface and observation grants before service start.
    fn negotiate(&self, _context: &NegotiateContext) -> Res<()> {
        Ok(())
    }
    /// Notification that the host released one or more exported handles.
    fn release_handles(&self, _handles: &[u64]) {}
}

/// Negotiated host control-plane information for this generation.
pub type NegotiateContext = NegotiateRequest;

/// A typed client whose authority is bounded by the enclosing bundle call.
#[derive(Clone, Copy)]
pub struct HostRuntime<'a>(&'a CallContext<'a>);

impl HostRuntime<'_> {
    /// Invoke any generated host RPC using the current call's authority.
    pub async fn call<I: WireMessage, O: WireMessage>(&self, m: Method<I, O>, req: P<I>) -> R<O> {
        let c = self.0;
        m.call(c.header.encoding, req, |id, p| c.reverse(id, p))
            .await
    }
    /// Configure the host-native stream governor's depth-tier policy.
    pub async fn configure_stream_governor(&self, policy: wire::host::ConfigureRequest) -> Res<()> {
        let m = dispatch::host::stream_governor::CONFIGURE;
        self.call(m, Packet::new(policy)).await?;
        Ok(())
    }
    /// Release one or more unused prepared event grants and other host handles.
    pub fn release_handles(&self, handles: &[u64]) {
        match self.0.transport {
            Transport::Native(_, c) => c.release_handles(handles),
            Transport::Test(h) => h.release_handles(handles),
        }
    }
}

pub(crate) enum Transport<'a> {
    Native(rt::Host, &'a Arc<Conduits>),
    Test(&'a crate::test_host::TestHost),
}

enum Owned {
    Native(rt::Host, Arc<Conduits>),
    Test(crate::test_host::TestHost),
}

/// Call lifetime, cancellation, inherited budget, and typed reverse client.
pub struct CallContext<'a> {
    pub(crate) header: rt::Context,
    pub(crate) transport: Transport<'a>,
    pub(crate) grants: &'a [InterfaceGrant],
    pub(crate) cancellation: CancellationToken,
    pub(crate) staging_token: u64,
    pub(crate) may_start_service: bool,
}

impl<'a> CallContext<'a> {
    pub(crate) fn new(
        header: rt::Context,
        transport: Transport<'a>,
        grants: &'a [InterfaceGrant],
        cancellation: CancellationToken,
        staging_token: u64,
        may_start_service: bool,
    ) -> Self {
        Self {
            header,
            transport,
            grants,
            cancellation,
            staging_token,
            may_start_service,
        }
    }
    /// Host reverse interfaces.
    pub fn host(&'a self) -> HostRuntime<'a> {
        HostRuntime(self)
    }
    /// Encoding selected for this call and its conduit records.
    pub fn encoding(&self) -> wire::Encoding {
        let pb = self.header.encoding == ffi::ENCODING_PROTOBUF;
        if pb {
            wire::Encoding::Protobuf
        } else {
            wire::Encoding::Protojson
        }
    }
    /// Absolute monotonic deadline in nanoseconds, or zero.
    pub fn deadline_mono_ns(&self) -> u64 {
        self.header.deadline_mono_ns
    }
    /// Whole run budget in nanoseconds, or zero.
    pub fn budget_ns(&self) -> u64 {
        self.header.budget_ns
    }
    /// Stage authority for a submitted tool invocation, or zero.
    pub fn staging_token(&self) -> u64 {
        self.staging_token
    }
    /// Triggered when the caller requests cancellation.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }
    /// Whether negotiation granted a reverse interface at the supplied revision.
    pub fn has_interface(&self, interface: u32, revision: u32) -> bool {
        self.grants
            .iter()
            .any(|g| g.interface_id == interface && g.revision >= revision)
    }
    /// Open a scoped conduit. Hand its ID to the peer over a control RPC.
    pub fn open_conduit(&self, config: ConduitConfig) -> Res<Conduit<'_>> {
        match self.transport {
            Transport::Native(_, c) => c.open(self.header.context_token, config),
            Transport::Test(h) => h.open_conduit(config),
        }
    }
    /// Bind a conduit returned by the peer or supplied by negotiation.
    pub fn conduit(&self, id: u64) -> Res<Conduit<'_>> {
        match self.transport {
            Transport::Native(_, c) => Ok(c.bind(id)),
            Transport::Test(h) => h.conduit(id),
        }
    }
    /// Start generation-owned work from `Service.Start` and stop it from `Service.Stop`.
    pub fn spawn_service(
        &self,
        work: impl for<'t> FnOnce(&'t Ctx<'t>) -> FutureReply<'t, ()> + Send + 'static,
    ) -> Res<ServiceTask> {
        ok(self.may_start_service, STATUS_FAILED_PRECONDITION)?;
        let h = tokio::runtime::Handle::try_current()
            .map_err(|e| error(STATUS_FAILED_PRECONDITION, e.to_string()))?;
        let (cancellation, grants) = (CancellationToken::new(), self.grants.to_vec());
        let cancel = cancellation.clone();
        let hdr = rt::Context {
            encoding: self.header.encoding,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: 0,
        };
        let owned = match self.transport {
            Transport::Native(host, c) => Owned::Native(host, Arc::clone(c)),
            Transport::Test(h) => Owned::Test(h.clone()),
        };
        let worker = h.spawn(async move {
            let tr = match &owned {
                Owned::Native(host, c) => Transport::Native(*host, c),
                Owned::Test(h) => Transport::Test(h),
            };
            let ctx = CallContext::new(hdr, tr, &grants, cancel, 0, false);
            hya_native_v3_wire::panic::contain_future("native service", async { work(&ctx).await })
                .await
                .map_err(|m| error(STATUS_INTERNAL, m))?
        });
        Ok(ServiceTask {
            cancellation,
            worker,
        })
    }
    async fn reverse(&self, id: MethodId, pkt: Disp) -> Res<Disp> {
        let granted = self.has_interface(id.interface, id.since);
        ok(granted, STATUS_UNIMPLEMENTED)?;
        match self.transport {
            // SAFETY: call context cannot escape dispatch; tool contexts live until terminal record.
            Transport::Native(h, _) => unsafe {
                h.call_packet(self.header, id.interface, id.method, pkt)
                    .await
                    .into()
            },
            Transport::Test(h) => h.dispatch(self, id, pkt).await,
        }
    }
}

/// A service worker scoped to its SDK executor. Dropping the owner aborts it.
pub struct ServiceTask {
    cancellation: CancellationToken,
    worker: tokio::task::JoinHandle<Res<()>>,
}

impl ServiceTask {
    /// Whether the worker has finished.
    pub fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }
    /// Request cancellation and wait for the worker to relinquish its host calls.
    pub async fn stop(mut self) -> Res<()> {
        self.cancellation.cancel();
        (&mut self.worker)
            .await
            .map_err(|e| error(STATUS_INTERNAL, e.to_string()))?
    }
}

impl Drop for ServiceTask {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

type Route<B> = dyn for<'a, 'c> Fn(&'a B, &'a Ctx<'a>, &'a mut Req<'c>, Disp) -> FutureReply<'a, Disp>
    + Send
    + Sync;

/// Map generated interfaces to their bundle handlers.
pub struct Router<B>(HashMap<u32, Box<Route<B>>>);

impl<B> Router<B> {
    /// Register a generated service or a bundle-private interface.
    #[doc(hidden)]
    pub fn register(
        &mut self,
        id: u32,
        f: impl for<'a, 'c> Fn(&'a B, &'a Ctx<'a>, &'a mut Req<'c>, Disp) -> FutureReply<'a, Disp>
        + Send
        + Sync
        + 'static,
    ) {
        assert!(
            self.0.insert(id, Box::new(f)).is_none(),
            "duplicate interface {id}"
        );
    }
}

/// Register a generated handler trait implemented by the bundle from [crate::dispatch].
#[macro_export]
macro_rules! register_interface {
    ($router:expr, $contract:path) => {{
        use $contract as contract;
        $router.register(contract::ID, |b, c, r, p| {
            let (m, e) = (r.method, r.context.encoding);
            Box::pin(contract::dispatch(b, c, contract::REVISION, m, e, p))
        });
    }};
}

struct Generation<B> {
    bundle: B,
    desc: DescribeResponse,
    neg: OnceLock<NegotiateRequest>,
    neg_mu: Mutex<()>,
    released: Mutex<HashSet<u64>>,
    exports: HashMap<u32, HashSet<u64>>,
    router: Router<B>,
    conduits: Arc<Conduits>,
}

impl<B: BundleAuthor> Generation<B> {
    async fn dispatch(&self, mut req: Request<'_>) -> Res<Disp> {
        let (enc, pkt) = (req.context.encoding, req.take_packet());
        if req.interface == dispatch::INTERFACE_HANDSHAKE {
            return match req.method {
                dispatch::HANDSHAKE_DESCRIBE => {
                    pkt.decode::<wire::Empty>(enc)?;
                    Packet::new(self.desc.clone()).encode(enc)
                }
                dispatch::HANDSHAKE_NEGOTIATE => {
                    let n = pkt.decode::<NegotiateRequest>(enc)?.message;
                    let _g = lock(&self.neg_mu);
                    self.negotiate(n)?;
                    Packet::new(wire::Empty {}).encode(enc)
                }
                _ => Err(STATUS_UNIMPLEMENTED.into()),
            };
        }
        let neg = self.neg.get().ok_or(STATUS_FAILED_PRECONDITION)?;
        ok(
            neg.encodings.contains(&(enc as i32)),
            STATUS_INVALID_ARGUMENT,
        )?;
        let route = self
            .router
            .0
            .get(&req.interface)
            .ok_or(STATUS_UNIMPLEMENTED)?;
        if let Some(hs) = self.exports.get(&req.interface)
            && let Some(h) = export_handle(req.interface, req.method, enc, &pkt.message)?
        {
            let live = hs.contains(&h) && !lock(&self.released).contains(&h);
            ok(live, STATUS_NOT_FOUND)?;
        }
        let tr = Transport::Native(req.host(), &self.conduits);
        let may =
            req.interface == dispatch::INTERFACE_SERVICE && req.method == dispatch::SERVICE_START;
        let ctx = CallContext::new(
            req.context,
            tr,
            &neg.granted,
            req.cancellation().clone(),
            0,
            may,
        );
        route(&self.bundle, &ctx, &mut req, pkt).await
    }
    fn negotiate(&self, req: NegotiateRequest) -> Res<()> {
        ok(self.neg.get().is_none(), STATUS_ALREADY_EXISTS)?;
        let ok_e = req.encodings.contains(&req.encoding)
            && req
                .encodings
                .iter()
                .all(|e| self.desc.encodings.contains(e));
        ok(ok_e, STATUS_FAILED_PRECONDITION)?;
        for r in &self.desc.requires {
            let has = req
                .granted
                .iter()
                .any(|g| g.interface == r.interface && g.revision >= r.min_revision);
            if !has {
                return Err(error(
                    STATUS_FAILED_PRECONDITION,
                    format!("missing {}", r.interface),
                ));
            }
        }
        self.bundle.negotiate(&req)?;
        self.neg.set(req).map_err(|_| STATUS_ALREADY_EXISTS.into())
    }
}

fn exported_handles(d: &DescribeResponse) -> HashMap<u32, HashSet<u64>> {
    use dispatch::*;
    use wire::handshake::registration::Descriptor as D;
    let mut hs = HashMap::<_, HashSet<_>>::new();
    for e in &d.exports {
        let find = || {
            INTERFACES
                .iter()
                .find_map(|&(n, id)| (n == e.interface).then_some(id))
                .unwrap_or(0)
        };
        let id = if e.interface_id != 0 {
            e.interface_id
        } else {
            find()
        };
        hs.entry(id).or_default().insert(e.handle);
    }
    for r in &d.registrations {
        let id = if r.interface_id != 0 {
            r.interface_id
        } else {
            match r.descriptor {
                Some(D::Hook(_)) => INTERFACE_HOOK,
                Some(D::Api(_)) => INTERFACE_BUNDLE_API,
                Some(D::Uri(_)) => INTERFACE_URI_HANDLER,
                Some(D::Reducer(_)) => INTERFACE_REDUCER,
                Some(D::Tool(_)) => INTERFACE_TOOL,
                Some(D::Protocol(_)) => INTERFACE_PROTOCOL,
                Some(D::Oauth(_)) => INTERFACE_OAUTH,
                None => 0,
            }
        };
        hs.entry(id).or_default().insert(r.handle);
    }
    hs
}

fn export_handle(iface: u32, method: u32, enc: u32, msg: &[u8]) -> Res<Option<u64>> {
    use dispatch::*;
    use hya_native_v3_wire::rpc::decode_message as dec;
    if !INTERFACES.iter().any(|&(_, id)| id == iface) {
        return Ok(None);
    }
    Ok(match (iface, method) {
        (INTERFACE_COMMIT_OBSERVER, _)
        | (
            INTERFACE_PROTOCOL,
            PROTOCOL_DECODE_READ | PROTOCOL_RELEASE_DECODER | PROTOCOL_RELEASE_ENCODER,
        )
        | (INTERFACE_OAUTH, OAUTH_ADVANCE | OAUTH_RELEASE) => None,
        (INTERFACE_PROTOCOL, PROTOCOL_ENCODE) => dec::<wire::provider::EncodeRequest>(msg, enc)?
            .input
            .map(|i| i.handle),
        (INTERFACE_PROTOCOL, PROTOCOL_COMPACT_REQUEST) => {
            dec::<wire::provider::CompactEncodeRequest>(msg, enc)?
                .input
                .map(|i| i.handle)
        }
        _ => Some(dec::<wire::bundle::ExportRef>(msg, enc)?.handle),
    })
}

/// Export the ABI v3 entry for one `BundleAuthor` implementation.
#[macro_export]
macro_rules! export_native_bundle_v3 {
    ($bundle:ty, id = $id:literal, version = $version:expr $(,)?) => {
        #[cfg(panic = "abort")]
        compile_error!("native Rust bundles require panic unwinding for FFI isolation");
        #[unsafe(no_mangle)]
        unsafe extern "C" fn hya_v3_entry(
            host: *const $crate::__private::HostTable,
            output: *mut $crate::__private::BundleTable,
        ) -> $crate::__private::StatusCode {
            // SAFETY: the C ABI requires the host to supply live table prefixes.
            unsafe { $crate::__private::enter::<$bundle>($id, $version, host, output) }
        }
    };
}

/// # Safety
/// The host must supply ABI v3 table prefixes and guarantee their lifetimes.
pub unsafe fn enter<B: BundleAuthor>(
    id: &'static str,
    version: &'static str,
    host: *const ffi::HostTable,
    output: *mut ffi::BundleTable,
) -> ffi::StatusCode {
    unsafe {
        rt::enter_managed(id, host, output, || {
            let bundle = B::new();
            let mut desc = bundle.describe();
            desc.bundle_id = id.into();
            desc.bundle_version = version.into();
            desc.sdk = crate::SDK_VERSION.into();
            desc.encodings = vec![
                wire::Encoding::Protobuf as i32,
                wire::Encoding::Protojson as i32,
            ];
            if desc.concurrency == Concurrency::Unspecified as i32 {
                desc.concurrency = Concurrency::Serial as i32;
            }
            let (concurrency, mut router) = (desc.concurrency(), Router(HashMap::new()));
            B::route(&mut router);
            let s = Arc::new(Generation {
                exports: exported_handles(&desc),
                bundle,
                desc,
                router,
                neg: OnceLock::new(),
                neg_mu: Mutex::default(),
                released: Mutex::default(),
                conduits: Arc::new(Conduits::from_host(host)),
            });
            let (d, n) = (Arc::clone(&s), Arc::clone(&s));
            (
                Config {
                    concurrency,
                    bootstrap_encoding: ffi::ENCODING_PROTOJSON,
                    dispatch: Box::new(move |req| {
                        let s = Arc::clone(&d);
                        Box::pin(async move { Response::from(s.dispatch(req).await) })
                    }),
                },
                Some(Callbacks {
                    conduit_notify: Box::new(move |id, edge| n.conduits.notify(id, edge)),
                    release_handles: Box::new(move |hs| {
                        lock(&s.released).extend(hs);
                        s.bundle.release_handles(hs);
                    }),
                    transfer_response_slabs: true,
                }),
            )
        })
    }
}
