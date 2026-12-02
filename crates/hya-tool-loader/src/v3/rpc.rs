use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::{future::Future, pin::Pin, ptr};

use futures::FutureExt as _;
use hya_native_v3_wire::handles::{HandleIdentity, HandleTable};

pub(super) type HostObject = Arc<dyn std::any::Any + Send + Sync>;
use tokio::sync::{Notify, oneshot};

use super::ffi;
use super::payload::{BorrowedPayload, EncodedPayload, Payload, Slabs, bytes, discard, slice};

/// The application fields in a v3 call header.
#[derive(Clone, Copy, Debug)]
pub struct CallOptions {
    /// Numeric interface ID.
    pub interface_id: u32,
    /// Numeric method ID within the interface.
    pub method_id: u32,
    /// Protobuf or protojson.
    pub encoding: u32,
    /// Absolute monotonic deadline, or zero.
    pub deadline_mono_ns: u64,
    /// Total run budget in nanoseconds, or zero.
    pub budget_ns: u64,
    /// Authority minted by the host for the call, or zero.
    pub context_token: ffi::Handle,
}

/// A terminal reply. Status detail uses the original call's encoding.
#[derive(Debug)]
pub struct Reply {
    /// C ABI status code.
    pub code: ffi::StatusCode,
    /// UTF-8 diagnostic.
    pub message: String,
    /// Encoded error detail, if any.
    pub detail: Vec<u8>,
    /// Encoded response and attachments.
    pub payload: Payload,
}

impl Reply {
    /// Build a reply with no diagnostic, detail, or attachments.
    pub fn new(code: ffi::StatusCode, message: Vec<u8>) -> Self {
        Self {
            code,
            message: String::new(),
            detail: Vec::new(),
            payload: Payload {
                message,
                attachments: Vec::new(),
            },
        }
    }

    fn status(code: ffi::StatusCode) -> Self {
        Self::new(code, Vec::new())
    }
}

/// A stream delivery with its charge in item credits.
#[derive(Debug)]
pub struct Frame {
    /// ID of the originating call.
    pub call_id: u64,
    /// Number of credits consumed.
    pub item_count: u64,
    /// Encoded batch and attachments.
    pub payload: Payload,
}

/// Runs on the host executor after FFI admission. Implementations must await
/// their call-local work before returning the terminal reply.
pub type HostDispatch =
    dyn Fn(Incoming, Payload) -> Pin<Box<dyn Future<Output = Reply> + Send>> + Send + Sync;

/// Host interfaces available for negotiation and their application dispatcher.
#[derive(Clone, Default)]
pub struct HostRpc {
    /// Fully qualified interface name, wire ID, and offered revision.
    pub interfaces: Vec<(&'static str, u32, u32)>,
    /// Handler for granted interfaces.
    pub dispatch: Option<Arc<HostDispatch>>,
}

#[derive(Clone, Copy)]
pub(super) enum FrameCallback {
    Legacy(ffi::FrameFn),
    Counted(ffi::FrameBatchFn),
}

#[derive(Clone, Copy)]
struct Callback {
    complete: ffi::CompleteFn,
    user: *mut c_void,
    frame: Option<FrameCallback>,
}

// SAFETY: v3 lenders keep user live through terminal completion and callbacks
// can run on any thread. Incoming serializes all uses of user per call.
unsafe impl Send for Callback {}
// SAFETY: Same invariant as Send.
unsafe impl Sync for Callback {}

impl Callback {
    fn complete(self, id: u64, reply: Reply, slabs: &Slabs) {
        let encoded = EncodedPayload::new(reply.payload, slabs);
        let status = ffi::Status {
            code: encoded.as_ref().err().copied().unwrap_or(reply.code),
            message: bytes(reply.message.as_bytes()),
            detail: bytes(&reply.detail),
        };
        let (message, attachments) = match &encoded {
            Ok(payload) => (payload.message(), payload.attachments()),
            Err(_) => (
                super::payload::EMPTY,
                ffi::Attachments {
                    ptr: ptr::null(),
                    len: 0,
                },
            ),
        };
        // SAFETY: terminal ownership of user is transferred exactly once.
        unsafe { (self.complete)(self.user, id, &status, message, &attachments) };
    }
}

#[derive(Default)]
struct Credit {
    remaining: u64,
    cancelled: bool,
    terminal: bool,
}

struct InboundCall {
    id: u64,
    callback: Callback,
    state: Mutex<Credit>,
    changed: Notify,
    delivery: tokio::sync::Mutex<()>,
    slabs: Arc<Slabs>,
    handles: Arc<HandleTable<HostObject>>,
}

/// Application view of a reverse call. Clones may share a stream producer.
#[derive(Clone)]
pub struct Incoming {
    /// Call header options.
    pub options: CallOptions,
    inner: Arc<InboundCall>,
}

impl InboundCall {
    fn cancel(&self) {
        let mut state = lock(&self.state);
        if !state.terminal && !state.cancelled {
            state.cancelled = true;
            self.changed.notify_waiters();
        }
    }

    fn grant(&self, credits: u64) -> ffi::StatusCode {
        let mut state = lock(&self.state);
        if state.terminal {
            return ffi::STATUS_NOT_FOUND;
        }
        if state.cancelled {
            return ffi::STATUS_CANCELLED;
        }
        if !matches!(self.callback.frame, Some(FrameCallback::Counted(_))) {
            return ffi::STATUS_FAILED_PRECONDITION;
        }
        let Some(total) = state.remaining.checked_add(credits) else {
            return ffi::STATUS_OUT_OF_RANGE;
        };
        state.remaining = total;
        self.changed.notify_waiters();
        ffi::STATUS_OK
    }
}

impl Incoming {
    /// Call ID chosen by the bundle.
    pub fn call_id(&self) -> u64 {
        self.inner.id
    }

    /// Export an object with an explicit peer release obligation.
    pub fn export_handle(&self, object: HostObject) -> Option<HandleIdentity> {
        let state = lock(&self.inner.state);
        if state.cancelled || state.terminal {
            return None;
        }
        self.inner.handles.insert(object)
    }

    /// Resolve a host-owned object. A live Arc stays valid across peer release.
    pub fn host_handle(&self, id: ffi::Handle) -> Option<HostObject> {
        self.inner.handles.get(id)
    }

    /// Wait for advisory cancellation. The handler is responsible for ending
    /// its work and returning so the request and callback can be released.
    pub async fn cancelled(&self) {
        loop {
            let changed = self.inner.changed.notified();
            let res = {
                let state = lock(&self.inner.state);
                state.cancelled || state.terminal
            };
            if res {
                return;
            }
            changed.await;
        }
    }

    /// Wait for enough item credits, then deliver one frame batch. Errors are
    /// C status codes. A rejected batch never invokes the callback.
    pub async fn send_frame(
        &self,
        item_count: u64,
        payload: Payload,
    ) -> Result<(), ffi::StatusCode> {
        let Some(frame) = self.inner.callback.frame else {
            return Err(ffi::STATUS_FAILED_PRECONDITION);
        };
        if item_count == 0 {
            return Err(ffi::STATUS_INVALID_ARGUMENT);
        }
        loop {
            let changed = self.inner.changed.notified();
            let delivery = self.inner.delivery.lock().await;
            {
                let mut state = lock(&self.inner.state);
                if state.cancelled || state.terminal {
                    return Err(ffi::STATUS_CANCELLED);
                }
                let left = match frame {
                    FrameCallback::Legacy(_) => Some(state.remaining),
                    FrameCallback::Counted(_) => state.remaining.checked_sub(item_count),
                };
                if let Some(left) = left {
                    let encoded = EncodedPayload::new(payload, &self.inner.slabs)?;
                    state.remaining = left;
                    drop(state);
                    let user = self.inner.callback.user;
                    let id = self.call_id();
                    let message = encoded.message();
                    let attachments = encoded.attachments();
                    // SAFETY: delivery excludes other frames and completion. The
                    // frame admission above linearizes against cancellation.
                    unsafe {
                        match frame {
                            FrameCallback::Legacy(cb) => cb(user, id, message, &attachments),
                            FrameCallback::Counted(cb) => {
                                cb(user, id, message, &attachments, item_count)
                            }
                        }
                    }
                    return Ok(());
                }
            }
            drop(delivery);
            changed.await;
        }
    }

    async fn complete(&self, mut reply: Reply) {
        let _delivery = self.inner.delivery.lock().await;
        {
            let mut state = lock(&self.inner.state);
            state.terminal = true;
            if state.cancelled {
                reply = Reply::status(ffi::STATUS_CANCELLED);
            }
        }
        self.inner.changed.notify_waiters();
        self.inner
            .callback
            .complete(self.call_id(), reply, &self.inner.slabs);
    }
}

#[derive(Default)]
struct InboundState {
    grants: HashSet<u32>,
    encodings: Vec<i32>,
    dispatch: Option<Arc<HostDispatch>>,
    accepting: bool,
    active: HashMap<u64, Arc<InboundCall>>,
}

pub(super) struct Inbound {
    state: Mutex<InboundState>,
    changed: Notify,
    pub(super) slabs: Arc<Slabs>,
    handles: Arc<HandleTable<HostObject>>,
    pub(super) runtime: tokio::runtime::Handle,
}

impl Inbound {
    pub(super) fn new(
        runtime: tokio::runtime::Handle,
        slabs: Arc<Slabs>,
        handles: Arc<HandleTable<HostObject>>,
    ) -> Self {
        Self {
            state: Mutex::default(),
            changed: Notify::new(),
            slabs,
            runtime,
            handles,
        }
    }

    pub(super) fn activate(
        &self,
        dispatch: Option<Arc<HostDispatch>>,
        grants: HashSet<u32>,
        encodings: Vec<i32>,
    ) {
        let mut state = lock(&self.state);
        state.accepting = true;
        state.dispatch = dispatch;
        state.grants = grants;
        state.encodings = encodings;
    }

    pub(super) fn clear_dispatch(&self) {
        let dispatch = lock(&self.state).dispatch.take();
        drop(dispatch);
    }

    fn admit(
        &self,
        id: u64,
        options: CallOptions,
        call: Arc<InboundCall>,
    ) -> Result<Arc<HostDispatch>, ffi::StatusCode> {
        let mut state = lock(&self.state);
        if !state.accepting {
            return Err(ffi::STATUS_UNAVAILABLE);
        }
        if !state.encodings.contains(&(options.encoding as i32)) {
            return Err(ffi::STATUS_INVALID_ARGUMENT);
        }
        let dispatch = state
            .dispatch
            .as_ref()
            .filter(|_| state.grants.contains(&options.interface_id))
            .cloned()
            .ok_or(ffi::STATUS_UNIMPLEMENTED)?;
        if state.active.contains_key(&id) {
            return Err(ffi::STATUS_ALREADY_EXISTS);
        }
        state.active.insert(id, call);
        Ok(dispatch)
    }

    pub(super) fn cancel(&self, id: u64) {
        if let Some(call) = lock(&self.state).active.get(&id) {
            call.cancel();
        }
    }

    pub(super) fn grant(&self, id: u64, credits: u64) -> ffi::StatusCode {
        lock(&self.state)
            .active
            .get(&id)
            .map_or(ffi::STATUS_NOT_FOUND, |call| call.grant(credits))
    }

    pub(super) fn close(&self) {
        let mut state = lock(&self.state);
        state.accepting = false;
        for call in state.active.values() {
            call.cancel();
        }
    }

    pub(super) async fn drained(&self) {
        loop {
            let changed = self.changed.notified();
            if lock(&self.state).active.is_empty() {
                return;
            }
            changed.await;
        }
    }

    pub(super) unsafe fn invoke(
        self: &Arc<Self>,
        header: *const ffi::CallHeader,
        complete: ffi::CompleteFn,
        user: *mut c_void,
        frame: Option<FrameCallback>,
        out_cancel: *mut ffi::Cancel,
    ) {
        let callback = Callback {
            complete,
            user,
            frame,
        };
        if !out_cancel.is_null() {
            unsafe { out_cancel.write(0) };
        }
        if header.is_null()
            || (unsafe { (*header).struct_size } as usize) < ffi::CALL_HEADER_V3_0_SIZE
        {
            callback.complete(0, Reply::status(ffi::STATUS_INVALID_ARGUMENT), &self.slabs);
            return;
        }
        // Copy the fixed prefix. The header itself need only live through invoke.
        let header = unsafe { header.read() };
        let options = CallOptions {
            interface_id: header.interface_id,
            method_id: header.method_id,
            encoding: header.encoding,
            deadline_mono_ns: header.deadline_mono_ns,
            budget_ns: header.budget_ns,
            context_token: header.context_token,
        };
        let id = header.call_id;
        if id == 0
            || !matches!(
                header.encoding,
                ffi::ENCODING_PROTOBUF | ffi::ENCODING_PROTOJSON
            )
        {
            unsafe { discard(header.attachments, &self.slabs) };
            callback.complete(id, Reply::status(ffi::STATUS_INVALID_ARGUMENT), &self.slabs);
            return;
        }
        let request = BorrowedPayload(header.request, header.attachments);
        let inner = Arc::new(InboundCall {
            id,
            callback,
            state: Mutex::default(),
            changed: Notify::new(),
            delivery: tokio::sync::Mutex::new(()),
            slabs: Arc::clone(&self.slabs),
            handles: Arc::clone(&self.handles),
        });
        let dispatch = match self.admit(id, options, Arc::clone(&inner)) {
            Ok(dispatch) => dispatch,
            Err(code) => {
                unsafe { discard(header.attachments, &self.slabs) };
                callback.complete(id, Reply::status(code), &self.slabs);
                return;
            }
        };
        if !out_cancel.is_null() {
            unsafe { out_cancel.write(id) };
        }
        let endpoint = Arc::clone(self);
        self.runtime.spawn(async move {
            let call = Incoming { options, inner };
            // SAFETY: the peer lends this request until the terminal callback.
            let reply = if let Some(payload) = unsafe { request.receive(&endpoint.slabs) } {
                std::panic::AssertUnwindSafe(async { dispatch(call.clone(), payload).await })
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| Reply {
                        message: "panic in ABI v3 host dispatcher".into(),
                        ..Reply::status(ffi::STATUS_INTERNAL)
                    })
            } else {
                Reply::status(ffi::STATUS_INVALID_ARGUMENT)
            };
            call.complete(reply).await;
            lock(&endpoint.state).active.remove(&id);
            endpoint.changed.notify_waiters();
        });
    }
}

struct Pending {
    returned: bool,
    cancel_token: ffi::Cancel,
    completed: bool,
    cancelled: bool,
}

struct OutboundState {
    accepting: bool,
    callable: bool,
    active: HashMap<u64, Pending>,
}

pub(super) struct Outbound {
    table: ffi::BundleTable,
    call: ffi::CallFn,
    state: Mutex<OutboundState>,
    changed: Notify,
    slabs: Arc<Slabs>,
}

// SAFETY: the bundle table is immutable and usable across threads. The
// generation shuts native calls down before disposing of the table context.
unsafe impl Send for Outbound {}
// SAFETY: Same invariant as Send.
unsafe impl Sync for Outbound {}

/// A started invocation. Dropping the waiter leaves request storage with the
/// terminal callback. Use the client to signal cancellation.
pub struct Call {
    id: u64,
    result: oneshot::Receiver<Reply>,
}

impl Call {
    /// ID used by grant and cancel.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Await the terminal reply.
    pub async fn wait(self) -> Reply {
        self.result
            .await
            .unwrap_or_else(|_| Reply::status(ffi::STATUS_INTERNAL))
    }
}

struct OutboundCall {
    id: u64,
    request: EncodedPayload,
    reply: Mutex<Option<oneshot::Sender<Reply>>>,
    frame: Option<Box<dyn Fn(Frame) + Send + Sync>>,
    owner: Arc<Outbound>,
}

static NEXT_CALL: AtomicU64 = AtomicU64::new(1);

#[allow(deprecated)] // Keep the workspace MSRV.
pub(super) fn next_call_id() -> Option<u64> {
    NEXT_CALL
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .ok()
}

impl Outbound {
    pub(super) fn new(table: ffi::BundleTable, call: ffi::CallFn, slabs: Arc<Slabs>) -> Self {
        Self {
            table,
            call,
            slabs,
            changed: Notify::new(),
            state: Mutex::new(OutboundState {
                accepting: true,
                callable: true,
                active: HashMap::new(),
            }),
        }
    }

    pub(super) fn invoke(
        self: &Arc<Self>,
        options: CallOptions,
        payload: Payload,
        frame: Option<Box<dyn Fn(Frame) + Send + Sync>>,
        teardown: bool,
    ) -> Result<Call, ffi::StatusCode> {
        let id = next_call_id().ok_or(ffi::STATUS_RESOURCE_EXHAUSTED)?;
        let request = {
            let mut state = lock(&self.state);
            if !state.callable || (!state.accepting && !teardown) {
                return Err(ffi::STATUS_UNAVAILABLE);
            }
            if frame.is_some()
                && (self.table.invoke.is_none()
                    || self.table.cancel_call.is_none()
                    || self.table.grant.is_none())
            {
                return Err(ffi::STATUS_UNIMPLEMENTED);
            }
            let request = EncodedPayload::new(payload, &self.slabs)?;
            state.active.insert(
                id,
                Pending {
                    returned: false,
                    cancel_token: 0,
                    completed: false,
                    cancelled: false,
                },
            );
            request
        };
        let (reply, result) = oneshot::channel();
        let call = Arc::new(OutboundCall {
            id,
            request,
            reply: Mutex::new(Some(reply)),
            frame,
            owner: Arc::clone(self),
        });
        let header = ffi::CallHeader {
            struct_size: size_of::<ffi::CallHeader>() as u32,
            call_id: id,
            interface_id: options.interface_id,
            method_id: options.method_id,
            encoding: options.encoding,
            deadline_mono_ns: options.deadline_mono_ns,
            budget_ns: options.budget_ns,
            context_token: options.context_token,
            request: call.request.message(),
            attachments: call.request.attachments(),
        };
        let frame_cb = call
            .frame
            .as_ref()
            .map(|_| outbound_frame as ffi::FrameBatchFn);
        // The callback owns a reference irrespective of the waiter's lifetime.
        let user = Arc::into_raw(Arc::clone(&call)).cast_mut().cast();
        // SAFETY: the table was negotiated and this call is registered until
        // both invoke returns and the terminal callback finishes. The header
        // can be borrowed only through invoke, and its slices live on the Arc.
        let mut cancel = 0;
        unsafe {
            if let Some(invoke) = self
                .table
                .invoke
                .filter(|_| self.table.cancel_call.is_some())
            {
                invoke(self.table.ctx, &header, outbound_complete, user, frame_cb);
            } else {
                (self.call)(
                    self.table.ctx,
                    &header,
                    outbound_complete,
                    user,
                    None,
                    &mut cancel,
                );
            }
        };
        let mut state = lock(&self.state);
        if let Some(pending) = state.active.get_mut(&id) {
            pending.returned = true;
            pending.cancel_token = cancel;
            if pending.completed {
                state.active.remove(&id);
                self.changed.notify_waiters();
            } else if pending.cancelled {
                self.signal_cancel(id, pending.cancel_token);
            }
        }
        Ok(Call { id, result })
    }

    fn signal_cancel(&self, id: u64, token: ffi::Cancel) {
        // Called with the state lock held. Cancel is a nonblocking signal and
        // the foreign implementation cannot invoke callbacks inline.
        if let Some(cancel) = self
            .table
            .cancel_call
            .filter(|_| self.table.invoke.is_some())
        {
            unsafe { cancel(self.table.ctx, id) };
        } else if let Some(cancel) = self.table.cancel.filter(|_| token != 0) {
            unsafe { cancel(self.table.ctx, token) };
        }
    }

    pub(super) fn cancel(&self, id: u64) {
        if let Some(pending) = lock(&self.state).active.get_mut(&id)
            && !pending.completed
            && !pending.cancelled
        {
            pending.cancelled = true;
            if pending.returned {
                self.signal_cancel(id, pending.cancel_token);
            }
        }
    }

    pub(super) fn close(&self) {
        let mut state = lock(&self.state);
        state.accepting = false;
        for (&id, pending) in &mut state.active {
            if !pending.completed && !pending.cancelled {
                pending.cancelled = true;
                if pending.returned {
                    self.signal_cancel(id, pending.cancel_token);
                }
            }
        }
    }

    pub(super) async fn drained(&self) {
        loop {
            let changed = self.changed.notified();
            if lock(&self.state).active.is_empty() {
                return;
            }
            changed.await;
        }
    }

    pub(super) fn grant(&self, id: u64, credits: u64) -> ffi::StatusCode {
        let state = lock(&self.state);
        if state
            .active
            .get(&id)
            .is_none_or(|pending| pending.completed || !pending.returned)
        {
            return ffi::STATUS_NOT_FOUND;
        }
        self.table.grant.map_or(ffi::STATUS_UNIMPLEMENTED, |grant| {
            // SAFETY: the active-call guard keeps the table live. No inline callback.
            unsafe { grant(self.table.ctx, id, credits) }
        })
    }

    pub(super) fn release(&self, handles: &[ffi::Handle]) -> ffi::StatusCode {
        self.release_inner(handles, false)
    }

    pub(super) fn release_for_teardown(&self, handles: &[ffi::Handle]) -> ffi::StatusCode {
        self.release_inner(handles, true)
    }

    fn release_inner(&self, handles: &[ffi::Handle], teardown: bool) -> ffi::StatusCode {
        let state = lock(&self.state);
        if !state.callable || (!state.accepting && !teardown) {
            return ffi::STATUS_UNAVAILABLE;
        }
        self.table
            .release_handles
            .map_or(ffi::STATUS_UNIMPLEMENTED, |release| {
                // SAFETY: the state lock serializes release with finish.
                unsafe { release(self.table.ctx, handles.as_ptr(), handles.len()) };
                ffi::STATUS_OK
            })
    }

    pub(super) async fn finish(
        self: &Arc<Self>,
        runtime: &tokio::runtime::Handle,
    ) -> Option<ffi::StatusCode> {
        self.disable();
        let finish = self.table.finish?;
        let outbound = Arc::clone(self);
        let result = runtime
            .spawn_blocking(move || {
                // SAFETY: ordinary admission and teardown calls have drained.
                // Disabling the table excludes any further calls into the context.
                unsafe { finish(outbound.table.ctx) }
            })
            .await;
        Some(result.unwrap_or(ffi::STATUS_INTERNAL))
    }

    pub(super) fn disable(&self) {
        lock(&self.state).callable = false;
    }
}

unsafe extern "C" fn outbound_frame(
    user: *mut c_void,
    id: u64,
    message: ffi::Bytes,
    attachments: *const ffi::Attachments,
    item_count: u64,
) {
    // SAFETY: the peer serializes frames before terminal completion, which
    // still owns the raw Arc. Received slices are valid through this callback.
    let call = unsafe { &*user.cast::<OutboundCall>() };
    if let Some(payload) = unsafe { receive(message, attachments, &call.owner.slabs) }
        && let Some(frame) = &call.frame
        && id == call.id
        && item_count != 0
    {
        // An application subscriber must never unwind through extern C.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            frame(Frame {
                call_id: id,
                item_count,
                payload,
            })
        }));
    }
}

unsafe extern "C" fn outbound_complete(
    user: *mut c_void,
    id: u64,
    status: *const ffi::Status,
    message: ffi::Bytes,
    attachments: *const ffi::Attachments,
) {
    // SAFETY: exactly one terminal callback takes the Arc given to invoke.
    let call = unsafe { Arc::from_raw(user.cast::<OutboundCall>()) };
    let payload = unsafe { receive(message, attachments, &call.owner.slabs) };
    let reply = (|| {
        let status = unsafe { status.as_ref() }?;
        let text = unsafe { slice(status.message.ptr, status.message.len) }?;
        let detail = unsafe { slice(status.detail.ptr, status.detail.len) }?;
        (id == call.id).then_some(Reply {
            code: status.code,
            message: String::from_utf8_lossy(text).into_owned(),
            detail: detail.to_vec(),
            payload: payload?,
        })
    })()
    .unwrap_or_else(|| Reply::status(ffi::STATUS_DATA_LOSS));
    if let Some(waiter) = lock(&call.reply).take() {
        let _ = waiter.send(reply);
    }
    let owner = Arc::clone(&call.owner);
    let id = call.id;
    drop(call);
    let mut state = lock(&owner.state);
    if let Some(pending) = state.active.get_mut(&id) {
        pending.completed = true;
        if pending.returned {
            state.active.remove(&id);
            owner.changed.notify_waiters();
        }
    }
}

unsafe fn receive(
    message: ffi::Bytes,
    attachments: *const ffi::Attachments,
    slabs: &Slabs,
) -> Option<Payload> {
    let descriptors = unsafe { attachments.as_ref().copied() }.unwrap_or(ffi::Attachments {
        ptr: ptr::null(),
        len: 0,
    });
    unsafe { Payload::receive(message, descriptors, slabs) }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
