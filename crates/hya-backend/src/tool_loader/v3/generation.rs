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
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

use super::conduit::{Conduit, Conduits, abi};
use super::payload::{Attachment, Payload, SlabAllocation, Slabs, discard, slice};
use super::rpc::{
    Call, CallOptions, EventStager, Frame, FrameCallback, HostObject, Inbound, Outbound,
    ReversePeer, call_opts, lock, next_call_id,
};
use super::{LoadedV3, V3Failure, control, ffi};

pub(super) fn executor() -> Result<&'static Runtime, V3Failure> {
    static RUNTIME: OnceLock<std::io::Result<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            let workers = std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(2)
                .clamp(1, 2);
            Builder::new_multi_thread()
                .enable_all()
                .worker_threads(workers)
                .max_blocking_threads(8)
                .thread_name("hya-native-v3")
                .build()
        })
        .as_ref()
        .map_err(|e| V3Failure::Library(format!("start ABI v3 host executor: {e}")))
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

// SAFETY: table is immutable; ctx points to boxed Anchor with synchronized state.
unsafe impl Send for Anchor {}
unsafe impl Sync for Anchor {}

impl Anchor {
    pub(super) fn guarded<T>(&self, fallback: T, f: impl FnOnce() -> T) -> T {
        contain(&self.bundle_id, f).unwrap_or_else(|msg| {
            self.conduits.close_all();
            let id = self.bundle_id.clone();
            self.runtime.spawn_blocking(move || report_panic(&id, &msg));
            fallback
        })
    }

    fn dispose_handles(&self, removed: Vec<HostObject>) {
        if !removed.is_empty() {
            let id = self.bundle_id.clone();
            self.releases.spawn_blocking_on(
                move || {
                    for v in removed {
                        if let Err(m) = contain(&id, || drop(v)) {
                            report_panic(&id, &m);
                        }
                    }
                },
                &self.runtime,
            );
        }
    }

    pub(super) fn open(
        bundle_id: &str,
        log: ffi::LogFn,
    ) -> Result<(AnchorLease, Arc<Inbound>, u64), V3Failure> {
        static NEXT_GEN: AtomicU64 = AtomicU64::new(1);
        #[allow(deprecated)]
        let gen_id = NEXT_GEN
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| V3Failure::Library("ABI v3 generation IDs exhausted".into()))?;
        let (slabs, handles, conduits) = (
            Arc::new(Slabs::new(gen_id)),
            Arc::new(HandleTable::new(gen_id)),
            Arc::new(Conduits::default()),
        );
        let inbound = Arc::new(Inbound::new(
            Arc::from(bundle_id),
            executor()?.handle().clone(),
            Arc::clone(&slabs),
            Arc::clone(&handles),
            Arc::clone(&conduits),
        ));
        let anchor = NonNull::from(Box::leak(Box::new(Self {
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
        })));
        unsafe { (*anchor.as_ptr()).table.ctx = anchor.as_ptr().cast() };
        Ok((AnchorLease(anchor), inbound, gen_id))
    }
}

pub(super) fn report_panic(bundle_id: &str, message: &str) {
    let _ = contain(bundle_id, || {
        tracing::error!(bundle_id, code = ffi::STATUS_INTERNAL, "{message}")
    });
}

pub(super) struct AnchorLease(NonNull<Anchor>);
unsafe impl Send for AnchorLease {}

impl AnchorLease {
    pub(super) fn get(&self) -> &Anchor {
        unsafe { self.0.as_ref() }
    }
    pub(super) fn reclaim(self) {
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

unsafe extern "C" fn host_call(
    ctx: *mut c_void,
    h: *const ffi::CallHeader,
    cb: ffi::CompleteFn,
    user: *mut c_void,
    f: Option<ffi::FrameFn>,
    out_c: *mut ffi::Cancel,
) {
    unsafe { dispatch_host(ctx, h, cb, user, f.map(FrameCallback::Legacy), out_c) };
}

unsafe extern "C" fn host_invoke(
    ctx: *mut c_void,
    h: *const ffi::CallHeader,
    cb: ffi::CompleteFn,
    user: *mut c_void,
    f: Option<ffi::FrameBatchFn>,
) {
    unsafe {
        dispatch_host(
            ctx,
            h,
            cb,
            user,
            f.map(FrameCallback::Counted),
            ptr::null_mut(),
        )
    };
}

unsafe fn dispatch_host(
    ctx: *mut c_void,
    h: *const ffi::CallHeader,
    cb: ffi::CompleteFn,
    user: *mut c_void,
    f: Option<FrameCallback>,
    out_c: *mut ffi::Cancel,
) {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    let (code, msg) = match contain(&anchor.bundle_id, || {
        anchor
            .inbound
            .upgrade()
            .map(|inb| unsafe { inb.invoke(h, cb, user, f, out_c) })
            .is_some()
    }) {
        Ok(true) => return,
        Ok(false) => (ffi::STATUS_UNAVAILABLE, String::new()),
        Err(m) => {
            anchor.conduits.close_all();
            (ffi::STATUS_INTERNAL, m)
        }
    };
    if !out_c.is_null() {
        unsafe { out_c.write(0) };
    }
    let id = if !h.is_null() && (unsafe { (*h).struct_size } as usize) >= ffi::CALL_HEADER_V3_0_SIZE
    {
        unsafe { (*h).call_id }
    } else {
        0
    };
    if id != 0 {
        unsafe { discard((*h).attachments, &anchor.slabs) };
    }
    let st = ffi::Status {
        code,
        message: super::payload::bytes(msg.as_bytes()),
        detail: super::payload::EMPTY,
    };
    unsafe { cb(user, id, &st, super::payload::EMPTY, ptr::null()) };
}

macro_rules! anchor_fn {
    ($vis:vis $name:ident($a:ident $(, $arg:ident: $ty:ty)*) -> $ret:ty = $fb:expr; $body:expr) => {
        $vis unsafe extern "C" fn $name(ctx: *mut c_void, $($arg: $ty),*) -> $ret {
            let $a = unsafe { &*ctx.cast::<Anchor>() };
            $a.guarded($fb, || $body)
        }
    };
}
pub(super) use anchor_fn;

anchor_fn!(host_cancel(a, id: u64) -> () = (); if let Some(inb) = a.inbound.upgrade() { inb.cancel(id); });
anchor_fn!(host_grant(a, id: u64, credits: u64) -> ffi::StatusCode = ffi::STATUS_INTERNAL; a.inbound.upgrade().map_or(ffi::STATUS_NOT_FOUND, |inb| inb.grant(id, credits)));
anchor_fn!(release_slab(a, id: ffi::Handle) -> () = (); { a.slabs.remove(id); });
anchor_fn!(release_slabs(a, ids: *const ffi::Handle, len: usize) -> () = (); if let Some(ids) = unsafe { slice(ids, len) } { a.slabs.release(ids); });
anchor_fn!(release_handles(a, ids: *const ffi::Handle, len: usize) -> () = (); if let Some(ids) = unsafe { slice(ids, len) } { a.dispose_handles(ids.iter().filter_map(|&id| a.handles.remove(id)).collect()); });
anchor_fn!(alloc(a, size: usize, out_id: *mut ffi::Handle, out_ptr: *mut *mut u8) -> ffi::StatusCode = ffi::STATUS_INTERNAL; {
    if out_id.is_null() || out_ptr.is_null() || size == 0 { return ffi::STATUS_INVALID_ARGUMENT; }
    if !a.allocating.load(Ordering::Acquire) { return ffi::STATUS_UNAVAILABLE; }
    let mut data = Vec::new();
    if data.try_reserve_exact(size).is_err() { return ffi::STATUS_RESOURCE_EXHAUSTED; }
    data.resize(size, 0);
    let slab = SlabAllocation::new(data.into_boxed_slice());
    let ptr = slab.ptr();
    let Some(id) = a.slabs.insert(slab) else { return ffi::STATUS_RESOURCE_EXHAUSTED };
    unsafe { out_id.write(id.handle_id); out_ptr.write(ptr); }
    ffi::STATUS_OK
});

#[cfg(test)]
pub(crate) struct CountedCall<O> {
    call: Call,
    encoding: u32,
    client: V3Client,
    output: std::marker::PhantomData<fn() -> O>,
}

#[cfg(test)]
impl<O: WireMessage> CountedCall<O> {
    pub(crate) fn grant(&self, credits: u64) -> Result<(), CallError> {
        match self.client.grant(self.call.id(), credits) {
            ffi::STATUS_OK => Ok(()),
            code => Err(code.into()),
        }
    }
    pub(crate) async fn wait(self) -> Result<Packet<O, Attachment>, CallError> {
        Result::<Payload, CallError>::from(self.call.wait().await)?.decode(self.encoding)
    }
}

/// A cloneable caller bound to a negotiated generation.
#[derive(Clone)]
pub struct V3Client {
    generation: u64,
    encodings: Vec<u32>,
    services: Arc<[u64]>,
    managed_services: Arc<Mutex<Option<HashSet<u64>>>>,
    pub(super) outbound: Arc<Outbound>,
}

impl V3Client {
    /// Snapshot counters for the tool conduit transport in this generation.
    pub fn tool_batch_metrics(&self) -> super::exports::ToolBatchMetrics {
        self.outbound.tool_metrics.snapshot()
    }
    /// Take the host endpoint of a conduit opened by this bundle generation.
    pub fn take_conduit(&self, id: ffi::ConduitHandle) -> Result<Conduit, ffi::StatusCode> {
        self.outbound.conduits.take(id)
    }
    fn check_encoding(&self, encoding: u32) -> Result<(), ffi::StatusCode> {
        self.encodings
            .contains(&encoding)
            .then_some(())
            .ok_or(ffi::STATUS_INVALID_ARGUMENT)
    }
    pub(crate) async fn call<I: WireMessage, O: WireMessage>(
        &self,
        m: Method<I, O>,
        opts: CallOptions,
        req: Packet<I, Attachment>,
    ) -> Result<Packet<O, Attachment>, CallError> {
        m.call(opts.encoding, req, |id, payload| async move {
            self.invoke(
                CallOptions {
                    interface_id: id.interface,
                    method_id: id.method,
                    ..opts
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
    #[cfg(test)]
    pub(crate) fn invoke_counted<I: WireMessage, O: WireMessage, F: WireMessage>(
        &self,
        m: Method<I, O>,
        opts: CallOptions,
        req: Packet<I, Attachment>,
        on_frame: impl Fn(Result<FrameBatch<F, Attachment>, CallError>) + Send + Sync + 'static,
    ) -> Result<CountedCall<O>, CallError> {
        let enc = opts.encoding;
        let call = self.invoke(
            CallOptions {
                interface_id: m.id.interface,
                method_id: m.id.method,
                ..opts
            },
            req.encode(enc)?,
            Some(Box::new(move |f| on_frame(f.decode(enc)))),
        )?;
        Ok(CountedCall {
            call,
            encoding: enc,
            client: self.clone(),
            output: std::marker::PhantomData,
        })
    }
    /// Start an invocation.
    pub fn invoke(
        &self,
        opts: CallOptions,
        payload: Payload,
        frame: Option<Box<dyn Fn(Frame) + Send + Sync>>,
    ) -> Result<Call, ffi::StatusCode> {
        self.check_encoding(opts.encoding)?;
        self.outbound.invoke(opts, payload, frame, None, false)
    }
    /// Start a call with a host-minted token for this session's run notices.
    pub fn invoke_for_session(
        &self,
        session: SessionId,
        opts: CallOptions,
        payload: Payload,
        frame: Option<Box<dyn Fn(Frame) + Send + Sync>>,
    ) -> Result<Call, ffi::StatusCode> {
        self.check_encoding(opts.encoding)?;
        self.outbound
            .invoke(opts, payload, frame, Some(session), false)
    }
    /// Record whether an application-managed service needs Stop during loader teardown.
    pub fn record_service_running(&self, handle: u64, running: bool) {
        let mut managed = lock(&self.managed_services);
        let Some(services) = managed.as_mut() else {
            unreachable!("application must opt into managing service lifecycle")
        };
        if running {
            services.insert(handle);
        } else {
            services.remove(&handle);
        }
    }
    /// Build a staged request with the same token supplied in its call header.
    pub fn invoke_with_staging_token(
        &self,
        session: SessionId,
        opts: CallOptions,
        stage: Arc<EventStager>,
        payload: impl FnOnce(u64) -> Result<Payload, ffi::StatusCode>,
    ) -> Result<Call, ffi::StatusCode> {
        self.check_encoding(opts.encoding)?;
        let id = next_call_id().ok_or(ffi::STATUS_RESOURCE_EXHAUSTED)?;
        let scope = control::Scope {
            session: Some(session),
            stage: Some(stage),
            ..Default::default()
        };
        self.outbound
            .invoke_scoped(id, opts, payload(id)?, None, Some(scope), false)
    }
    /// Signal advisory cancellation without freeing request state.
    pub fn cancel(&self, call_id: u64) {
        self.outbound.cancel(call_id);
    }
    #[cfg(test)]
    pub(crate) fn grant(&self, call_id: u64, credits: u64) -> ffi::StatusCode {
        self.outbound.grant(call_id, credits)
    }
    pub(crate) fn identity(&self, handle_id: ffi::Handle) -> HandleIdentity {
        HandleIdentity {
            bundle_generation: self.generation,
            handle_id,
        }
    }
    #[cfg(test)]
    pub(crate) fn release_handles(&self, handles: &[HandleIdentity]) -> ffi::StatusCode {
        if handles
            .iter()
            .any(|k| k.bundle_generation != self.generation)
        {
            return ffi::STATUS_INVALID_ARGUMENT;
        }
        if handles
            .iter()
            .any(|k| self.services.binary_search(&k.handle_id).is_ok())
        {
            return ffi::STATUS_FAILED_PRECONDITION;
        }
        self.outbound
            .release(&handles.iter().map(|k| k.handle_id).collect::<Vec<_>>())
    }
}

/// Result of stopping one native generation.
#[derive(Clone, Debug, Default)]
pub struct ShutdownReport {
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
        regs: &[(u32, u64)],
        neg: &wire::handshake::NegotiateRequest,
    ) -> Arc<Self> {
        let mut exports: Vec<u64> = regs.iter().map(|&(_, h)| h).collect();
        exports.sort_unstable();
        exports.dedup();
        let mut services: Vec<u64> = regs
            .iter()
            .filter(|&&(i, _)| i == dispatch::INTERFACE_SERVICE)
            .map(|&(_, h)| h)
            .collect();
        services.sort_unstable();
        services.dedup();
        Arc::new(Self {
            client: V3Client {
                generation,
                services: services.into(),
                managed_services: Arc::default(),
                encodings: neg.encodings.iter().map(|&e| e as u32).collect(),
                outbound: Arc::new(Outbound::new(table, call, &inbound)),
            },
            runtime: inbound.runtime.clone(),
            anchor: Mutex::new(Some(anchor)),
            inbound,
            result: watch::channel(None).0,
            exports,
            encoding: neg.encoding(),
        })
    }

    pub(super) fn reverse_peer(&self, regs: &[(u32, u64)]) -> ReversePeer {
        ReversePeer {
            outbound: Arc::downgrade(&self.client.outbound),
            exports: Arc::from(regs),
            runtime: self.runtime.clone(),
        }
    }

    fn start(self: &Arc<Self>) {
        let Some(anchor) = lock(&self.anchor).take() else {
            return;
        };
        self.client.outbound.close();
        anchor.get().conduits.close_all();
        self.runtime
            .spawn(control::RUN.scope(control::current_run(), Arc::clone(self).drain(anchor)));
    }

    async fn drain(self: Arc<Self>, anchor: AnchorLease) {
        self.inbound.controls.drain_jobs().await;
        self.inbound.close();
        self.client.outbound.drained().await;
        self.inbound.drained().await;
        anchor.get().conduits.drained().await;
        let mut report = ShutdownReport::default();
        let managed = lock(&self.client.managed_services).clone();
        for &handle in self.client.services.iter() {
            if managed.as_ref().is_some_and(|s| !s.contains(&handle)) {
                continue;
            }
            let enc = self.encoding as u32;
            let req = wire::bundle::StopRequest {
                handle,
                cause: None,
            };
            let opts = call_opts(dispatch::INTERFACE_SERVICE, dispatch::SERVICE_STOP, enc);
            let status = match Packet::<_, Attachment>::new(req).encode(enc) {
                Ok(p) => match self.client.outbound.invoke(opts, p, None, None, true) {
                    Ok(call) => call.wait().await.code,
                    Err(code) => code,
                },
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
            let a = anchor.get();
            let removed = a.handles.drain();
            report.leaked_handles = removed.len();
            a.dispose_handles(removed.into_values().collect());
            a.releases.close();
            a.releases.wait().await;
            report.leaked_slabs = a.slabs.reclaim();
            anchor.reclaim();
        } else {
            report.leaked_handles = anchor.get().handles.outstanding();
            report.leaked_slabs = anchor.get().slabs.outstanding();
        }
        self.result.send_replace(Some(report));
    }
}

impl LoadedV3 {
    /// Obtain a client for this generation. Calls are refused after shutdown starts.
    pub fn client(&self) -> V3Client {
        self.lifecycle.client.clone()
    }
    /// Delegate service lifecycle to the application.
    pub fn manage_services_externally(&self) {
        *lock(&self.lifecycle.client.managed_services) = Some(HashSet::new());
    }
    /// Stop admission, cancel and drain both directions, stop exported services, and release resources.
    pub async fn shutdown(&self) -> ShutdownReport {
        let mut res = self.lifecycle.result.subscribe();
        self.lifecycle.start();
        let _ = res.wait_for(Option::is_some).await;
        res.borrow().clone().unwrap_or_default()
    }
}

impl Drop for LoadedV3 {
    fn drop(&mut self) {
        self.lifecycle.start();
    }
}
