use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use hya_native_v3_wire::domain::SessionId;
#[cfg(test)]
use hya_native_v3_wire::rpc::FrameBatch;
use hya_native_v3_wire::{
    dispatch,
    handles::{HandleIdentity, HandleTable},
    panic::contain,
    rpc::{CallError, Method, Packet, WireMessage},
    wire,
};
use prost::Message as _;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

use super::conduit::{Conduit, Conduits, abi};
use super::payload::{Attachment, Payload, SlabAllocation, Slabs, discard, slice};
use super::rpc::{
    Call, CallOptions, EventStager, Frame, FrameCallback, HostObject, Inbound, Outbound,
    ReversePeer, lock,
};
use super::{LoadedV3, V3Failure};
use super::{control, ffi};

pub(super) fn executor() -> Result<&'static Runtime, V3Failure> {
    static RUNTIME: OnceLock<std::io::Result<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .max_blocking_threads(16)
                .thread_name("hya-native-v3")
                .build()
        })
        .as_ref()
        .map_err(|error| V3Failure::Library(format!("start ABI v3 host executor: {error}")))
}

pub(super) struct Anchor {
    pub(super) table: ffi::HostTable,
    pub(super) bundle_id: String,
    pub(super) inbound: Weak<Inbound>,
    pub(super) slabs: Arc<Slabs>,
    pub(super) conduits: Arc<Conduits>,
    handles: Arc<HandleTable<HostObject>>,
    releases: TaskTracker,
    pub(super) runtime: tokio::runtime::Handle,
    pub(super) allocating: AtomicBool,
}

impl Anchor {
    pub(super) fn guarded<T>(&self, fallback: T, f: impl FnOnce() -> T) -> T {
        contain(&self.bundle_id, f).unwrap_or_else(|message| {
            self.conduits.close_all();
            let bundle_id = self.bundle_id.clone();
            self.runtime
                .spawn_blocking(move || report_panic(&bundle_id, &message));
            fallback
        })
    }

    fn dispose_handles(&self, removed: Vec<HostObject>) {
        if !removed.is_empty() {
            let bundle_id = self.bundle_id.clone();
            self.releases.spawn_blocking_on(
                move || {
                    for value in removed {
                        if let Err(message) = contain(&bundle_id, || drop(value)) {
                            report_panic(&bundle_id, &message);
                        }
                    }
                },
                &self.runtime,
            );
        }
    }
}

pub(super) fn report_panic(bundle_id: &str, message: &str) {
    // A tracing subscriber can itself be the source of the unwind.
    let _ = contain(bundle_id, || {
        tracing::error!(bundle_id, code = ffi::STATUS_INTERNAL, "{message}");
    });
}

// SAFETY: the table is immutable and ctx points back to the boxed anchor.
// The host functions touch only immutable or synchronized state.
unsafe impl Send for Anchor {}
// SAFETY: Same invariant as Send.
unsafe impl Sync for Anchor {}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

// The pointer escapes to the library. Only a successful finish permits
// reclaiming the anchor. Failure (including handshake timeout) keeps it live.
pub(super) struct AnchorLease(NonNull<Anchor>);

// SAFETY: the referenced anchor is thread-safe and the lease is its sole
// reclamation capability.
unsafe impl Send for AnchorLease {}

impl AnchorLease {
    pub(super) fn get(&self) -> &Anchor {
        unsafe { self.0.as_ref() }
    }

    pub(super) fn reclaim(self) {
        // SAFETY: successful finish guarantees there are no native borrowers.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

impl Anchor {
    pub(super) fn open(
        bundle_id: &str,
        log: ffi::LogFn,
    ) -> Result<(AnchorLease, Arc<Inbound>, u64), V3Failure> {
        #[allow(deprecated)] // Keep the workspace MSRV.
        let generation = NEXT_GENERATION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| V3Failure::Library("ABI v3 generation IDs exhausted".into()))?;
        let slabs = Arc::new(Slabs::new(generation));
        let handles = Arc::new(HandleTable::new(generation));
        let conduits = Arc::new(Conduits::default());
        let inbound = Arc::new(Inbound::new(
            Arc::from(bundle_id),
            executor()?.handle().clone(),
            Arc::clone(&slabs),
            Arc::clone(&handles),
            Arc::clone(&conduits),
        ));
        let anchor = Box::new(Self {
            table: ffi::HostTable {
                abi_major: ffi::ABI_MAJOR,
                struct_size: size_of::<ffi::HostTable>() as u32,
                ctx: ptr::null_mut(),
                call: Some(host_call),
                cancel: Some(host_cancel),
                alloc_batch_buf: Some(alloc),
                release_batch_buf: Some(release_slab),
                conduit_open: None,
                conduit_push: None,
                conduit_drain: None,
                conduit_close: Some(abi::close),
                log: Some(log),
                grant: Some(host_grant),
                release_handles: Some(release_handles),
                release_batch_bufs: Some(release_slabs),
                invoke: Some(host_invoke),
                cancel_call: Some(host_cancel),
                conduit_open_batch: Some(abi::open_batch),
                conduit_push_batch: Some(abi::push_batch),
                conduit_drain_batch: Some(abi::drain_batch),
            },
            bundle_id: bundle_id.to_owned(),
            inbound: Arc::downgrade(&inbound),
            slabs,
            conduits,
            handles,
            releases: TaskTracker::new(),
            runtime: inbound.runtime.clone(),
            allocating: AtomicBool::new(false),
        });
        let anchor = NonNull::from(Box::leak(anchor));
        // SAFETY: only the creator can access the table before publication.
        unsafe { (*anchor.as_ptr()).table.ctx = anchor.as_ptr().cast() };
        Ok((AnchorLease(anchor), inbound, generation))
    }
}

unsafe extern "C" fn host_call(
    ctx: *mut c_void,
    header: *const ffi::CallHeader,
    complete: ffi::CompleteFn,
    user: *mut c_void,
    frame: Option<ffi::FrameFn>,
    out_cancel: *mut ffi::Cancel,
) {
    // The host chooses the call ID as its own opaque legacy token.
    unsafe {
        dispatch_host(
            ctx,
            header,
            complete,
            user,
            frame.map(FrameCallback::Legacy),
            out_cancel,
        )
    };
}

unsafe extern "C" fn host_invoke(
    ctx: *mut c_void,
    header: *const ffi::CallHeader,
    complete: ffi::CompleteFn,
    user: *mut c_void,
    frame: Option<ffi::FrameBatchFn>,
) {
    unsafe {
        dispatch_host(
            ctx,
            header,
            complete,
            user,
            frame.map(FrameCallback::Counted),
            ptr::null_mut(),
        )
    };
}

unsafe fn dispatch_host(
    ctx: *mut c_void,
    header: *const ffi::CallHeader,
    complete: ffi::CompleteFn,
    user: *mut c_void,
    frame: Option<FrameCallback>,
    out_cancel: *mut ffi::Cancel,
) {
    // SAFETY: every table callback receives its own stable anchor.
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    let header_id = || {
        if !header.is_null()
            && (unsafe { (*header).struct_size } as usize) >= ffi::CALL_HEADER_V3_0_SIZE
        {
            unsafe { (*header).call_id }
        } else {
            0
        }
    };
    let result = contain(&anchor.bundle_id, || {
        if let Some(inbound) = anchor.inbound.upgrade() {
            unsafe { inbound.invoke(header, complete, user, frame, out_cancel) };
            true
        } else {
            false
        }
    });
    let (code, message) = match result {
        Ok(true) => return,
        Ok(false) => (ffi::STATUS_UNAVAILABLE, String::new()),
        Err(message) => {
            anchor.conduits.close_all();
            (ffi::STATUS_INTERNAL, message)
        }
    };
    if !out_cancel.is_null() {
        unsafe { out_cancel.write(0) };
    }
    let id = header_id();
    if id != 0 {
        unsafe { discard((*header).attachments, &anchor.slabs) };
    }
    let status = ffi::Status {
        code,
        message: super::payload::bytes(message.as_bytes()),
        detail: super::payload::EMPTY,
    };
    unsafe { complete(user, id, &status, super::payload::EMPTY, ptr::null()) };
}

unsafe extern "C" fn host_cancel(ctx: *mut c_void, id: u64) {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    anchor.guarded((), || {
        if let Some(inbound) = anchor.inbound.upgrade() {
            inbound.cancel(id);
        }
    });
}

unsafe extern "C" fn host_grant(ctx: *mut c_void, id: u64, credits: u64) -> ffi::StatusCode {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    anchor.guarded(ffi::STATUS_INTERNAL, || {
        anchor
            .inbound
            .upgrade()
            .map_or(ffi::STATUS_NOT_FOUND, |inbound| inbound.grant(id, credits))
    })
}

unsafe extern "C" fn alloc(
    ctx: *mut c_void,
    size: usize,
    out_id: *mut ffi::Handle,
    out_ptr: *mut *mut u8,
) -> ffi::StatusCode {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    anchor.guarded(ffi::STATUS_INTERNAL, || {
        if out_id.is_null() || out_ptr.is_null() || size == 0 {
            return ffi::STATUS_INVALID_ARGUMENT;
        }
        if !anchor.allocating.load(Ordering::Acquire) {
            return ffi::STATUS_UNAVAILABLE;
        }
        let mut data = Vec::new();
        if data.try_reserve_exact(size).is_err() {
            return ffi::STATUS_RESOURCE_EXHAUSTED;
        }
        data.resize(size, 0);
        let data = SlabAllocation::new(data.into_boxed_slice());
        let ptr = data.ptr();
        let Some(id) = anchor.slabs.insert(data) else {
            return ffi::STATUS_RESOURCE_EXHAUSTED;
        };
        unsafe {
            out_id.write(id.handle_id);
            out_ptr.write(ptr);
        }
        ffi::STATUS_OK
    })
}

unsafe extern "C" fn release_slab(ctx: *mut c_void, id: ffi::Handle) {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    anchor.guarded((), || {
        anchor.slabs.remove(id);
    });
}

unsafe extern "C" fn release_slabs(ctx: *mut c_void, ids: *const ffi::Handle, len: usize) {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    anchor.guarded((), || {
        if let Some(ids) = unsafe { slice(ids, len) } {
            anchor.slabs.release(ids);
        }
    });
}

unsafe extern "C" fn release_handles(ctx: *mut c_void, ids: *const ffi::Handle, len: usize) {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    anchor.guarded((), || {
        if let Some(ids) = unsafe { slice(ids, len) } {
            anchor.dispose_handles(
                ids.iter()
                    .filter_map(|&id| anchor.handles.remove(id))
                    .collect(),
            );
        }
    });
}

/// Started typed call using the counted C invocation slots.
#[cfg(test)]
pub(crate) struct CountedCall<O> {
    call: Call,
    encoding: u32,
    client: V3Client,
    output: std::marker::PhantomData<fn() -> O>,
}

#[cfg(test)]
impl<O: WireMessage> CountedCall<O> {
    /// Grant additional item credits to this call.
    pub(crate) fn grant(&self, credits: u64) -> Result<(), CallError> {
        match self.client.grant(self.call.id(), credits) {
            ffi::STATUS_OK => Ok(()),
            code => Err(code.into()),
        }
    }

    /// Wait for all frame callbacks and decode the terminal reply.
    pub(crate) async fn wait(self) -> Result<Packet<O, Attachment>, CallError> {
        Result::<Payload, CallError>::from(self.call.wait().await)?.decode(self.encoding)
    }
}

/// A cloneable caller bound to a negotiated generation.
#[derive(Clone)]
pub(crate) struct V3Client {
    generation: u64,
    encodings: Vec<u32>,
    services: Arc<[u64]>,
    managed_services: Arc<Mutex<Option<HashSet<u64>>>>,
    pub(super) outbound: Arc<Outbound>,
}

impl V3Client {
    /// Snapshot counters for the tool conduit transport in this generation.
    #[cfg(test)]
    pub(crate) fn tool_batch_metrics(&self) -> super::tool::ToolBatchMetrics {
        self.outbound.tool_metrics.snapshot()
    }

    /// Take the host endpoint of a conduit opened by this bundle generation.
    ///
    /// # Errors
    /// Returns `CLOSED` if the ID is unavailable or `ALREADY_EXISTS` if already taken.
    pub(crate) fn take_conduit(&self, id: ffi::ConduitHandle) -> Result<Conduit, ffi::StatusCode> {
        self.outbound.conduits.take(id)
    }

    /// Call a generated bundle method on this generation.
    /// The method supplies the interface and method IDs in `options`.
    pub(crate) async fn call<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        options: CallOptions,
        request: Packet<I, Attachment>,
    ) -> Result<Packet<O, Attachment>, CallError> {
        method
            .call(options.encoding, request, |id, payload| async move {
                self.invoke(
                    CallOptions {
                        interface_id: id.interface,
                        method_id: id.method,
                        ..options
                    },
                    payload,
                    None,
                )?
                .wait()
                .await
                .into()
            })
            .await
    }

    /// Start a typed invocation with zero item credits. Frame callbacks run in
    /// order on the blocking pool before the typed terminal reply is ready.
    #[cfg(test)]
    pub(crate) fn invoke_counted<I: WireMessage, O: WireMessage, F: WireMessage>(
        &self,
        method: Method<I, O>,
        options: CallOptions,
        request: Packet<I, Attachment>,
        on_frame: impl Fn(Result<FrameBatch<F, Attachment>, CallError>) + Send + Sync + 'static,
    ) -> Result<CountedCall<O>, CallError> {
        let encoding = options.encoding;
        let call = self.invoke(
            CallOptions {
                interface_id: method.id.interface,
                method_id: method.id.method,
                ..options
            },
            request.encode(encoding)?,
            Some(Box::new(move |frame| on_frame(frame.decode(encoding)))),
        )?;
        Ok(CountedCall {
            call,
            encoding,
            client: self.clone(),
            output: std::marker::PhantomData,
        })
    }

    /// Start an invocation. Stream handlers run in order on the host's
    /// blocking pool, and can grant credit or start another call.
    pub(crate) fn invoke(
        &self,
        options: CallOptions,
        payload: Payload,
        frame: Option<Box<dyn Fn(Frame) + Send + Sync>>,
    ) -> Result<Call, ffi::StatusCode> {
        if !self.encodings.contains(&options.encoding) {
            return Err(ffi::STATUS_INVALID_ARGUMENT);
        }
        self.outbound.invoke(options, payload, frame, None, false)
    }

    /// Start a call with a host-minted token for this session's run notices.
    /// Replaces `options.context_token` and revokes it at terminal completion.
    pub(crate) fn invoke_for_session(
        &self,
        session: SessionId,
        options: CallOptions,
        payload: Payload,
        frame: Option<Box<dyn Fn(Frame) + Send + Sync>>,
    ) -> Result<Call, ffi::StatusCode> {
        if !self.encodings.contains(&options.encoding) {
            return Err(ffi::STATUS_INVALID_ARGUMENT);
        }
        self.outbound
            .invoke(options, payload, frame, Some((session, None)), false)
    }

    /// Start a tool after-hook with authority to stage extension events in its
    /// pending result transaction. The C token expires with this call.
    #[cfg(test)]
    pub(crate) fn invoke_for_staged_session(
        &self,
        session: SessionId,
        options: CallOptions,
        payload: Payload,
        stage: Arc<EventStager>,
    ) -> Result<Call, ffi::StatusCode> {
        if !self.encodings.contains(&options.encoding) {
            return Err(ffi::STATUS_INVALID_ARGUMENT);
        }
        self.outbound
            .invoke(options, payload, None, Some((session, Some(stage))), false)
    }

    /// Record whether an application-managed service needs Stop during loader teardown.
    pub(crate) fn record_service_running(&self, handle: u64, running: bool) {
        let mut managed = lock(&self.managed_services);
        let Some(services) = managed.as_mut() else {
            unreachable!("application must opt into managing service lifecycle");
        };
        if running {
            services.insert(handle);
        } else {
            services.remove(&handle);
        }
    }

    /// Build a staged request with the same token supplied in its call header.
    pub(crate) fn invoke_with_staging_token(
        &self,
        session: SessionId,
        options: CallOptions,
        stage: Arc<EventStager>,
        payload: impl FnOnce(u64) -> Result<Payload, ffi::StatusCode>,
    ) -> Result<Call, ffi::StatusCode> {
        if !self.encodings.contains(&options.encoding) {
            return Err(ffi::STATUS_INVALID_ARGUMENT);
        }
        self.outbound
            .invoke_with(options, payload, None, Some((session, Some(stage))), false)
    }

    /// Signal advisory cancellation without freeing request state.
    pub(crate) fn cancel(&self, call_id: u64) {
        self.outbound.cancel(call_id);
    }

    /// Add available item credits to one live stream.
    #[cfg(test)]
    pub(crate) fn grant(&self, call_id: u64, credits: u64) -> ffi::StatusCode {
        self.outbound.grant(call_id, credits)
    }

    /// Form the stable registry key for a bundle-exported handle.
    pub(crate) fn identity(&self, handle_id: ffi::Handle) -> HandleIdentity {
        HandleIdentity {
            bundle_generation: self.generation,
            handle_id,
        }
    }

    /// Release one handle (`&[handle]`) or a batch in its owning generation.
    /// Registered service handles are held until lifecycle teardown.
    #[cfg(test)]
    pub(crate) fn release_handles(&self, handles: &[HandleIdentity]) -> ffi::StatusCode {
        if handles
            .iter()
            .any(|key| key.bundle_generation != self.generation)
        {
            return ffi::STATUS_INVALID_ARGUMENT;
        }
        if handles
            .iter()
            .any(|key| self.services.binary_search(&key.handle_id).is_ok())
        {
            return ffi::STATUS_FAILED_PRECONDITION;
        }
        self.outbound
            .release(&handles.iter().map(|key| key.handle_id).collect::<Vec<_>>())
    }
}

/// Result of stopping one native generation.
#[derive(Clone, Debug, Default)]
pub(crate) struct ShutdownReport {
    /// Service handles whose Stop RPC failed and the returned statuses.
    pub service_errors: Vec<(HandleIdentity, ffi::StatusCode)>,
    /// Status returned by the optional native finish function.
    pub finish_status: Option<ffi::StatusCode>,
    /// Host instance handles the peer left outstanding.
    pub leaked_handles: usize,
    /// Host slab allocations the peer left outstanding.
    pub leaked_slabs: usize,
}

pub(super) struct Lifecycle {
    client: V3Client,
    runtime: tokio::runtime::Handle,
    anchor: Mutex<Option<AnchorLease>>,
    inbound: Arc<Inbound>,
    result: watch::Sender<Option<ShutdownReport>>,
    exports: Vec<u64>,
    encoding: wire::Encoding,
}

impl Lifecycle {
    pub(super) fn new(
        anchor: AnchorLease,
        inbound: Arc<Inbound>,
        table: ffi::BundleTable,
        call: ffi::CallFn,
        generation: u64,
        registrations: &[(u32, u64)],
        negotiation: &wire::handshake::NegotiateRequest,
    ) -> Arc<Self> {
        let mut exports = HashSet::new();
        let mut services = HashSet::new();
        for &(interface, handle) in registrations {
            exports.insert(handle);
            if interface == dispatch::INTERFACE_SERVICE {
                services.insert(handle);
            }
        }
        let mut exports = exports.into_iter().collect::<Vec<_>>();
        exports.sort_unstable();
        let mut services = services.into_iter().collect::<Vec<_>>();
        services.sort_unstable();
        Arc::new(Self {
            client: V3Client {
                generation,
                services: services.into(),
                managed_services: Arc::default(),
                encodings: negotiation
                    .encodings
                    .iter()
                    .map(|&encoding| encoding as u32)
                    .collect(),
                outbound: Arc::new(Outbound::new(table, call, &inbound)),
            },
            runtime: inbound.runtime.clone(),
            anchor: Mutex::new(Some(anchor)),
            inbound,
            result: watch::channel(None).0,
            exports,
            encoding: negotiation.encoding(),
        })
    }

    pub(super) fn reverse_peer(&self, registrations: &[(u32, u64)]) -> ReversePeer {
        ReversePeer {
            outbound: Arc::downgrade(&self.client.outbound),
            exports: Arc::from(registrations),
            runtime: self.runtime.clone(),
        }
    }

    fn start(self: &Arc<Self>) {
        let Some(anchor) = lock(&self.anchor).take() else {
            return;
        };
        self.client.outbound.close();
        anchor.get().conduits.close_all();
        let generation = Arc::clone(self);
        self.runtime
            .spawn(control::RUN.scope(control::current_run(), generation.drain(anchor)));
    }

    async fn drain(self: Arc<Self>, anchor: AnchorLease) {
        // Close job admission and wait for the host to reap supervised children.
        self.inbound.controls.drain_jobs().await;
        self.inbound.close();
        self.client.outbound.drained().await;
        self.inbound.drained().await;
        anchor.get().conduits.drained().await;

        let mut report = ShutdownReport::default();
        let managed = lock(&self.client.managed_services).clone();
        for &handle in self.client.services.iter() {
            if managed
                .as_ref()
                .is_some_and(|services| !services.contains(&handle))
            {
                continue;
            }
            let request = wire::bundle::StopRequest {
                handle,
                cause: None,
            };
            let message = if self.encoding == wire::Encoding::Protobuf {
                Ok(request.encode_to_vec())
            } else {
                serde_json::to_vec(&request)
            };
            let status = match message {
                Ok(message) => {
                    let call = self.client.outbound.invoke(
                        CallOptions {
                            interface_id: dispatch::INTERFACE_SERVICE,
                            method_id: dispatch::SERVICE_STOP,
                            encoding: self.encoding as u32,
                            deadline_mono_ns: 0,
                            budget_ns: 0,
                            context_token: 0,
                        },
                        Payload {
                            message,
                            attachments: Vec::new(),
                        },
                        None,
                        None,
                        true,
                    );
                    match call {
                        Ok(call) => call.wait().await.code,
                        Err(code) => code,
                    }
                }
                Err(_) => ffi::STATUS_INTERNAL,
            };
            if status != ffi::STATUS_OK {
                report
                    .service_errors
                    .push((self.client.identity(handle), status));
            }
        }
        self.client.outbound.drained().await;
        anchor.get().allocating.store(false, Ordering::Release);
        self.inbound.clear_dispatch();
        if report.service_errors.is_empty() {
            self.client.outbound.release_for_teardown(&self.exports);
            report.finish_status = self.client.outbound.finish(&self.runtime).await;
        } else {
            self.client.outbound.disable();
        }
        if report.finish_status == Some(ffi::STATUS_INTERNAL) {
            report_panic(&anchor.get().bundle_id, "bundle finish returned INTERNAL");
        }
        if report.finish_status == Some(ffi::STATUS_OK) {
            let anchor_ref = anchor.get();
            let removed = anchor_ref.handles.drain();
            report.leaked_handles = removed.len();
            anchor_ref.dispose_handles(removed.into_values().collect());
            anchor_ref.releases.close();
            anchor_ref.releases.wait().await;
            report.leaked_slabs = anchor.get().slabs.reclaim();
            anchor.reclaim();
        } else {
            // Prefix-only or failed peers have not acknowledged that they
            // stopped using the table and their outstanding resources.
            report.leaked_handles = anchor.get().handles.outstanding();
            report.leaked_slabs = anchor.get().slabs.outstanding();
        }
        self.result.send_replace(Some(report));
    }
}

impl LoadedV3 {
    /// Obtain a client for this generation. Calls are refused after shutdown starts.
    pub(crate) fn client(&self) -> V3Client {
        self.lifecycle.client.clone()
    }

    /// Delegate service lifecycle to the application (also used by read-only
    /// hosts that negotiate exports without ever starting services).
    pub(crate) fn manage_services_externally(&self) {
        *lock(&self.lifecycle.client.managed_services) = Some(HashSet::new());
    }

    /// Stop admission, cancel and drain both directions, stop exported services,
    /// and release generation-owned resources. Concurrent callers share the
    /// same drain. Dropping the waiter does not interrupt shutdown.
    pub(crate) async fn shutdown(&self) -> ShutdownReport {
        let mut result = self.lifecycle.result.subscribe();
        self.lifecycle.start();
        // The lifecycle retains the sender while shutdown holds &self.
        let _ = result.wait_for(Option::is_some).await;
        result.borrow().clone().unwrap_or_default()
    }
}

impl Drop for LoadedV3 {
    fn drop(&mut self) {
        self.lifecycle.start();
    }
}
