use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use hya_native_v3_wire::bundle_runtime::{self as runtime, Callbacks, Config, Request, Response};
use hya_native_v3_wire::ffi;
use hya_native_v3_wire::rpc::{Encoded, MethodId};
use tokio_util::sync::CancellationToken;

use crate::conduit::{Conduit, ConduitConfig, Conduits};
use crate::wire::handshake::{Concurrency, DescribeResponse, NegotiateRequest};
use crate::{AttachmentData, CallError, Method, Packet, WireMessage, dispatch, wire};

pub(crate) type Result<T> = std::result::Result<T, CallError>;
pub(crate) type FutureReply<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
type DispatchReply = Encoded<AttachmentData>;

pub(crate) fn error(code: u32, message: impl Into<String>) -> CallError {
    CallError {
        code,
        message: message.into(),
        detail: Vec::new(),
    }
}

/// A generation's authoring entry point. Implement generated handler traits for
/// the interfaces registered in the router.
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
    fn negotiate(&self, _context: &NegotiateContext) -> Result<()> {
        Ok(())
    }
    /// Notification that the host released one or more exported handles.
    fn release_handles(&self, _handles: &[u64]) {}
}

/// Negotiated host control-plane information for this generation.
pub type NegotiateContext = NegotiateRequest;

/// A typed client whose authority is bounded by the enclosing bundle call.
#[derive(Clone, Copy)]
pub struct HostRuntime<'a> {
    pub(crate) context: &'a CallContext<'a>,
}

impl HostRuntime<'_> {
    /// Invoke any generated host RPC using the current call's authority.
    pub async fn call<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        request: Packet<I, AttachmentData>,
    ) -> Result<Packet<O, AttachmentData>> {
        let call = self.context;
        let encoding = call.header.encoding;
        let reply = method
            .call(encoding, request, |id, packet| call.reverse(id, packet))
            .await?;
        Ok(reply)
    }

    /// Configure the host-native stream governor's depth-tier policy.
    pub async fn configure_stream_governor(
        &self,
        policy: wire::host::ConfigureRequest,
    ) -> Result<()> {
        self.call(
            dispatch::host::stream_governor::CONFIGURE,
            Packet::new(policy),
        )
        .await?;
        Ok(())
    }

    /// Release one or more unused prepared event grants and other host handles.
    pub fn release_handles(&self, handles: &[u64]) {
        match self.context.transport {
            Transport::Native { conduits, .. } => conduits.release_handles(handles),
            Transport::Test(host) => host.release_handles(handles),
        }
    }
}

pub(crate) enum Transport<'a> {
    Native {
        host: runtime::Host,
        conduits: &'a Arc<Conduits>,
    },
    Test(&'a crate::test_host::TestHost),
}

/// Call lifetime, cancellation, inherited budget, and typed reverse client.
pub struct CallContext<'a> {
    pub(crate) header: runtime::Context,
    pub(crate) transport: Transport<'a>,
    pub(crate) grants: &'a [wire::handshake::InterfaceGrant],
    pub(crate) cancellation: CancellationToken,
    pub(crate) staging_token: u64,
    pub(crate) may_start_service: bool,
}

impl<'a> CallContext<'a> {
    /// Host reverse interfaces.
    pub fn host(&'a self) -> HostRuntime<'a> {
        HostRuntime { context: self }
    }
    /// Encoding selected for this call and its conduit records.
    pub fn encoding(&self) -> wire::Encoding {
        if self.header.encoding == ffi::ENCODING_PROTOBUF {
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
            .any(|grant| grant.interface_id == interface && grant.revision >= revision)
    }
    /// Open a scoped conduit. Hand its ID to the peer over a control RPC.
    pub fn open_conduit(&self, config: ConduitConfig) -> Result<Conduit<'_>> {
        match self.transport {
            Transport::Native { conduits, .. } => conduits.open(self.header.context_token, config),
            Transport::Test(host) => host.open_conduit(config),
        }
    }
    /// Bind a conduit returned by the peer or supplied by negotiation.
    pub fn conduit(&self, id: u64) -> Result<Conduit<'_>> {
        match self.transport {
            Transport::Native { conduits, .. } => Ok(conduits.bind(id)),
            Transport::Test(host) => host.conduit(id),
        }
    }

    /// Start generation-owned work from `Service.Start`. Save the returned
    /// task and stop it from `Service.Stop`. The worker receives fresh
    /// cancellation and generation-level reverse authority.
    pub fn spawn_service(
        &self,
        work: impl for<'task> FnOnce(&'task CallContext<'task>) -> FutureReply<'task, ()>
        + Send
        + 'static,
    ) -> Result<ServiceTask> {
        if !self.may_start_service {
            return Err(ffi::STATUS_FAILED_PRECONDITION.into());
        }
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|err| error(ffi::STATUS_FAILED_PRECONDITION, err.to_string()))?;
        let cancellation = CancellationToken::new();
        let worker_cancel = cancellation.clone();
        let grants = self.grants.to_vec();
        let header = runtime::Context {
            encoding: self.header.encoding,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: 0,
        };
        let worker = match self.transport {
            Transport::Native { host, conduits } => {
                let conduits = Arc::clone(conduits);
                runtime.spawn(async move {
                    let ctx = CallContext {
                        header,
                        transport: Transport::Native {
                            host,
                            conduits: &conduits,
                        },
                        grants: &grants,
                        cancellation: worker_cancel,
                        staging_token: 0,
                        may_start_service: false,
                    };
                    service_work(&ctx, work).await
                })
            }
            Transport::Test(host) => {
                let host = host.clone();
                runtime.spawn(async move {
                    let ctx = CallContext {
                        header,
                        transport: Transport::Test(&host),
                        grants: &grants,
                        cancellation: worker_cancel,
                        staging_token: 0,
                        may_start_service: false,
                    };
                    service_work(&ctx, work).await
                })
            }
        };
        Ok(ServiceTask {
            cancellation,
            worker,
        })
    }

    async fn reverse(&self, id: MethodId, packet: DispatchReply) -> Result<DispatchReply> {
        if !self.has_interface(id.interface, id.since) {
            return Err(ffi::STATUS_UNIMPLEMENTED.into());
        }
        match self.transport {
            // SAFETY: the call context cannot escape dispatch; tool contexts are
            // kept live by their host until a terminal conduit record arrives.
            Transport::Native { host, .. } => unsafe {
                host.call_packet(self.header, id.interface, id.method, packet)
                    .await
                    .into()
            },
            Transport::Test(host) => host.dispatch(self, id, packet).await,
        }
    }
}

async fn service_work<'a>(
    ctx: &'a CallContext<'a>,
    work: impl FnOnce(&'a CallContext<'a>) -> FutureReply<'a, ()>,
) -> Result<()> {
    hya_native_v3_wire::panic::contain_future("native service", async { work(ctx).await })
        .await
        .map_err(|message| error(ffi::STATUS_INTERNAL, message))?
}

/// A service worker scoped to its SDK executor. Dropping the owner aborts it.
pub struct ServiceTask {
    cancellation: CancellationToken,
    worker: tokio::task::JoinHandle<Result<()>>,
}

impl ServiceTask {
    /// Whether the worker has finished.
    pub fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }

    /// Request cancellation and wait for the worker to relinquish its host calls.
    pub async fn stop(mut self) -> Result<()> {
        self.cancellation.cancel();
        (&mut self.worker)
            .await
            .map_err(|err| error(ffi::STATUS_INTERNAL, err.to_string()))?
    }
}

impl Drop for ServiceTask {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

type Route<B> = dyn for<'a, 'call> Fn(
        &'a B,
        &'a CallContext<'a>,
        &'a mut Request<'call>,
        DispatchReply,
    ) -> FutureReply<'a, DispatchReply>
    + Send
    + Sync;

/// Map generated interfaces to their bundle handlers.
pub struct Router<B> {
    routes: HashMap<u32, Box<Route<B>>>,
}

impl<B> Router<B> {
    /// Register a generated service or a bundle-private interface.
    #[doc(hidden)]
    pub fn register(
        &mut self,
        id: u32,
        dispatch: impl for<'a, 'call> Fn(
            &'a B,
            &'a CallContext<'a>,
            &'a mut Request<'call>,
            DispatchReply,
        ) -> FutureReply<'a, DispatchReply>
        + Send
        + Sync
        + 'static,
    ) {
        assert!(
            self.routes.insert(id, Box::new(dispatch)).is_none(),
            "duplicate interface {id}"
        );
    }
}

/// Register a generated handler trait implemented by the bundle.
///
/// `contract` is a generated service module in [crate::dispatch].
#[macro_export]
macro_rules! register_interface {
    ($router:expr, $contract:path) => {{
        use $contract as contract;
        $router.register(contract::ID, |bundle, context, request, packet| {
            let method = request.method;
            let encoding = request.context.encoding;
            Box::pin(contract::dispatch(
                bundle,
                context,
                contract::REVISION,
                method,
                encoding,
                packet,
            ))
        });
    }};
}

struct Generation<B> {
    bundle: B,
    description: DescribeResponse,
    negotiation: OnceLock<NegotiateRequest>,
    negotiating: Mutex<()>,
    released: Mutex<HashSet<u64>>,
    exports: HashMap<u32, HashSet<u64>>,
    router: Router<B>,
    conduits: Arc<Conduits>,
}

impl<B: BundleAuthor> Generation<B> {
    async fn dispatch(&self, mut request: Request<'_>) -> Result<DispatchReply> {
        let encoding = request.context.encoding;
        let packet = request.take_packet();
        if request.interface == dispatch::INTERFACE_HANDSHAKE {
            return match request.method {
                dispatch::HANDSHAKE_DESCRIBE => {
                    packet.decode::<wire::Empty>(encoding)?;
                    Packet::new(self.description.clone()).encode(encoding)
                }
                dispatch::HANDSHAKE_NEGOTIATE => {
                    let negotiation = packet.decode::<NegotiateRequest>(encoding)?.message;
                    let _guard = crate::lock(&self.negotiating);
                    self.negotiate(negotiation)?;
                    Packet::new(wire::Empty {}).encode(encoding)
                }
                _ => Err(ffi::STATUS_UNIMPLEMENTED.into()),
            };
        }
        let negotiation = self
            .negotiation
            .get()
            .ok_or(ffi::STATUS_FAILED_PRECONDITION)?;
        if !negotiation.encodings.contains(&(encoding as i32)) {
            return Err(ffi::STATUS_INVALID_ARGUMENT.into());
        }
        let route = self
            .router
            .routes
            .get(&request.interface)
            .ok_or(ffi::STATUS_UNIMPLEMENTED)?;
        if let Some(handles) = self.exports.get(&request.interface)
            && let Some(handle) =
                export_handle(request.interface, request.method, encoding, &packet.message)?
            && (!handles.contains(&handle) || crate::lock(&self.released).contains(&handle))
        {
            return Err(ffi::STATUS_NOT_FOUND.into());
        }
        let context = CallContext {
            header: request.context,
            transport: Transport::Native {
                host: request.host(),
                conduits: &self.conduits,
            },
            grants: &negotiation.granted,
            cancellation: request.cancellation().clone(),
            staging_token: 0,
            may_start_service: request.interface == dispatch::INTERFACE_SERVICE
                && request.method == dispatch::SERVICE_START,
        };
        route(&self.bundle, &context, &mut request, packet).await
    }

    fn negotiate(&self, request: NegotiateRequest) -> Result<()> {
        if self.negotiation.get().is_some() {
            return Err(ffi::STATUS_ALREADY_EXISTS.into());
        }
        if !request.encodings.contains(&request.encoding)
            || request
                .encodings
                .iter()
                .any(|encoding| !self.description.encodings.contains(encoding))
        {
            return Err(ffi::STATUS_FAILED_PRECONDITION.into());
        }
        for requirement in &self.description.requires {
            if !request.granted.iter().any(|grant| {
                grant.interface == requirement.interface
                    && grant.revision >= requirement.min_revision
            }) {
                return Err(error(
                    ffi::STATUS_FAILED_PRECONDITION,
                    format!("missing {}", requirement.interface),
                ));
            }
        }
        self.bundle.negotiate(&request)?;
        self.negotiation
            .set(request)
            .map_err(|_| ffi::STATUS_ALREADY_EXISTS.into())
    }
}

fn exported_handles(description: &DescribeResponse) -> HashMap<u32, HashSet<u64>> {
    use dispatch::*;
    use wire::handshake::registration::Descriptor;
    let mut handles = HashMap::<_, HashSet<_>>::new();
    for export in &description.exports {
        let id = if export.interface_id == 0 {
            INTERFACES
                .iter()
                .find_map(|(name, id)| (*name == export.interface).then_some(*id))
                .unwrap_or(0)
        } else {
            export.interface_id
        };
        handles.entry(id).or_default().insert(export.handle);
    }
    for registration in &description.registrations {
        let id = if registration.interface_id == 0 {
            match registration.descriptor {
                Some(Descriptor::Hook(_)) => INTERFACE_HOOK,
                Some(Descriptor::Api(_)) => INTERFACE_BUNDLE_API,
                Some(Descriptor::Uri(_)) => INTERFACE_URI_HANDLER,
                Some(Descriptor::Reducer(_)) => INTERFACE_REDUCER,
                Some(Descriptor::Tool(_)) => INTERFACE_TOOL,
                Some(Descriptor::Protocol(_)) => INTERFACE_PROTOCOL,
                Some(Descriptor::Oauth(_)) => INTERFACE_OAUTH,
                None => 0,
            }
        } else {
            registration.interface_id
        };
        handles.entry(id).or_default().insert(registration.handle);
    }
    handles
}

fn export_handle(
    interface: u32,
    method: u32,
    encoding: u32,
    message: &[u8],
) -> Result<Option<u64>> {
    use dispatch::*;
    use hya_native_v3_wire::rpc::decode_message;
    if !INTERFACES.iter().any(|(_, id)| *id == interface) {
        return Ok(None);
    }
    let handle = match (interface, method) {
        (INTERFACE_COMMIT_OBSERVER, _)
        | (
            INTERFACE_PROTOCOL,
            PROTOCOL_DECODE_READ | PROTOCOL_RELEASE_DECODER | PROTOCOL_RELEASE_ENCODER,
        )
        | (INTERFACE_OAUTH, OAUTH_ADVANCE | OAUTH_RELEASE) => None,
        (INTERFACE_PROTOCOL, PROTOCOL_ENCODE) => {
            decode_message::<wire::provider::EncodeRequest>(message, encoding)?
                .input
                .map(|input| input.handle)
        }
        (INTERFACE_PROTOCOL, PROTOCOL_COMPACT_REQUEST) => {
            decode_message::<wire::provider::CompactEncodeRequest>(message, encoding)?
                .input
                .map(|input| input.handle)
        }
        _ => Some(decode_message::<wire::bundle::ExportRef>(message, encoding)?.handle),
    };
    Ok(handle)
}

/// Export the ABI v3 entry for one `BundleAuthor` implementation.
/// The bundle ID and version are the values in the prepared manifest.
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
        runtime::enter_managed(id, host, output, || {
            let bundle = B::new();
            let mut description = bundle.describe();
            description.bundle_id = id.into();
            description.bundle_version = version.into();
            description.sdk = crate::SDK_VERSION.into();
            description.encodings = vec![
                wire::Encoding::Protobuf as i32,
                wire::Encoding::Protojson as i32,
            ];
            if description.concurrency == Concurrency::Unspecified as i32 {
                description.concurrency = Concurrency::Serial as i32;
            }
            let concurrency = description.concurrency();
            let mut router = Router {
                routes: HashMap::new(),
            };
            B::route(&mut router);
            let state = Arc::new(Generation {
                bundle,
                exports: exported_handles(&description),
                description,
                router,
                negotiation: OnceLock::new(),
                negotiating: Mutex::default(),
                released: Mutex::default(),
                conduits: Arc::new(Conduits::from_host(host)),
            });
            let dispatch = Arc::clone(&state);
            let notify = Arc::clone(&state);
            (
                Config {
                    concurrency,
                    bootstrap_encoding: ffi::ENCODING_PROTOJSON,
                    dispatch: Box::new(move |request| {
                        let state = Arc::clone(&dispatch);
                        Box::pin(async move { Response::from(state.dispatch(request).await) })
                    }),
                },
                Some(Callbacks {
                    conduit_notify: Box::new(move |id, edge| notify.conduits.notify(id, edge)),
                    release_handles: Box::new(move |handles| {
                        crate::lock(&state.released).extend(handles);
                        state.bundle.release_handles(handles);
                    }),
                    transfer_response_slabs: true,
                }),
            )
        })
    }
}
