//! An isolated Rust executor with terminal-once C wrappers.

use std::collections::HashMap;
use std::ffi::c_void;
use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::runtime::{Builder, Runtime};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::ffi::*;
use crate::panic::{contain, contain_future};
use crate::rpc::{CallError, Encoded, FrameBatch, Method, Packet, WireMessage};
use crate::wire::handshake::Concurrency;

/// Application dispatch, including Describe and Negotiate handlers.
pub type Dispatch = dyn for<'call> Fn(Request<'call>) -> Pin<Box<dyn Future<Output = Response> + Send + 'call>>
    + Send
    + Sync;
/// Callback for a batch of retired bundle-owned handles.
pub type HandleRelease = dyn Fn(&[Handle]) + Send + Sync;

macro_rules! rt_structs {
    ($($(#[$m:meta])* $name:ident { $($f:ident : $t:ty),* $(,)? };)*) => {$(
        #[doc = concat!("Runtime type `", stringify!($name), "`.")]
        $(#[$m])*
        pub struct $name { $(#[doc = concat!("Field `", stringify!($f), "`.")] pub $f: $t,)* }
    )*};
}

rt_structs! {
    Config { concurrency: Concurrency, bootstrap_encoding: u32, dispatch: Box<Dispatch> };
    #[derive(Debug)] Response { code: StatusCode, message: String, payload: Vec<u8>, attachments: Vec<AttachmentData>, detail: Vec<u8> };
    #[derive(Clone, Copy)] Context { encoding: u32, deadline_mono_ns: u64, budget_ns: u64, context_token: Handle };
    #[derive(Debug)] AttachmentData { media: u32, bytes: Vec<u8> };
    Callbacks { conduit_notify: Box<dyn Fn(Handle, u32) + Send + Sync>, release_handles: Box<HandleRelease>, transfer_response_slabs: bool };
}

impl Response {
    /// Produce a status-only response.
    pub fn status(code: StatusCode) -> Self {
        Self {
            code,
            message: String::new(),
            payload: Vec::new(),
            attachments: Vec::new(),
            detail: Vec::new(),
        }
    }
    /// Produce an OK response.
    pub fn ok(payload: Vec<u8>) -> Self {
        Self {
            payload,
            ..Self::status(STATUS_OK)
        }
    }
    fn internal(message: String) -> Self {
        Self {
            message,
            ..Self::status(STATUS_INTERNAL)
        }
    }
}

impl From<Result<Encoded<AttachmentData>, CallError>> for Response {
    fn from(r: Result<Encoded<AttachmentData>, CallError>) -> Self {
        match r {
            Ok(p) => Self {
                attachments: p.attachments,
                ..Self::ok(p.message)
            },
            Err(CallError {
                code,
                message,
                detail,
            }) => Self {
                message,
                detail,
                ..Self::status(code)
            },
        }
    }
}
impl From<Response> for Result<Encoded<AttachmentData>, CallError> {
    fn from(r: Response) -> Self {
        if r.code == STATUS_OK {
            Ok(Packet {
                message: r.payload,
                attachments: r.attachments,
            })
        } else {
            Err(CallError {
                code: r.code,
                message: r.message,
                detail: r.detail,
            })
        }
    }
}

impl crate::conversion::CodecAttachment for AttachmentData {
    fn owned(media: u32, bytes: Vec<u8>) -> Self {
        Self { media, bytes }
    }
    fn media(&self) -> u32 {
        self.media
    }
    fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// One incoming call.
pub struct Request<'call> {
    /// Interface being called.
    pub interface: u32,
    /// Method being called.
    pub method: u32,
    /// Run and scope data.
    pub context: Context,
    /// Encoded request.
    pub payload: Vec<u8>,
    /// Out-of-band data in record order.
    pub attachments: Vec<AttachmentData>,
    host: Host,
    call: &'call Call,
}

impl Request<'_> {
    /// Move the encoded input and attachment table into a generated dispatcher.
    pub fn take_packet(&mut self) -> Encoded<AttachmentData> {
        Packet {
            message: std::mem::take(&mut self.payload),
            attachments: std::mem::take(&mut self.attachments),
        }
    }
    /// Share the incoming call's advisory cancellation with its handlers.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.call.cancel
    }
    /// Observe advisory cancellation.
    pub async fn cancelled(&self) {
        self.call.cancel.cancelled().await;
    }
    /// Get the host endpoint for an explicitly tracked background job.
    pub fn host(&self) -> Host {
        self.host
    }
    /// Send a frame after acquiring credit.
    pub async fn frame(&mut self, count: u64, payload: &[u8]) -> Result<(), StatusCode> {
        self.send_frame(count, payload, &[]).await
    }
    /// Encode and send a batch after the caller grants its item credits.
    pub async fn send_typed_frame<M: WireMessage>(
        &mut self,
        batch: FrameBatch<M, AttachmentData>,
    ) -> Result<(), CallError> {
        let b = batch.encode(self.context.encoding)?;
        Ok(self
            .send_frame(b.items.get(), &b.packet.message, &b.packet.attachments)
            .await?)
    }

    async fn send_frame(
        &mut self,
        count: u64,
        payload: &[u8],
        attachments: &[AttachmentData],
    ) -> Result<(), StatusCode> {
        let frame = self.call.callback.frame.ok_or(STATUS_FAILED_PRECONDITION)?;
        if count == 0 {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        loop {
            let changed = self.call.changed.notified();
            if self.call.cancel.is_cancelled() {
                return Err(STATUS_CANCELLED);
            }
            let ready = matches!(frame, FrameCallback::Legacy(_)) || {
                let mut c = lock(&self.call.credit);
                c.checked_sub(count).is_some_and(|left| {
                    *c = left;
                    true
                })
            };
            if ready {
                let desc = borrowed_attachments(attachments);
                let table = Attachments {
                    ptr: desc.as_ptr(),
                    len: desc.len(),
                };
                unsafe {
                    match frame {
                        FrameCallback::Legacy(cb) => cb(
                            self.call.callback.user,
                            self.call.id,
                            bytes(payload),
                            &table,
                        ),
                        FrameCallback::Counted(cb) => cb(
                            self.call.callback.user,
                            self.call.id,
                            bytes(payload),
                            &table,
                            count,
                        ),
                    }
                }
                return Ok(());
            }
            tokio::select! { _ = changed => {}, _ = self.cancelled() => return Err(STATUS_CANCELLED) }
        }
    }

    /// Issue a unary reverse RPC with the originating deadline and scope.
    pub async fn call_host(&self, interface: u32, method: u32, payload: Vec<u8>) -> Response {
        unsafe {
            self.host
                .call(self.context, interface, method, payload)
                .await
        }
    }
    /// Issue an encoded reverse RPC with record-local attachments.
    pub async fn call_host_encoded(
        &self,
        interface: u32,
        method: u32,
        packet: Encoded<AttachmentData>,
    ) -> Response {
        unsafe {
            self.host
                .call_packet(self.context, interface, method, packet)
                .await
        }
    }
    /// Issue a generated host method with the originating deadline and scope.
    pub async fn call_host_typed<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        req: Packet<I, AttachmentData>,
    ) -> Result<Packet<O, AttachmentData>, CallError> {
        method
            .call(self.context.encoding, req, |id, p| async move {
                self.call_host_encoded(id.interface, id.method, p)
                    .await
                    .into()
            })
            .await
    }
    /// Issue a typed counted reverse call.
    pub async fn call_host_counted<I: WireMessage, O: WireMessage, F: WireMessage>(
        &self,
        method: Method<I, O>,
        req: Packet<I, AttachmentData>,
        initial_credits: NonZeroU64,
        mut on_frame: impl FnMut(FrameBatch<F, AttachmentData>) -> u64,
    ) -> Result<Packet<O, AttachmentData>, CallError> {
        let counted = self.host.counted.ok_or(STATUS_UNIMPLEMENTED)?;
        let (send, mut frames) = mpsc::unbounded_channel();
        let (mut pending, terminal) = unsafe {
            self.host.start_call(
                self.context,
                method.id.interface,
                method.id.method,
                req.encode(self.context.encoding)?,
                Some((counted, send)),
            )
        }?;
        let grant = |n| match unsafe { (counted.grant)(self.host.ctx, pending.token, n) } {
            STATUS_OK | STATUS_NOT_FOUND | STATUS_CANCELLED => Ok(()),
            code => Err(CallError::from(code)),
        };
        grant(initial_credits.get())?;
        while let Some(frame) = frames.recv().await {
            let extra = on_frame(frame?.decode(self.context.encoding)?);
            if extra != 0 {
                grant(extra)?;
            }
        }
        Result::<Encoded<AttachmentData>, CallError>::from(pending.reply(terminal).await)?
            .decode(self.context.encoding)
    }
}

/// Host C endpoint for generation-owned service tasks.
#[derive(Clone, Copy)]
pub struct Host {
    ctx: *mut c_void,
    call: CallFn,
    cancel: Option<CancelFn>,
    release: Option<ReleaseBatchBufFn>,
    alloc: Option<AllocBatchBufFn>,
    counted: Option<CountedHost>,
    bundle_id: &'static str,
}

#[derive(Clone, Copy)]
struct CountedHost {
    invoke: InvokeFn,
    grant: GrantFn,
    cancel: CancelCallFn,
}
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl Host {
    /// Issue a unary reverse RPC. Dropping the future requests cancellation.
    /// # Safety
    /// The owner must quiesce the task before the generation finishes.
    pub async unsafe fn call(
        self,
        ctx: Context,
        iface: u32,
        method: u32,
        payload: Vec<u8>,
    ) -> Response {
        unsafe {
            self.call_packet(ctx, iface, method, Packet::new(payload))
                .await
        }
    }
    /// Send a reverse RPC with attachments.
    /// # Safety
    /// The generation and originating scope must stay live through completion.
    pub async unsafe fn call_packet(
        self,
        ctx: Context,
        iface: u32,
        method: u32,
        pkt: Encoded<AttachmentData>,
    ) -> Response {
        match unsafe { self.start_call(ctx, iface, method, pkt, None) } {
            Ok((mut p, rx)) => p.reply(rx).await,
            Err(code) => Response::status(code),
        }
    }

    unsafe fn start_call(
        self,
        ctx: Context,
        iface: u32,
        method: u32,
        packet: Encoded<AttachmentData>,
        stream: Option<(CountedHost, ReverseFrames)>,
    ) -> Result<(ReverseCancel, oneshot::Receiver<Response>), StatusCode> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        #[allow(deprecated)]
        let id = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| STATUS_RESOURCE_EXHAUSTED)?;
        let (send, rx) = oneshot::channel();
        let (counted, frames) = stream.unzip();
        let descriptors = borrowed_attachments(&packet.attachments);
        let req = Box::new(Reverse {
            id,
            host: self,
            packet,
            descriptors,
            send,
            frames,
        });
        let header = CallHeader {
            struct_size: CALL_HEADER_V3_0_SIZE as u32,
            call_id: id,
            interface_id: iface,
            method_id: method,
            encoding: ctx.encoding,
            deadline_mono_ns: ctx.deadline_mono_ns,
            budget_ns: ctx.budget_ns,
            context_token: ctx.context_token,
            request: bytes(&req.packet.message),
            attachments: Attachments {
                ptr: req.descriptors.as_ptr(),
                len: req.descriptors.len(),
            },
        };
        let user = Box::into_raw(req).cast();
        let mut pending = ReverseCancel {
            host: self,
            cancel: self.cancel,
            token: 0,
        };
        unsafe {
            if let Some(c) = counted {
                pending.token = id;
                pending.cancel = Some(c.cancel);
                (c.invoke)(
                    self.ctx,
                    &header,
                    reverse_complete,
                    user,
                    Some(reverse_frame),
                );
            } else {
                (self.call)(
                    self.ctx,
                    &header,
                    reverse_complete,
                    user,
                    None,
                    &mut pending.token,
                );
            }
        }
        Ok((pending, rx))
    }

    fn log_panic(self, msg: &str, log: Option<LogFn>) {
        if let Some(log) = log {
            unsafe {
                log(
                    self.ctx,
                    LOG_ERROR,
                    bytes(b"hya.native.v3"),
                    bytes(msg.as_bytes()),
                    EMPTY,
                )
            };
        }
    }
}

type ReverseFrames = mpsc::UnboundedSender<Result<FrameBatch<Vec<u8>, AttachmentData>, CallError>>;
struct Reverse {
    id: u64,
    host: Host,
    packet: Encoded<AttachmentData>,
    descriptors: Vec<Attachment>,
    send: oneshot::Sender<Response>,
    frames: Option<ReverseFrames>,
}
struct ReverseCancel {
    host: Host,
    cancel: Option<CancelFn>,
    token: Cancel,
}

impl ReverseCancel {
    async fn reply(&mut self, rx: oneshot::Receiver<Response>) -> Response {
        let r = rx
            .await
            .unwrap_or_else(|_| Response::status(STATUS_INTERNAL));
        self.token = 0;
        r
    }
}
impl Drop for ReverseCancel {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.filter(|_| self.token != 0) {
            unsafe { cancel(self.host.ctx, self.token) };
        }
    }
}

unsafe fn recv_opt_atts(atts: *const Attachments, host: Host) -> Option<Vec<AttachmentData>> {
    unsafe {
        atts.as_ref()
            .map_or(Some(Vec::new()), |t| receive_attachments(*t, host))
    }
}

unsafe extern "C" fn reverse_frame(
    user: *mut c_void,
    id: u64,
    frame: Bytes,
    atts: *const Attachments,
    items: u64,
) {
    let req = unsafe { &*user.cast::<Reverse>() };
    if let Some(frames) = &req.frames {
        let batch = contain(req.host.bundle_id, || {
            match (
                unsafe { slice(frame.ptr, frame.len) },
                unsafe { recv_opt_atts(atts, req.host) },
                NonZeroU64::new(items),
            ) {
                (Some(msg), Some(attachments), Some(items)) if id == req.id => Ok(FrameBatch {
                    items,
                    packet: Packet {
                        message: msg.to_vec(),
                        attachments,
                    },
                }),
                _ => Err(STATUS_DATA_LOSS.into()),
            }
        })
        .unwrap_or_else(|message| {
            Err(CallError {
                code: STATUS_INTERNAL,
                message,
                detail: Vec::new(),
            })
        });
        let _ = contain(req.host.bundle_id, || frames.send(batch));
    }
}

unsafe extern "C" fn reverse_complete(
    user: *mut c_void,
    id: u64,
    status: *const Status,
    resp: Bytes,
    atts: *const Attachments,
) {
    let req = unsafe { Box::from_raw(user.cast::<Reverse>()) };
    let result = contain(req.host.bundle_id, || {
        match (
            unsafe { status.as_ref() },
            unsafe { slice(resp.ptr, resp.len) },
            unsafe { recv_opt_atts(atts, req.host) },
        ) {
            (Some(s), Some(payload), Some(attachments)) if id == req.id => Response {
                code: s.code,
                message: unsafe { slice(s.message.ptr, s.message.len) }
                    .map_or_else(String::new, |b| String::from_utf8_lossy(b).into_owned()),
                payload: payload.to_vec(),
                attachments,
                detail: unsafe { slice(s.detail.ptr, s.detail.len) }
                    .unwrap_or_default()
                    .to_vec(),
            },
            _ => Response::status(STATUS_DATA_LOSS),
        }
    })
    .unwrap_or_else(Response::internal);
    let _ = contain(req.host.bundle_id, || {
        let _ = req.send.send(result);
    });
}

#[derive(Clone, Copy)]
enum FrameCallback {
    Legacy(FrameFn),
    Counted(FrameBatchFn),
}
#[derive(Clone, Copy)]
struct Callback {
    user: *mut c_void,
    complete: CompleteFn,
    frame: Option<FrameCallback>,
}
unsafe impl Send for Callback {}
unsafe impl Sync for Callback {}

impl Callback {
    fn complete(self, id: u64, response: Response, host: Option<Host>) {
        let mut desc = borrowed_attachments(&response.attachments);
        if let Some(host) = host.filter(|h| h.alloc.is_some() && h.release.is_some())
            && let Some(alloc) = host.alloc
        {
            for (i, d) in response
                .attachments
                .iter()
                .enumerate()
                .filter(|(_, d)| !d.bytes.is_empty())
            {
                let (mut slab_id, mut out) = (0, ptr::null_mut());
                let code = unsafe { alloc(host.ctx, d.bytes.len(), &mut slab_id, &mut out) };
                if code != STATUS_OK {
                    unsafe {
                        release_slabs(
                            Attachments {
                                ptr: desc.as_ptr(),
                                len: desc.len(),
                            },
                            host,
                        )
                    };
                    return self.complete(id, Response::status(code), None);
                }
                unsafe { ptr::copy_nonoverlapping(d.bytes.as_ptr(), out, d.bytes.len()) };
                desc[i] = Attachment {
                    kind: ATTACHMENT_SLAB,
                    bytes: Bytes {
                        ptr: out,
                        len: d.bytes.len(),
                    },
                    slab_id,
                    media: d.media,
                };
            }
        }
        let status = Status {
            code: response.code,
            message: bytes(response.message.as_bytes()),
            detail: bytes(&response.detail),
        };
        let table = Attachments {
            ptr: desc.as_ptr(),
            len: desc.len(),
        };
        unsafe { (self.complete)(self.user, id, &status, bytes(&response.payload), &table) };
    }
}

struct Call {
    id: u64,
    callback: Callback,
    credit: Mutex<u64>,
    cancel: CancellationToken,
    changed: Notify,
}
struct Bundle {
    host: Host,
    log: Option<LogFn>,
    runtime: Option<Runtime>,
    active: Arc<Mutex<HashMap<u64, Arc<Call>>>>,
    dispatch: Option<Arc<Dispatch>>,
    callbacks: Option<Callbacks>,
}

/// Build a Rust bundle generation and publish its C table atomically.
/// # Safety
/// The caller must follow the entry contract for the two table pointers.
pub unsafe fn enter(
    bundle_id: &'static str,
    host: *const HostTable,
    output: *mut BundleTable,
    configure: impl FnOnce() -> Config,
) -> StatusCode {
    unsafe { enter_managed(bundle_id, host, output, || (configure(), None)) }
}

/// Build a bundle generation with optional SDK lifecycle callbacks.
/// # Safety
/// The two table pointers must follow the same contract as [`enter`].
pub unsafe fn enter_managed(
    bundle_id: &'static str,
    host: *const HostTable,
    output: *mut BundleTable,
    configure: impl FnOnce() -> (Config, Option<Callbacks>),
) -> StatusCode {
    if host.is_null()
        || output.is_null()
        || unsafe { (*host).abi_major } != ABI_MAJOR
        || (unsafe { (*host).struct_size } as usize) < HOST_TABLE_V3_0_SIZE
        || (unsafe { (*output).struct_size } as usize) < BUNDLE_TABLE_V3_0_SIZE
    {
        return STATUS_FAILED_PRECONDITION;
    }
    let Some(call_host) = (unsafe { (*host).call }) else {
        return STATUS_FAILED_PRECONDITION;
    };
    let log = unsafe { (*host).log };
    let counted = ((unsafe { (*host).struct_size } as usize)
        >= core::mem::offset_of!(HostTable, cancel_call) + size_of::<Option<CancelCallFn>>())
    .then(
        || match unsafe { ((*host).invoke, (*host).grant, (*host).cancel_call) } {
            (Some(invoke), Some(grant), Some(cancel)) => Some(CountedHost {
                invoke,
                grant,
                cancel,
            }),
            _ => None,
        },
    )
    .flatten();
    let host = Host {
        counted,
        ctx: unsafe { (*host).ctx },
        call: call_host,
        cancel: unsafe { (*host).cancel },
        release: unsafe { (*host).release_batch_buf },
        alloc: unsafe { (*host).alloc_batch_buf },
        bundle_id,
    };
    let res = contain(bundle_id, || {
        let (cfg, callbacks) = configure();
        let managed = callbacks.is_some();
        let workers = if cfg.concurrency == Concurrency::Concurrent {
            2
        } else {
            1
        };
        let runtime = Builder::new_multi_thread()
            .enable_all()
            .worker_threads(workers)
            .max_blocking_threads(workers)
            .thread_name(format!("hya-v3:{bundle_id}"))
            .build()
            .map_err(|e| format!("start executor for {bundle_id}: {e}"))?;
        let bundle = Box::new(Bundle {
            host,
            log,
            runtime: Some(runtime),
            active: Arc::default(),
            dispatch: Some(cfg.dispatch.into()),
            callbacks,
        });
        let size = (unsafe { (*output).struct_size } as usize).min(size_of::<BundleTable>());
        let slot = size_of::<Option<FinishFn>>();
        let written = BUNDLE_TABLE_V3_0_SIZE + (size - BUNDLE_TABLE_V3_0_SIZE) / slot * slot;
        let table = BundleTable {
            abi_major: ABI_MAJOR,
            struct_size: size as u32,
            ctx: Box::into_raw(bundle).cast(),
            bootstrap_encoding: cfg.bootstrap_encoding,
            call: Some(call),
            cancel: Some(cancel),
            conduit_notify: managed.then_some(conduit_notify),
            grant: Some(grant),
            release_handles: managed.then_some(release_handles),
            finish: Some(finish),
            invoke: Some(invoke),
            cancel_call: Some(cancel),
        };
        unsafe {
            ptr::copy_nonoverlapping((&raw const table).cast::<u8>(), output.cast(), written)
        };
        Ok(())
    })
    .and_then(|r| r);
    match res {
        Ok(()) => STATUS_OK,
        Err(msg) => {
            host.log_panic(&msg, log);
            STATUS_INTERNAL
        }
    }
}

struct BorrowedHeader(CallHeader);
unsafe impl Send for BorrowedHeader {}
impl BorrowedHeader {
    unsafe fn receive(self, host: Host, call: &Call) -> Option<Request<'_>> {
        let h = self.0;
        let attachments = unsafe { receive_attachments(h.attachments, host) }?;
        let payload = unsafe { slice(h.request.ptr, h.request.len) }?.to_vec();
        Some(Request {
            interface: h.interface_id,
            method: h.method_id,
            context: Context {
                encoding: h.encoding,
                deadline_mono_ns: h.deadline_mono_ns,
                budget_ns: h.budget_ns,
                context_token: h.context_token,
            },
            payload,
            attachments,
            host,
            call,
        })
    }
}

unsafe extern "C" fn call(
    ctx: *mut c_void,
    header: *const CallHeader,
    complete: CompleteFn,
    user: *mut c_void,
    frame: Option<FrameFn>,
    out_cancel: *mut Cancel,
) {
    unsafe {
        admit(
            ctx,
            header,
            Callback {
                user,
                complete,
                frame: frame.map(FrameCallback::Legacy),
            },
            out_cancel,
        )
    };
}
unsafe extern "C" fn invoke(
    ctx: *mut c_void,
    header: *const CallHeader,
    complete: CompleteFn,
    user: *mut c_void,
    frame: Option<FrameBatchFn>,
) {
    unsafe {
        admit(
            ctx,
            header,
            Callback {
                user,
                complete,
                frame: frame.map(FrameCallback::Counted),
            },
            ptr::null_mut(),
        )
    };
}

unsafe fn admit(
    ctx: *mut c_void,
    header: *const CallHeader,
    cb: Callback,
    out_cancel: *mut Cancel,
) {
    let bundle = unsafe { &*ctx.cast::<Bundle>() };
    if !out_cancel.is_null() {
        unsafe { out_cancel.write(0) };
    }
    if header.is_null() || (unsafe { (*header).struct_size } as usize) < CALL_HEADER_V3_0_SIZE {
        return cb.complete(0, Response::status(STATUS_INVALID_ARGUMENT), None);
    }
    let header = unsafe { header.read() };
    let id = header.call_id;
    let res = contain(bundle.host.bundle_id, || {
        let (Some(dispatch), Some(runtime)) = (&bundle.dispatch, &bundle.runtime) else {
            return Err(Response::status(STATUS_FAILED_PRECONDITION));
        };
        let call = Arc::new(Call {
            id,
            callback: cb,
            credit: Mutex::default(),
            cancel: CancellationToken::new(),
            changed: Notify::new(),
        });
        {
            let mut active = lock(&bundle.active);
            if id == 0 {
                return Err(Response::status(STATUS_INVALID_ARGUMENT));
            }
            if active.contains_key(&id) {
                return Err(Response::status(STATUS_ALREADY_EXISTS));
            }
            active.insert(id, Arc::clone(&call));
        }
        if !out_cancel.is_null() {
            unsafe { out_cancel.write(id) };
        }
        let (header, host, active, dispatch) = (
            BorrowedHeader(header),
            bundle.host,
            Arc::clone(&bundle.active),
            Arc::clone(dispatch),
        );
        let transfer = bundle
            .callbacks
            .as_ref()
            .is_some_and(|c| c.transfer_response_slabs);
        runtime.spawn(async move {
            let work = async {
                match unsafe { header.receive(host, &call) } {
                    Some(req) => dispatch(req).await,
                    None => Response::status(STATUS_INVALID_ARGUMENT),
                }
            };
            let resp = contain_future(host.bundle_id, work)
                .await
                .unwrap_or_else(Response::internal);
            lock(&active).remove(&id);
            cb.complete(id, resp, transfer.then_some(host));
        });
        Ok(())
    })
    .unwrap_or_else(|m| Err(Response::internal(m)));
    if let Err(resp) = res {
        unsafe { release_slabs(header.attachments, bundle.host) };
        cb.complete(id, resp, None);
    }
}

macro_rules! c_bundle_cb {
    ($fn_name:ident($($arg:ident : $ty:ty),*) -> $ret:ty = $on_panic:expr; |$b:ident| $body:block) => {
        unsafe extern "C" fn $fn_name(ctx: *mut c_void, $($arg: $ty),*) -> $ret {
            let $b = unsafe { &*ctx.cast::<Bundle>() };
            contain($b.host.bundle_id, || $body).unwrap_or_else(|msg| { $b.host.log_panic(&msg, $b.log); $on_panic })
        }
    };
}

c_bundle_cb!(cancel(id: u64) -> () = (); |b| { if let Some(c) = lock(&b.active).get(&id) { c.cancel.cancel(); } });
c_bundle_cb!(conduit_notify(id: Handle, edge: u32) -> () = (); |b| { if let Some(cb) = &b.callbacks { (cb.conduit_notify)(id, edge); } });
c_bundle_cb!(release_handles(ids: *const Handle, len: usize) -> () = (); |b| { if let (Some(cb), Some(ids)) = (&b.callbacks, unsafe { slice(ids, len) }) { (cb.release_handles)(ids); } });
c_bundle_cb!(grant(id: u64, count: u64) -> StatusCode = STATUS_INTERNAL; |b| {
    let active = lock(&b.active);
    let Some(call) = active.get(&id) else { return STATUS_NOT_FOUND; };
    if call.cancel.is_cancelled() { return STATUS_CANCELLED; }
    if !matches!(call.callback.frame, Some(FrameCallback::Counted(_))) { return STATUS_FAILED_PRECONDITION; }
    let mut c = lock(&call.credit);
    let Some(total) = c.checked_add(count) else { return STATUS_OUT_OF_RANGE; };
    *c = total;
    call.changed.notify_waiters();
    STATUS_OK
});

unsafe extern "C" fn finish(ctx: *mut c_void) -> StatusCode {
    let bundle = unsafe { &mut *ctx.cast::<Bundle>() };
    contain(bundle.host.bundle_id, || {
        if !lock(&bundle.active).is_empty() {
            return STATUS_FAILED_PRECONDITION;
        }
        drop(bundle.runtime.take());
        drop(bundle.dispatch.take());
        drop(unsafe { Box::from_raw(ctx.cast::<Bundle>()) });
        STATUS_OK
    })
    .unwrap_or(STATUS_INTERNAL)
}

fn borrowed_attachments(atts: &[AttachmentData]) -> Vec<Attachment> {
    atts.iter()
        .map(|d| Attachment {
            kind: ATTACHMENT_BORROWED,
            bytes: bytes(&d.bytes),
            slab_id: 0,
            media: d.media,
        })
        .collect()
}
unsafe fn receive_attachments(atts: Attachments, host: Host) -> Option<Vec<AttachmentData>> {
    struct Release(Attachments, Host);
    impl Drop for Release {
        fn drop(&mut self) {
            unsafe { release_slabs(self.0, self.1) };
        }
    }
    let _r = Release(atts, host);
    unsafe { slice(atts.ptr, atts.len) }?
        .iter()
        .map(|i| {
            matches!(i.kind, ATTACHMENT_BORROWED | ATTACHMENT_SLAB)
                .then(|| {
                    unsafe { slice(i.bytes.ptr, i.bytes.len) }.map(|d| AttachmentData {
                        media: i.media,
                        bytes: d.to_vec(),
                    })
                })
                .flatten()
        })
        .collect()
}
unsafe fn release_slabs(atts: Attachments, host: Host) {
    if let Some(release) = host.release
        && let Some(items) = unsafe { slice(atts.ptr, atts.len) }
    {
        for item in items.iter().filter(|i| i.kind == ATTACHMENT_SLAB) {
            unsafe { release(host.ctx, item.slab_id) };
        }
    }
}

const EMPTY: Bytes = Bytes {
    ptr: ptr::null(),
    len: 0,
};
fn bytes(data: &[u8]) -> Bytes {
    Bytes {
        ptr: data.as_ptr(),
        len: data.len(),
    }
}
unsafe fn slice<'a, T>(p: *const T, len: usize) -> Option<&'a [T]> {
    if len == 0 {
        Some(&[])
    } else if p.is_null() || len > isize::MAX as usize / size_of::<T>() {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(p, len) })
    }
}
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
