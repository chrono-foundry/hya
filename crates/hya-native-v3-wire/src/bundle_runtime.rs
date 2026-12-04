//! An isolated Rust executor with terminal-once C wrappers.
//!
//! Bundles should build with unwinding enabled and call [`enter`] from their
//! exported entry function. Dispatch must await all call-scoped work.

use std::collections::HashMap;
use std::ffi::c_void;
use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::ptr;
use std::sync::{Arc, Mutex};

use tokio::runtime::{Builder, Runtime};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::ffi::*;
use crate::panic::{contain, contain_future};
use crate::rpc::{CallError, Encoded, FrameBatch, Method, Packet, WireMessage};
use crate::wire::handshake::Concurrency;

/// Application dispatch, including the bundle's Describe and Negotiate handlers.
pub type Dispatch = dyn for<'call> Fn(Request<'call>) -> Pin<Box<dyn Future<Output = Response> + Send + 'call>>
    + Send
    + Sync;

/// A bundle generation's application configuration.
pub struct Config {
    /// The same concurrency mode returned by Describe.
    pub concurrency: Concurrency,
    /// The encoding accepted during Describe and Negotiate.
    pub bootstrap_encoding: u32,
    /// Called only by the bundle's own executor.
    pub dispatch: Box<Dispatch>,
}

/// Terminal response with borrowed message bytes copied by the host.
#[derive(Debug)]
pub struct Response {
    /// C ABI status code.
    pub code: StatusCode,
    /// UTF-8 diagnostic.
    pub message: String,
    /// Encoded payload.
    pub payload: Vec<u8>,
    /// Out-of-band response data in table order.
    pub attachments: Vec<AttachmentData>,
    /// Encoded error detail.
    pub detail: Vec<u8>,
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
    fn from(result: Result<Encoded<AttachmentData>, CallError>) -> Self {
        match result {
            Ok(packet) => Self {
                attachments: packet.attachments,
                ..Self::ok(packet.message)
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
    fn from(reply: Response) -> Self {
        if reply.code == STATUS_OK {
            Ok(Packet {
                message: reply.payload,
                attachments: reply.attachments,
            })
        } else {
            Err(CallError {
                code: reply.code,
                message: reply.message,
                detail: reply.detail,
            })
        }
    }
}

/// Header values carried into reverse calls.
#[derive(Clone, Copy)]
pub struct Context {
    /// Call's protobuf or protojson encoding.
    pub encoding: u32,
    /// Absolute CLOCK_MONOTONIC deadline, or zero.
    pub deadline_mono_ns: u64,
    /// Whole run budget, or zero.
    pub budget_ns: u64,
    /// The originating host's call-scoped authority.
    pub context_token: Handle,
}

/// An attachment copied from incoming storage.
#[derive(Debug)]
pub struct AttachmentData {
    /// Wire media tag.
    pub media: u32,
    /// Owned copy of the initialized range.
    pub bytes: Vec<u8>,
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

    /// Send a frame after acquiring credit. Successful dispatch must await
    /// every frame before returning a terminal reply.
    pub async fn frame(&mut self, count: u64, payload: &[u8]) -> Result<(), StatusCode> {
        self.send_frame(count, payload, &[]).await
    }

    /// Encode and send a batch after the caller grants its item credits.
    pub async fn send_typed_frame<M: WireMessage>(
        &mut self,
        batch: FrameBatch<M, AttachmentData>,
    ) -> Result<(), CallError> {
        let batch = batch.encode(self.context.encoding)?;
        self.send_frame(
            batch.items.get(),
            &batch.packet.message,
            &batch.packet.attachments,
        )
        .await?;
        Ok(())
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
            if matches!(frame, FrameCallback::Legacy(_)) || {
                let mut credit = lock(&self.call.credit);
                if let Some(left) = credit.checked_sub(count) {
                    *credit = left;
                    true
                } else {
                    false
                }
            } {
                let user = self.call.callback.user;
                let id = self.call.id;
                let descriptors = borrowed_attachments(attachments);
                let table = attachment_table(&descriptors);
                unsafe {
                    match frame {
                        FrameCallback::Legacy(cb) => cb(user, id, bytes(payload), &table),
                        FrameCallback::Counted(cb) => cb(user, id, bytes(payload), &table, count),
                    }
                }
                return Ok(());
            }
            tokio::select! {
                _ = changed => {},
                _ = self.cancelled() => return Err(STATUS_CANCELLED),
            }
        }
    }

    /// Issue a unary reverse RPC with the originating deadline and scope.
    pub async fn call_host(&self, interface: u32, method: u32, payload: Vec<u8>) -> Response {
        // SAFETY: this request must stay scoped to its dispatched call.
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
        // SAFETY: the reverse call is scoped to the live request.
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
        request: Packet<I, AttachmentData>,
    ) -> Result<Packet<O, AttachmentData>, CallError> {
        method
            .call(self.context.encoding, request, |id, packet| async move {
                self.call_host_encoded(id.interface, id.method, packet)
                    .await
                    .into()
            })
            .await
    }

    /// Issue a typed counted reverse call. Deliver frames on the bundle
    /// executor and add the item credits returned by each callback.
    pub async fn call_host_counted<I: WireMessage, O: WireMessage, F: WireMessage>(
        &self,
        method: Method<I, O>,
        request: Packet<I, AttachmentData>,
        initial_credits: NonZeroU64,
        mut on_frame: impl FnMut(FrameBatch<F, AttachmentData>) -> u64,
    ) -> Result<Packet<O, AttachmentData>, CallError> {
        let counted = self.host.counted.ok_or(STATUS_UNIMPLEMENTED)?;
        let context = self.context;
        let (send, mut frames) = mpsc::unbounded_channel();
        // SAFETY: the request keeps the host table live for this reverse call.
        let (mut pending, terminal) = unsafe {
            self.host.start_call(
                context,
                method.id.interface,
                method.id.method,
                request.encode(context.encoding)?,
                Some((counted, send)),
            )
        }?;

        let grant = |credits| {
            // SAFETY: pending belongs to this request and its live host table.
            match unsafe { (counted.grant)(self.host.ctx, pending.token, credits) } {
                // Terminal or cancelled calls can race a grant. Use their terminal reply.
                STATUS_OK | STATUS_NOT_FOUND | STATUS_CANCELLED => Ok(()),
                code => Err(CallError::from(code)),
            }
        };
        grant(initial_credits.get())?;
        while let Some(frame) = frames.recv().await {
            let extra = on_frame(frame?.decode(context.encoding)?);
            if extra != 0 {
                grant(extra)?;
            }
        }
        Result::<Encoded<AttachmentData>, CallError>::from(pending.reply(terminal).await)?
            .decode(context.encoding)
    }

    /// Get the host endpoint for an explicitly tracked background job.
    pub fn host(&self) -> Host {
        self.host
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

// SAFETY: the ABI keeps the host context live and its slots callable on any
// thread. On teardown the bundle must quiesce all uses before returning OK.
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl Host {
    /// Issue a unary reverse RPC. Dropping the future requests cancellation.
    ///
    /// # Safety
    /// The owner must quiesce the task before the generation finishes.
    pub async unsafe fn call(
        self,
        context: Context,
        interface: u32,
        method: u32,
        payload: Vec<u8>,
    ) -> Response {
        unsafe {
            self.call_packet(context, interface, method, Packet::new(payload))
                .await
        }
    }

    /// Send a reverse RPC with attachments.
    ///
    /// # Safety
    /// The generation and originating scope must stay live through completion.
    pub async unsafe fn call_packet(
        self,
        context: Context,
        interface: u32,
        method: u32,
        packet: Encoded<AttachmentData>,
    ) -> Response {
        match unsafe { self.start_call(context, interface, method, packet, None) } {
            Ok((mut pending, terminal)) => pending.reply(terminal).await,
            Err(code) => Response::status(code),
        }
    }

    unsafe fn start_call(
        self,
        context: Context,
        interface: u32,
        method: u32,
        packet: Encoded<AttachmentData>,
        stream: Option<(CountedHost, ReverseFrames)>,
    ) -> Result<(ReverseCancel, oneshot::Receiver<Response>), StatusCode> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        #[allow(deprecated)] // Keep the workspace MSRV.
        let id = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| STATUS_RESOURCE_EXHAUSTED)?;
        let (send, received) = oneshot::channel();
        let (counted, frames) = stream.unzip();
        let descriptors = borrowed_attachments(&packet.attachments);
        let request = Box::new(Reverse {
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
            interface_id: interface,
            method_id: method,
            encoding: context.encoding,
            deadline_mono_ns: context.deadline_mono_ns,
            budget_ns: context.budget_ns,
            context_token: context.context_token,
            request: bytes(&request.packet.message),
            attachments: attachment_table(&request.descriptors),
        };
        let user = Box::into_raw(request).cast();
        let mut pending = ReverseCancel {
            host: self,
            cancel: self.cancel,
            token: 0,
        };
        // The terminal callback owns the request and releases it after all frames.
        unsafe {
            if let Some(counted) = counted {
                pending.token = id;
                pending.cancel = Some(counted.cancel);
                (counted.invoke)(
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
        Ok((pending, received))
    }

    fn log_panic(self, message: &str, log: Option<LogFn>) {
        if let Some(log) = log {
            unsafe {
                log(
                    self.ctx,
                    LOG_ERROR,
                    bytes(b"hya.native.v3"),
                    bytes(message.as_bytes()),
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
    async fn reply(&mut self, terminal: oneshot::Receiver<Response>) -> Response {
        let response = terminal
            .await
            .unwrap_or_else(|_| Response::status(STATUS_INTERNAL));
        self.token = 0;
        response
    }
}

impl Drop for ReverseCancel {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.filter(|_| self.token != 0) {
            unsafe { cancel(self.host.ctx, self.token) };
        }
    }
}

unsafe extern "C" fn reverse_frame(
    user: *mut c_void,
    id: u64,
    frame: Bytes,
    attachments: *const Attachments,
    items: u64,
) {
    // The host serializes frames before terminal completion, which frees user.
    let request = unsafe { &*user.cast::<Reverse>() };
    if let Some(frames) = &request.frames {
        let batch = contain(request.host.bundle_id, || {
            let attachments = unsafe { receive_optional_attachments(attachments, request.host) };
            match (
                unsafe { slice(frame.ptr, frame.len) },
                attachments,
                NonZeroU64::new(items),
            ) {
                (Some(message), Some(attachments), Some(items)) if id == request.id => {
                    Ok(FrameBatch {
                        items,
                        packet: Packet {
                            message: message.to_vec(),
                            attachments,
                        },
                    })
                }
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
        let _ = contain(request.host.bundle_id, || frames.send(batch));
    }
}

unsafe fn receive_optional_attachments(
    attachments: *const Attachments,
    host: Host,
) -> Option<Vec<AttachmentData>> {
    match unsafe { attachments.as_ref() } {
        Some(table) => unsafe { receive_attachments(*table, host) },
        None => Some(Vec::new()),
    }
}

unsafe extern "C" fn reverse_complete(
    user: *mut c_void,
    id: u64,
    status: *const Status,
    response: Bytes,
    attachments: *const Attachments,
) {
    let request = unsafe { Box::from_raw(user.cast::<Reverse>()) };
    let result = contain(request.host.bundle_id, || {
        let attachments = unsafe { receive_optional_attachments(attachments, request.host) };
        let status = unsafe { status.as_ref() };
        let view = unsafe { slice(response.ptr, response.len) };
        match (status, view, attachments) {
            (Some(status), Some(payload), Some(attachments)) if id == request.id => Response {
                code: status.code,
                message: unsafe { slice(status.message.ptr, status.message.len) }
                    .map_or_else(String::new, |s| String::from_utf8_lossy(s).into_owned()),
                payload: payload.to_vec(),
                attachments,
                detail: unsafe { slice(status.detail.ptr, status.detail.len) }
                    .unwrap_or_default()
                    .to_vec(),
            },
            _ => Response::status(STATUS_DATA_LOSS),
        }
    })
    .unwrap_or_else(Response::internal);
    let _ = contain(request.host.bundle_id, || {
        let _ = request.send.send(result);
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

// SAFETY: the caller keeps user live through completion. The request object
// serializes frame delivery and the handler returns before terminal delivery.
unsafe impl Send for Callback {}
unsafe impl Sync for Callback {}

impl Callback {
    fn complete(self, id: u64, response: Response) {
        self.complete_with_host(id, response, None);
    }

    fn complete_with_host(self, id: u64, response: Response, host: Option<Host>) {
        let mut descriptors = borrowed_attachments(&response.attachments);
        if let Some(host) = host.filter(|host| host.alloc.is_some() && host.release.is_some()) {
            for (index, data) in response.attachments.iter().enumerate() {
                let Some(alloc) = host.alloc else { break };
                if data.bytes.is_empty() {
                    continue;
                }
                let mut slab_id = 0;
                let mut out = ptr::null_mut();
                let code = unsafe { alloc(host.ctx, data.bytes.len(), &mut slab_id, &mut out) };
                if code != STATUS_OK {
                    unsafe { release_slabs(attachment_table(&descriptors), host) };
                    self.complete(id, Response::status(code));
                    return;
                }
                unsafe { ptr::copy_nonoverlapping(data.bytes.as_ptr(), out, data.bytes.len()) };
                descriptors[index] = Attachment {
                    kind: ATTACHMENT_SLAB,
                    bytes: Bytes {
                        ptr: out,
                        len: data.bytes.len(),
                    },
                    slab_id,
                    media: data.media,
                };
            }
        }
        let status = Status {
            code: response.code,
            message: bytes(response.message.as_bytes()),
            detail: bytes(&response.detail),
        };
        let table = attachment_table(&descriptors);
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

/// Callback for a batch of retired bundle-owned handles.
pub type HandleRelease = dyn Fn(&[Handle]) + Send + Sync;

/// Additional callbacks for a managed bundle. Both callbacks must return promptly.
pub struct Callbacks {
    /// Handle an advisory conduit readiness edge.
    pub conduit_notify: Box<dyn Fn(Handle, u32) + Send + Sync>,
    /// Retire bundle-owned handles.
    pub release_handles: Box<HandleRelease>,
    /// Transfer host slabs for nonempty response attachments when offered.
    pub transfer_response_slabs: bool,
}

/// Build a Rust bundle generation and publish its C table atomically.
///
/// # Safety
/// The caller must follow the entry contract for the two table pointers.
/// The exported shim must perform all fallible bundle initialization in
/// `configure`, which is protected by the unwind barrier.
pub unsafe fn enter(
    bundle_id: &'static str,
    host: *const HostTable,
    output: *mut BundleTable,
    configure: impl FnOnce() -> Config,
) -> StatusCode {
    unsafe { enter_managed(bundle_id, host, output, || (configure(), None)) }
}

/// Build a bundle generation with optional SDK lifecycle callbacks.
///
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
    // cancel_call is the last counted slot. A shorter host can still serve unary calls.
    let counted = if (unsafe { (*host).struct_size } as usize)
        >= core::mem::offset_of!(HostTable, cancel_call) + size_of::<Option<CancelCallFn>>()
    {
        match unsafe { ((*host).invoke, (*host).grant, (*host).cancel_call) } {
            (Some(invoke), Some(grant), Some(cancel)) => Some(CountedHost {
                invoke,
                grant,
                cancel,
            }),
            _ => None,
        }
    } else {
        None
    };
    let host = Host {
        counted,
        ctx: unsafe { (*host).ctx },
        call: call_host,
        cancel: unsafe { (*host).cancel },
        release: unsafe { (*host).release_batch_buf },
        alloc: unsafe { (*host).alloc_batch_buf },
        bundle_id,
    };
    let result = contain(bundle_id, || {
        let (config, callbacks) = configure();
        let managed = callbacks.is_some();
        let workers = if config.concurrency == Concurrency::Concurrent {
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
            .map_err(|error| format!("start executor for {bundle_id}: {error}"))?;
        let bundle = Box::new(Bundle {
            host,
            log,
            runtime: Some(runtime),
            active: Arc::default(),
            dispatch: Some(config.dispatch.into()),
            callbacks,
        });
        let capacity = unsafe { (*output).struct_size } as usize;
        let size = capacity.min(size_of::<BundleTable>());
        // The optional tail consists of function pointers. Leave a partial
        // slot untouched for peers whose capacity ends within that slot.
        let slot = size_of::<Option<FinishFn>>();
        let written = BUNDLE_TABLE_V3_0_SIZE + (size - BUNDLE_TABLE_V3_0_SIZE) / slot * slot;
        let table = BundleTable {
            abi_major: ABI_MAJOR,
            struct_size: size as u32,
            ctx: Box::into_raw(bundle).cast(),
            bootstrap_encoding: config.bootstrap_encoding,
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
    .and_then(|result| result);
    match result {
        Ok(()) => STATUS_OK,
        Err(message) => {
            host.log_panic(&message, log);
            STATUS_INTERNAL
        }
    }
}

// Header slices are lent through completion. Copy the header in admission
// and consume its buffers only on the bundle executor.
struct BorrowedHeader(CallHeader);
unsafe impl Send for BorrowedHeader {}

impl BorrowedHeader {
    unsafe fn receive(self, host: Host, call: &Call) -> Option<Request<'_>> {
        let header = self.0;
        let attachments = unsafe { receive_attachments(header.attachments, host) }?;
        let payload = unsafe { slice(header.request.ptr, header.request.len) }?.to_vec();
        Some(Request {
            interface: header.interface_id,
            method: header.method_id,
            context: Context {
                encoding: header.encoding,
                deadline_mono_ns: header.deadline_mono_ns,
                budget_ns: header.budget_ns,
                context_token: header.context_token,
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
        );
    }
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
        );
    }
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
        cb.complete(0, Response::status(STATUS_INVALID_ARGUMENT));
        return;
    }
    let header = unsafe { header.read() };
    let id = header.call_id;
    let result = contain(bundle.host.bundle_id, || {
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
        let mut active = lock(&bundle.active);
        if id == 0 {
            return Err(Response::status(STATUS_INVALID_ARGUMENT));
        }
        if active.contains_key(&id) {
            return Err(Response::status(STATUS_ALREADY_EXISTS));
        }
        active.insert(id, Arc::clone(&call));
        drop(active);
        if !out_cancel.is_null() {
            unsafe { out_cancel.write(id) };
        }
        let header = BorrowedHeader(header);
        let host = bundle.host;
        let transfer = bundle
            .callbacks
            .as_ref()
            .is_some_and(|cb| cb.transfer_response_slabs);
        let active = Arc::clone(&bundle.active);
        let dispatch = Arc::clone(dispatch);
        runtime.spawn(async move {
            // Capture panics from both dispatch construction and future polling.
            let work = async {
                match unsafe { header.receive(host, &call) } {
                    Some(request) => dispatch(request).await,
                    None => Response::status(STATUS_INVALID_ARGUMENT),
                }
            };
            let response = contain_future(host.bundle_id, work)
                .await
                .unwrap_or_else(Response::internal);
            lock(&active).remove(&id);
            cb.complete_with_host(id, response, transfer.then_some(host));
        });
        Ok(())
    })
    .unwrap_or_else(|message| Err(Response::internal(message)));
    if let Err(response) = result {
        unsafe { release_slabs(header.attachments, bundle.host) };
        cb.complete(id, response);
    }
}

unsafe extern "C" fn cancel(ctx: *mut c_void, id: u64) {
    let bundle = unsafe { &*ctx.cast::<Bundle>() };
    if let Err(message) = contain(bundle.host.bundle_id, || {
        if let Some(call) = lock(&bundle.active).get(&id) {
            call.cancel.cancel();
        }
    }) {
        bundle.host.log_panic(&message, bundle.log);
    }
}

unsafe extern "C" fn grant(ctx: *mut c_void, id: u64, count: u64) -> StatusCode {
    let bundle = unsafe { &*ctx.cast::<Bundle>() };
    contain(bundle.host.bundle_id, || {
        let active = lock(&bundle.active);
        let Some(call) = active.get(&id) else {
            return STATUS_NOT_FOUND;
        };
        if call.cancel.is_cancelled() {
            return STATUS_CANCELLED;
        }
        if !matches!(call.callback.frame, Some(FrameCallback::Counted(_))) {
            return STATUS_FAILED_PRECONDITION;
        }
        let mut credit = lock(&call.credit);
        let Some(total) = credit.checked_add(count) else {
            return STATUS_OUT_OF_RANGE;
        };
        *credit = total;
        call.changed.notify_waiters();
        STATUS_OK
    })
    .unwrap_or_else(|message| {
        bundle.host.log_panic(&message, bundle.log);
        STATUS_INTERNAL
    })
}

unsafe extern "C" fn conduit_notify(ctx: *mut c_void, id: Handle, edge: u32) {
    let bundle = unsafe { &*ctx.cast::<Bundle>() };
    if let Err(message) = contain(bundle.host.bundle_id, || {
        if let Some(callbacks) = &bundle.callbacks {
            (callbacks.conduit_notify)(id, edge);
        }
    }) {
        bundle.host.log_panic(&message, bundle.log);
    }
}

unsafe extern "C" fn release_handles(ctx: *mut c_void, ids: *const Handle, len: usize) {
    let bundle = unsafe { &*ctx.cast::<Bundle>() };
    if let Err(message) = contain(bundle.host.bundle_id, || {
        if let (Some(callbacks), Some(ids)) = (&bundle.callbacks, unsafe { slice(ids, len) }) {
            (callbacks.release_handles)(ids);
        }
    }) {
        bundle.host.log_panic(&message, bundle.log);
    }
}

unsafe extern "C" fn finish(ctx: *mut c_void) -> StatusCode {
    // The host has revoked all table operations and drained every call.
    let bundle = unsafe { &mut *ctx.cast::<Bundle>() };
    contain(bundle.host.bundle_id, || {
        if !lock(&bundle.active).is_empty() {
            return STATUS_FAILED_PRECONDITION;
        }
        // Keep ctx valid on failure. Each potentially panicking destructor
        // runs before the remaining context is disposed of.
        drop(bundle.runtime.take());
        drop(bundle.dispatch.take());
        drop(unsafe { Box::from_raw(ctx.cast::<Bundle>()) });
        STATUS_OK
    })
    .unwrap_or(STATUS_INTERNAL)
}

// The message owner keeps these borrowed descriptors and their backing bytes
// alive together through completion (requests) or callback return (replies).
fn borrowed_attachments(attachments: &[AttachmentData]) -> Vec<Attachment> {
    attachments
        .iter()
        .map(|data| Attachment {
            kind: ATTACHMENT_BORROWED,
            bytes: bytes(&data.bytes),
            slab_id: 0,
            media: data.media,
        })
        .collect()
}

fn attachment_table(descriptors: &[Attachment]) -> Attachments {
    Attachments {
        ptr: descriptors.as_ptr(),
        len: descriptors.len(),
    }
}

unsafe fn receive_attachments(attachments: Attachments, host: Host) -> Option<Vec<AttachmentData>> {
    struct Release(Attachments, Host);
    impl Drop for Release {
        fn drop(&mut self) {
            unsafe { release_slabs(self.0, self.1) };
        }
    }
    let _release = Release(attachments, host);
    unsafe { slice(attachments.ptr, attachments.len) }?
        .iter()
        .map(|item| {
            if !matches!(item.kind, ATTACHMENT_BORROWED | ATTACHMENT_SLAB) {
                return None;
            }
            let data = unsafe { slice(item.bytes.ptr, item.bytes.len) }?;
            Some(AttachmentData {
                media: item.media,
                bytes: data.to_vec(),
            })
        })
        .collect()
}

unsafe fn release_slabs(attachments: Attachments, host: Host) {
    if let Some(release) = host.release
        && let Some(items) = unsafe { slice(attachments.ptr, attachments.len) }
    {
        for item in items {
            if item.kind == ATTACHMENT_SLAB {
                unsafe { release(host.ctx, item.slab_id) };
            }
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

unsafe fn slice<'a, T>(pointer: *const T, len: usize) -> Option<&'a [T]> {
    if len == 0 {
        Some(&[])
    } else if pointer.is_null() || len > isize::MAX as usize / size_of::<T>() {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(pointer, len) })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context as TaskContext, Poll, Wake, Waker};

    #[test]
    fn panicking_unary_waker_cannot_unwind_through_bundle_completion() {
        struct PanickingWaker;
        impl Wake for PanickingWaker {
            fn wake(self: Arc<Self>) {
                panic!("bundle terminal waker");
            }
        }
        unsafe extern "C" fn unused_call(
            _: *mut c_void,
            _: *const CallHeader,
            _: CompleteFn,
            _: *mut c_void,
            _: Option<FrameFn>,
            _: *mut Cancel,
        ) {
        }

        let (send, receive) = oneshot::channel();
        let request = Box::new(Reverse {
            id: 1,
            host: Host {
                ctx: ptr::null_mut(),
                call: unused_call,
                cancel: None,
                release: None,
                alloc: None,
                counted: None,
                bundle_id: "acme/waker",
            },
            packet: Packet::default(),
            descriptors: Vec::new(),
            frames: None,
            send,
        });
        let mut receive = std::pin::pin!(receive);
        let waker = Waker::from(Arc::new(PanickingWaker));
        assert!(matches!(
            receive.as_mut().poll(&mut TaskContext::from_waker(&waker)),
            Poll::Pending
        ));
        let status = Status {
            code: STATUS_OK,
            message: EMPTY,
            detail: EMPTY,
        };
        unsafe {
            reverse_complete(
                Box::into_raw(request).cast(),
                1,
                &status,
                EMPTY,
                ptr::null(),
            );
        }
        match receive
            .as_mut()
            .poll(&mut TaskContext::from_waker(Waker::noop()))
        {
            Poll::Ready(Ok(response)) => assert_eq!(response.code, STATUS_OK),
            other => panic!("unexpected completion {other:?}"),
        }
    }
}
