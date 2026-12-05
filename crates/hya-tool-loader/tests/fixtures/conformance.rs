//! Protobuf peer for the same profile as conformance.c.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::SeqCst};

use hya_native_v3_wire::{
    bundle_runtime::{self, AttachmentData, Config, Request, Response},
    dispatch::*,
    ffi::*,
    wire::{self, bundle::*, handshake::*},
};
use prost::Message;

const SESSION_STORE: &str = "hya.native.v3.host.SessionStore";
const CATALOG_READER: &str = "hya.native.v3.host.CatalogReader";
const STREAM: u32 = 4096;
const CONDUIT_BYTES: &[u8] = b"\xff\0\xc0";

// The probe runs one generation at a time. Entry resets the fixture's state.
static HOST: AtomicUsize = AtomicUsize::new(0);
static RELEASED: AtomicU8 = AtomicU8::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
static NEGOTIATED: AtomicBool = AtomicBool::new(false);
static CATALOG_AVAILABLE: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
static WAITING: AtomicU64 = AtomicU64::new(0);
static READABLE: std::sync::Mutex<Handle> = std::sync::Mutex::new(0);
static READY: std::sync::Condvar = std::sync::Condvar::new();

fn host() -> *const HostTable {
    HOST.load(SeqCst) as *const HostTable
}

fn describe() -> DescribeResponse {
    DescribeResponse {
        bundle_id: "test/conformance-rust".into(),
        bundle_version: "1.0.0".into(),
        sdk: "Rust".into(),
        encodings: vec![ENCODING_PROTOBUF as i32],
        concurrency: Concurrency::Concurrent as i32,
        requires: vec![InterfaceRequirement {
            interface: SESSION_STORE.into(),
            min_revision: 1,
            ..Default::default()
        }],
        optional: vec![InterfaceRequirement {
            interface: CATALOG_READER.into(),
            min_revision: 2,
            ..Default::default()
        }],
        exports: [
            (INTERFACE_SERVICE, "hya.native.v3.bundle.Service", u64::MAX),
            (STREAM, "hya.conformance.Stream", 3),
        ]
        .into_iter()
        .map(|(interface_id, name, handle)| Export {
            interface: name.into(),
            interface_id,
            revision: 1,
            handle,
            ..Default::default()
        })
        .collect(),
        registrations: vec![Registration {
            handle: 2,
            interface_id: INTERFACE_TOOL,
            descriptor: Some(registration::Descriptor::Tool(ToolRegistration {
                schema: Some(wire::ToolSchema {
                    name: "conformance".into(),
                    description: "Conformance probe".into(),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        }],
        ..Default::default()
    }
}

fn parse<M: Message + Default>(request: &Request<'_>) -> Result<M, StatusCode> {
    M::decode(request.payload.as_slice()).map_err(|_| STATUS_INVALID_ARGUMENT)
}

fn check_handle(handle: u64, expected: u64, bit: u8) -> Result<(), StatusCode> {
    if handle != expected {
        Err(STATUS_INVALID_ARGUMENT)
    } else if RELEASED.load(SeqCst) & (1 << bit) != 0 {
        Err(STATUS_NOT_FOUND)
    } else if !NEGOTIATED.load(SeqCst) {
        Err(STATUS_FAILED_PRECONDITION)
    } else {
        Ok(())
    }
}

#[derive(Clone, PartialEq, Message)]
struct StreamItems {
    #[prost(uint32, repeated, tag = "1")]
    items: Vec<u32>,
}

async fn dispatch(mut request: Request<'_>) -> Result<Response, StatusCode> {
    if request.context.encoding != ENCODING_PROTOBUF {
        return Err(STATUS_INVALID_ARGUMENT);
    }
    let response = match (request.interface, request.method) {
        (INTERFACE_HANDSHAKE, HANDSHAKE_DESCRIBE) => describe().encode_to_vec(),
        (INTERFACE_HANDSHAKE, HANDSHAKE_NEGOTIATE) => {
            let negotiation: NegotiateRequest = parse(&request)?;
            let granted = negotiation.encoding == ENCODING_PROTOBUF as i32
                && negotiation.granted.iter().any(|grant| {
                    grant.interface == SESSION_STORE
                        && grant.interface_id == INTERFACE_SESSION_STORE
                        && grant.revision >= 1
                });
            NEGOTIATED.store(granted, SeqCst);
            CATALOG_AVAILABLE.store(
                negotiation.granted.iter().any(|grant| {
                    grant.interface == CATALOG_READER
                        && grant.interface_id == INTERFACE_CATALOG_READER
                        && grant.revision >= 2
                }),
                SeqCst,
            );
            if !granted {
                return Err(STATUS_FAILED_PRECONDITION);
            }
            vec![]
        }
        (INTERFACE_SERVICE, method) => {
            check_handle(parse::<ExportRef>(&request)?.handle, u64::MAX, 1)?;
            match method {
                SERVICE_START | SERVICE_STOP => {
                    STARTED.store(method == SERVICE_START, SeqCst);
                    vec![]
                }
                SERVICE_HEALTH => HealthResponse {
                    healthy: STARTED.load(SeqCst),
                    ..Default::default()
                }
                .encode_to_vec(),
                SERVICE_CANCEL_SESSION | SERVICE_WAIT_SESSION_IDLE => {
                    if parse::<ServiceSession>(&request)?.session != "idle" {
                        return Err(STATUS_INVALID_ARGUMENT);
                    }
                    vec![]
                }
                _ => return Err(STATUS_UNIMPLEMENTED),
            }
        }
        (INTERFACE_TOOL, TOOL_CANCEL_OPERATION) => {
            let request: CancelOperationRequest = parse(&request)?;
            check_handle(request.handle, 2, 2)?;
            let id = WAITING.load(SeqCst);
            if request.operation_id != "wait" || id == 0 {
                return Err(STATUS_NOT_FOUND);
            }
            // The waiting operation is tracked before dispatch, as cancellation may
            // arrive before the executor has polled SubmitBatch.
            unsafe { CANCEL.get().unwrap()(CONTEXT.load(SeqCst) as *mut c_void, id) };
            vec![]
        }
        (INTERFACE_TOOL, TOOL_SUBMIT_BATCH) => {
            let call: SubmitBatchRequest = parse(&request)?;
            check_handle(call.handle, 2, 2)?;
            let [item] = call.calls.as_slice() else {
                return Err(STATUS_INVALID_ARGUMENT);
            };
            if item.operation_id == "wait" {
                request.cancelled().await;
                return Err(STATUS_CANCELLED);
            }
            let session = if item.operation_id == "reverse-error" {
                "conformance-error"
            } else {
                "conformance"
            };
            let mut payload = wire::SessionRef {
                session: session.into(),
            }
            .encode_to_vec();
            payload.extend([0xf8, 0x07, 1]);
            let reverse = request
                .call_host(
                    INTERFACE_SESSION_STORE,
                    SESSION_STORE_SESSION_EXISTS,
                    payload,
                )
                .await;
            if reverse.code != STATUS_OK {
                return Err(reverse.code);
            }
            if !wire::host::SessionExistsResponse::decode(reverse.payload.as_slice())
                .is_ok_and(|response| response.exists)
            {
                return Err(STATUS_DATA_LOSS);
            }
            let arguments = item
                .call
                .as_ref()
                .and_then(|call| call.arguments.as_ref())
                .ok_or(STATUS_INVALID_ARGUMENT)?;
            let packet = request.take_packet();
            let input = packet.attachment(arguments).map_err(|error| error.code)?;
            return Ok(Response {
                attachments: vec![AttachmentData {
                    media: input.media,
                    bytes: input.bytes.clone(),
                }],
                ..Response::ok(
                    SubmitBatchResponse {
                        completions: vec![ToolCompletion {
                            operation_id: item.operation_id.clone(),
                            result: Some(wire::ToolResult {
                                outcome: Some(wire::tool_result::Outcome::Output(
                                    wire::AttachmentRef { index: 0 },
                                )),
                                ..Default::default()
                            }),
                        }],
                    }
                    .encode_to_vec(),
                )
            });
        }
        (STREAM, 1) => {
            check_handle(parse::<ExportRef>(&request)?.handle, 3, 3)?;
            for items in [vec![1, 2], vec![3, 4]] {
                request
                    .frame(2, &StreamItems { items }.encode_to_vec())
                    .await?;
            }
            vec![]
        }
        (STREAM, 2) => {
            let mut payload = parse::<wire::SessionFence>(&request)?.encode_to_vec();
            payload.extend([0xf8, 0x07, 1]);
            payload
        }
        (STREAM, 3 | 4) => {
            check_handle(parse::<ExportRef>(&request)?.handle, 3, 3)?;
            open_conduit(request.method, request.context.context_token)?.encode_to_vec()
        }
        (STREAM, 5 | 6) => {
            close_conduit(request.method, parse::<wire::ConduitRef>(&request)?.id)?;
            vec![]
        }
        (STREAM, 7) => {
            check_handle(parse::<ExportRef>(&request)?.handle, 3, 3)?;
            if !CATALOG_AVAILABLE.load(SeqCst) {
                return Err(STATUS_UNIMPLEMENTED);
            }
            vec![]
        }
        _ => return Err(STATUS_UNIMPLEMENTED),
    };
    Ok(Response::ok(response))
}

fn check(code: StatusCode) -> Result<(), StatusCode> {
    if code == STATUS_OK { Ok(()) } else { Err(code) }
}

fn open_conduit(method: u32, token: Handle) -> Result<wire::ConduitRef, StatusCode> {
    let host = host();
    let batch_end = core::mem::offset_of!(HostTable, conduit_drain_batch)
        + size_of::<Option<ConduitDrainBatchFn>>();
    // SAFETY: entry lends the prefix through finish.
    if (unsafe { (*host).struct_size } as usize) < batch_end {
        return Err(STATUS_UNIMPLEMENTED);
    }
    // Only access fields covered by the checked size.
    let (open, push, drain) = unsafe {
        (
            (*host).conduit_open_batch,
            (*host).conduit_push_batch,
            (*host).conduit_drain_batch,
        )
    };
    if open.is_none() || push.is_none() || drain.is_none() {
        return Err(STATUS_UNIMPLEMENTED);
    }
    let direction = if method == 3 {
        BUNDLE_TO_HOST
    } else {
        HOST_TO_BUNDLE
    };
    let config = ConduitConfig {
        struct_size: size_of::<ConduitConfig>() as u32,
        direction,
        delivery_class: DELIVERY_LOSSLESS_ORDERED,
        record_kind: 1,
        session_byte_cap: 1024,
        global_byte_cap: 2048,
        session_record_cap: 2,
        global_record_cap: 4,
    };
    let mut id = 0;
    // SAFETY: the table lives through finish and all arguments are initialized.
    unsafe { check(open.unwrap()((*host).ctx, token, &config, &mut id))? };
    if method == 3 {
        let mut slab_id = 0;
        let mut slab = ptr::null_mut();
        unsafe {
            check((*host).alloc_batch_buf.unwrap()(
                (*host).ctx,
                CONDUIT_BYTES.len() + 1,
                &mut slab_id,
                &mut slab,
            ))?;
            ptr::copy_nonoverlapping(CONDUIT_BYTES.as_ptr(), slab.add(1), CONDUIT_BYTES.len());
        }
        let empty = ConduitRecordHeader {
            header_size: size_of::<ConduitRecordHeader>() as u32,
            kind: 1,
            flags: 0,
            session_id: 1,
            stream_id: 0,
            conflation_key: 0,
            seq: u64::MAX,
            slab_id: 0,
            slab_offset: 0,
            payload_len: 0,
        };
        let rows = [
            ConduitRecordHeader {
                seq: u64::MAX - 1,
                slab_id,
                slab_offset: 1,
                payload_len: CONDUIT_BYTES.len(),
                ..empty
            },
            empty,
        ];
        let mut pushed = ConduitPushBatchResult::default();
        let status = unsafe {
            push.unwrap()(
                (*host).ctx,
                id,
                rows.as_ptr().cast(),
                rows.len(),
                size_of::<ConduitRecordHeader>(),
                &mut pushed,
            )
        };
        if pushed.consumed == 0 {
            unsafe { (*host).release_batch_buf.unwrap()((*host).ctx, slab_id) };
        }
        check(status)?;
        if pushed.consumed != rows.len() {
            return Err(STATUS_DATA_LOSS);
        }
    }
    Ok(wire::ConduitRef {
        id,
        ..Default::default()
    })
}

fn close_conduit(method: u32, id: Handle) -> Result<(), StatusCode> {
    let host = host();
    // Methods 5 and 6 use a handle returned by a successful batch open.
    let batch_end = core::mem::offset_of!(HostTable, conduit_drain_batch)
        + size_of::<Option<ConduitDrainBatchFn>>();
    if (unsafe { (*host).struct_size } as usize) < batch_end {
        return Err(STATUS_UNIMPLEMENTED);
    }
    if method == 5 {
        drop(
            READY
                .wait_while(READABLE.lock().unwrap(), |ready| *ready != id)
                .unwrap(),
        );
        let mut rows = [std::mem::MaybeUninit::<ConduitRead>::uninit(); 2];
        let mut len = 0;
        unsafe {
            check((*host).conduit_drain_batch.unwrap()(
                (*host).ctx,
                id,
                1,
                rows.as_mut_ptr().cast(),
                rows.len(),
                &mut len,
            ))?;
            if len != rows.len() {
                return Err(STATUS_DATA_LOSS);
            }
            let [first, second] = rows.map(|row| row.assume_init());
            let contents = std::slice::from_raw_parts(first.payload.ptr, first.payload.len);
            let valid = contents == CONDUIT_BYTES
                && first.header.seq == u64::MAX - 1
                && second.header.seq == u64::MAX
                && second.header.slab_id == 0;
            (*host).release_batch_bufs.unwrap()((*host).ctx, &first.header.slab_id, 1);
            if !valid {
                return Err(STATUS_DATA_LOSS);
            }
        }
    }
    let mut closed = ConduitCloseResult {
        undelivered_lossless: 0,
    };
    unsafe { check((*host).conduit_close.unwrap()((*host).ctx, id, &mut closed))? };
    if closed.undelivered_lossless == 0 {
        Ok(())
    } else {
        Err(STATUS_DATA_LOSS)
    }
}

unsafe extern "C" fn notify(_: *mut c_void, id: Handle, edge: u32) {
    if edge == CONDUIT_READABLE {
        *READABLE.lock().unwrap() = id;
        READY.notify_one();
    }
}

unsafe extern "C" fn release_handles(_: *mut c_void, handles: *const Handle, len: usize) {
    for handle in unsafe { std::slice::from_raw_parts(handles, len) } {
        match *handle {
            u64::MAX => RELEASED.fetch_or(1 << 1, SeqCst),
            2 => RELEASED.fetch_or(1 << 2, SeqCst),
            3 => RELEASED.fetch_or(1 << 3, SeqCst),
            _ => continue,
        };
    }
}

struct Forward {
    complete: CompleteFn,
    user: *mut c_void,
}

unsafe extern "C" fn tool_complete(
    user: *mut c_void,
    id: u64,
    status: *const Status,
    response: Bytes,
    attachments: *const Attachments,
) {
    let forward = unsafe { Box::from_raw(user.cast::<Forward>()) };
    let mut status = unsafe { *status };
    let mut transferred = None;
    if let Some(attachments) = unsafe { attachments.as_ref() }.filter(|a| a.len == 1) {
        let host = host();
        let mut attachment = unsafe { *attachments.ptr };
        let mut slab = ptr::null_mut();
        status.code = unsafe {
            (*host).alloc_batch_buf.unwrap()(
                (*host).ctx,
                attachment.bytes.len,
                &mut attachment.slab_id,
                &mut slab,
            )
        };
        if status.code == STATUS_OK {
            unsafe { ptr::copy_nonoverlapping(attachment.bytes.ptr, slab, attachment.bytes.len) };
            attachment.kind = ATTACHMENT_SLAB;
            attachment.bytes.ptr = slab;
            transferred = Some(attachment);
        }
    }
    let output = Attachments {
        ptr: transferred.as_ref().map_or(ptr::null(), ptr::from_ref),
        len: usize::from(transferred.is_some()),
    };
    WAITING.store(0, SeqCst);
    BUSY.store(false, SeqCst);
    unsafe { (forward.complete)(forward.user, id, &status, response, &output) };
}

static INVOKE: std::sync::OnceLock<InvokeFn> = std::sync::OnceLock::new();
static CANCEL: std::sync::OnceLock<CancelFn> = std::sync::OnceLock::new();
static CONTEXT: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn invoke(
    ctx: *mut c_void,
    header: *const CallHeader,
    complete: CompleteFn,
    user: *mut c_void,
    frame: Option<FrameBatchFn>,
) {
    let invoke = INVOKE.get().unwrap();
    if unsafe { ((*header).interface_id, (*header).method_id) }
        != (INTERFACE_TOOL, TOOL_SUBMIT_BATCH)
    {
        unsafe { invoke(ctx, header, complete, user, frame) };
    } else if BUSY.swap(true, SeqCst) {
        let empty = Bytes {
            ptr: ptr::null(),
            len: 0,
        };
        let status = Status {
            code: STATUS_RESOURCE_EXHAUSTED,
            message: empty,
            detail: empty,
        };
        unsafe { complete(user, (*header).call_id, &status, empty, ptr::null()) };
    } else {
        let input = unsafe { (*header).request };
        if SubmitBatchRequest::decode(unsafe { std::slice::from_raw_parts(input.ptr, input.len) })
            .is_ok_and(|request| request.calls.iter().any(|item| item.operation_id == "wait"))
        {
            WAITING.store(unsafe { (*header).call_id }, SeqCst);
        }
        let forward = Box::into_raw(Box::new(Forward { complete, user }));
        unsafe { invoke(ctx, header, tool_complete, forward.cast(), None) };
    }
}

/// # Safety
/// The caller supplies the table pointers specified by the Native ABI v3 entry contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hya_v3_entry(
    host: *const HostTable,
    output: *mut BundleTable,
) -> StatusCode {
    let status = unsafe {
        bundle_runtime::enter("test/conformance-rust", host, output, || {
            HOST.store(host as usize, SeqCst);
            RELEASED.store(0, SeqCst);
            STARTED.store(false, SeqCst);
            NEGOTIATED.store(false, SeqCst);
            CATALOG_AVAILABLE.store(false, SeqCst);
            BUSY.store(false, SeqCst);
            WAITING.store(0, SeqCst);
            *READABLE.lock().unwrap() = 0;
            Config {
                concurrency: Concurrency::Concurrent,
                bootstrap_encoding: ENCODING_PROTOBUF,
                dispatch: Box::new(|request| {
                    Box::pin(
                        async move { dispatch(request).await.unwrap_or_else(Response::status) },
                    )
                }),
            }
        })
    };
    if status == STATUS_OK {
        unsafe {
            let prefix = (*output).struct_size as usize;
            (*output).conduit_notify = Some(notify);
            CANCEL.get_or_init(|| (*output).cancel.unwrap());
            CONTEXT.store((*output).ctx as usize, SeqCst);
            if prefix
                >= core::mem::offset_of!(BundleTable, release_handles)
                    + size_of::<Option<ReleaseHandlesFn>>()
            {
                (*output).release_handles = Some(release_handles);
            }
            if prefix >= core::mem::offset_of!(BundleTable, invoke) + size_of::<Option<InvokeFn>>()
            {
                INVOKE.get_or_init(|| (*output).invoke.unwrap());
                (*output).invoke = Some(invoke);
            }
        }
    }
    status
}
