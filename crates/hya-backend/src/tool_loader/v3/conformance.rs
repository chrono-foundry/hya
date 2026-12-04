//! Strict ABI v3 callback and ownership checks for compiled bundle libraries.
// Runs inside a throwaway supervised child process; assertions/unwraps surface conformance failures.
#![allow(clippy::unwrap_used)]

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::ffi::{CString, c_void};
use std::mem::{offset_of, size_of};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hya_native_v3_wire::rpc::{Packet, WireMessage};
use hya_native_v3_wire::{dispatch::*, ffi::*, wire};
use prost::Message;
use serde_json::{Value, json};

use super::conduit::{ConduitItem, abi};
use super::control::Scope;
use super::generation::{Anchor, AnchorLease, executor};
use super::payload::{self, Slab};
use super::rpc::Inbound;

const RAW_JSON: &[u8] =
    " { \"unsigned\": 18446744073709551615, \"signed\": -9223372036854775808, \"text\": \"λ\" } "
        .as_bytes();
const CONDUIT_BYTES: &[u8] = b"\xff\0\xc0";
const HANDLE: u64 = u64::MAX;

/// Host capabilities exposed to a conformance peer.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum HostProfile {
    /// The original conformance host, offering SessionStore revision 1.
    #[default]
    Full,
    /// A wider offer with SessionStore and CatalogReader at revision 2.
    Additive,
    /// The original sized prefix, without counted reverse RPCs or batch conduits.
    V3_0Prefix,
    /// A host without the required SessionStore interface.
    MissingRequired,
}

impl HostProfile {
    /// Parse a standalone runner profile name.
    pub fn parse(name: &str) -> Result<Self, String> {
        match name {
            "full" => Ok(Self::Full),
            "additive" => Ok(Self::Additive),
            "v3.0-prefix" => Ok(Self::V3_0Prefix),
            "missing-required" => Ok(Self::MissingRequired),
            _ => Err(format!("unknown conformance host profile {name:?}")),
        }
    }

    fn interfaces(self) -> &'static [(&'static str, u32, u32)] {
        match self {
            Self::Full => &[(SESSION_STORE, INTERFACE_SESSION_STORE, 1)],
            Self::V3_0Prefix => &[
                (SESSION_STORE, INTERFACE_SESSION_STORE, 1),
                (CATALOG_READER, INTERFACE_CATALOG_READER, 1),
            ],
            Self::Additive => &[
                (SESSION_STORE, INTERFACE_SESSION_STORE, 2),
                (CATALOG_READER, INTERFACE_CATALOG_READER, 2),
            ],
            Self::MissingRequired => &[],
        }
    }
}

#[derive(Clone, PartialEq, Message, serde::Serialize, serde::Deserialize)]
struct StreamItems {
    #[prost(uint32, repeated, tag = "1")]
    items: Vec<u32>,
}

fn encode<M: WireMessage>(encoding: u32, message: M) -> Vec<u8> {
    let mut bytes = Packet::<_, ()>::new(message)
        .encode(encoding)
        .unwrap()
        .message;
    if encoding == ENCODING_PROTOJSON {
        assert_eq!(bytes.pop(), Some(b'}'));
        if bytes.last() != Some(&b'{') {
            bytes.push(b',');
        }
        bytes.extend(br#""futureField":{"nested":[1,true,null]}}"#);
    }
    bytes
}

fn decode<M: WireMessage>(encoding: u32, message: &[u8]) -> Result<M, String> {
    Packet::<Vec<u8>, ()>::new(message.to_vec())
        .decode::<M>(encoding)
        .map(|packet| packet.message)
        .map_err(|error| error.to_string())
}

const SESSION_STORE: &str = "hya.native.v3.host.SessionStore";
const CATALOG_READER: &str = "hya.native.v3.host.CatalogReader";
const SERVICE_NAME: &str = "hya.native.v3.bundle.Service";
const STREAM_NAME: &str = "hya.conformance.Stream";
/// Maximum wall-clock duration of a conformance run.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM: u32 = 4096;
const TOKEN: u64 = 91;
const TIMEOUT: Duration = Duration::from_secs(5);

thread_local! {
    // A worker may complete concurrently with a control call. A callback on
    // the control caller's own thread is inline and violates the contract.
    static CONTROL: Cell<Option<&'static str>> = const { Cell::new(None) };
}

fn control<T>(name: &'static str, call: impl FnOnce() -> T) -> T {
    CONTROL.set(Some(name));
    let result = call();
    CONTROL.set(None);
    result
}

fn bytes(slice: &[u8]) -> Bytes {
    Bytes {
        ptr: slice.as_ptr(),
        len: slice.len(),
    }
}

// SAFETY: callers must obtain these bytes from the peer during its borrow.
unsafe fn copy(bytes: Bytes) -> Vec<u8> {
    if bytes.len == 0 {
        vec![]
    } else {
        unsafe { std::slice::from_raw_parts(bytes.ptr, bytes.len) }.to_vec()
    }
}

#[derive(Clone, Debug)]
struct Reply {
    code: u32,
    bytes: Vec<u8>,
    attachments: Vec<(u32, Vec<u8>)>,
}

#[derive(Default)]
struct Events {
    terminal: Option<Reply>,
    frames: Vec<(u64, Vec<u8>)>,
    credits: u64,
}

struct Probe {
    host: &'static Host,
    id: u64,
    legacy_cancel: AtomicU64,
    // Keep the borrows and callback addresses valid even for a faulty peer.
    request: Box<[u8]>,
    input: Option<Attachment>,
    events: Mutex<Events>,
    changed: Condvar,
}

// SAFETY: its only raw pointer is to immutable static fixture data.
unsafe impl Send for Probe {}
unsafe impl Sync for Probe {}

impl Probe {
    fn wait(&self, ready: impl Fn(&Events) -> bool) -> Result<(), String> {
        let (events, _) = self
            .changed
            .wait_timeout_while(self.events.lock().unwrap(), TIMEOUT, |events| {
                !ready(events)
            })
            .unwrap();
        if !ready(&events) {
            return Err(format!("call {} timed out waiting for a callback", self.id));
        }
        Ok(())
    }

    fn terminal(&self, expected: u32) -> Result<Reply, String> {
        self.wait(|events| events.terminal.is_some())?;
        let events = self.events.lock().unwrap();
        self.host.check()?;
        let reply = events.terminal.clone().unwrap();
        if reply.code != expected {
            return Err(format!(
                "call {} returned status {}, expected {expected}",
                self.id, reply.code
            ));
        }
        Ok(reply)
    }
}

struct Host {
    table: HostTable,
    bundle: OnceLock<BundleTable>,
    service_handle: OnceLock<u64>,
    negotiated_encoding: OnceLock<u32>,
    declared_host_interfaces: OnceLock<Vec<u32>>,
    stopped: std::sync::atomic::AtomicBool,
    next: AtomicU64,
    probes: Mutex<Vec<Arc<Probe>>>,
    anchor: AnchorLease,
    _inbound: Arc<Inbound>,
    released_slabs: Mutex<HashSet<Handle>>,
    pushed_ptr: AtomicU64,
    drain_ptr: AtomicU64,
    diagnostic: Mutex<Option<String>>,
    reverse_counts: [AtomicU64; 2],
    // Wait for reverse dispatch workers to exit before reclaiming the host.
    reverse_workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

// SAFETY: the table's context points at this pinned Host. All mutable state
// shared with callbacks is synchronized. The bundle table allows cross-thread calls.
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl Host {
    fn allocate(profile: HostProfile) -> *mut Self {
        let (anchor, inbound, _) = Anchor::open("test/conformance-host", ignore_log).unwrap();
        anchor.get().allocating.store(true, Ordering::Release);
        inbound.controls.scopes.lock().unwrap().insert(
            TOKEN,
            Scope {
                session: None,
                run: None,
                deadline_mono_ns: 0,
                stage: None,
                tool: None,
            },
        );
        let host = Box::into_raw(Box::new(Self {
            table: HostTable {
                abi_major: ABI_MAJOR,
                struct_size: size_of::<HostTable>() as u32,
                ctx: ptr::null_mut(),
                call: Some(reverse_call),
                cancel: Some(ignore_cancel),
                alloc_batch_buf: Some(alloc_slab),
                release_batch_buf: Some(release_slab),
                conduit_open: None,
                conduit_push: None,
                conduit_drain: None,
                conduit_close: Some(close_conduit),
                log: Some(ignore_log),
                grant: None,
                release_handles: None,
                release_batch_bufs: Some(release_slabs),
                invoke: Some(reverse_invoke),
                cancel_call: Some(ignore_cancel),
                conduit_open_batch: Some(open_conduit),
                conduit_push_batch: Some(push_conduit),
                conduit_drain_batch: Some(drain_conduit),
            },
            bundle: OnceLock::new(),
            service_handle: OnceLock::new(),
            negotiated_encoding: OnceLock::new(),
            declared_host_interfaces: OnceLock::new(),
            stopped: Default::default(),
            next: AtomicU64::new(1),
            probes: Mutex::default(),
            anchor,
            _inbound: inbound,
            released_slabs: Mutex::default(),
            pushed_ptr: AtomicU64::default(),
            drain_ptr: AtomicU64::default(),
            diagnostic: Mutex::default(),
            reverse_counts: Default::default(),
            reverse_workers: Mutex::default(),
        }));
        // SAFETY: host is initialized and has no aliases until it is passed to entry.
        unsafe {
            (*host).table.ctx = host.cast();
        }
        if profile == HostProfile::V3_0Prefix {
            // Leave no callable tail slots, even for a peer that forgets to check the size.
            let table = unsafe { &mut (*host).table };
            table.struct_size = HOST_TABLE_V3_0_SIZE as u32;
            table.release_batch_bufs = None;
            table.invoke = None;
            table.cancel_call = None;
            table.conduit_open_batch = None;
            table.conduit_push_batch = None;
            table.conduit_drain_batch = None;
        }
        host
    }

    fn fault(&self, detail: impl Into<String>) {
        self.diagnostic
            .lock()
            .unwrap()
            .get_or_insert_with(|| detail.into());
    }

    fn check(&self) -> Result<(), String> {
        self.diagnostic.lock().unwrap().clone().map_or(Ok(()), Err)
    }

    fn start<M: WireMessage>(
        &'static self,
        interface: u32,
        method: u32,
        request: M,
        stream: bool,
    ) -> Arc<Probe> {
        self.start_encoded(
            interface,
            method,
            encode(self.encoding(interface), request),
            stream,
        )
    }

    fn encoding(&self, interface: u32) -> u32 {
        if interface == INTERFACE_HANDSHAKE {
            self.bundle.get().unwrap().bootstrap_encoding
        } else {
            *self.negotiated_encoding.get().unwrap()
        }
    }

    fn start_encoded(
        &'static self,
        interface: u32,
        method: u32,
        request: Vec<u8>,
        stream: bool,
    ) -> Arc<Probe> {
        let table = self.bundle.get().unwrap();
        let file = Attachment {
            kind: ATTACHMENT_BORROWED,
            bytes: bytes(RAW_JSON),
            slab_id: 0,
            media: MEDIA_JSON,
        };
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        // Offset the borrowed pointer so that free() cannot validly free it.
        let mut backing = vec![0; 32];
        backing.extend(request);
        let probe = Arc::new(Probe {
            host: self,
            id,
            legacy_cancel: AtomicU64::default(),
            request: backing.into_boxed_slice(),
            input: (interface == INTERFACE_TOOL && method == TOOL_SUBMIT_BATCH).then_some(file),
            events: Mutex::default(),
            changed: Condvar::new(),
        });
        self.probes.lock().unwrap().push(Arc::clone(&probe));
        let header = CallHeader {
            struct_size: size_of::<CallHeader>() as u32,
            call_id: id,
            interface_id: interface,
            method_id: method,
            encoding: self.encoding(interface),
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: if interface == INTERFACE_HANDSHAKE {
                0
            } else {
                TOKEN
            },
            request: bytes(&probe.request[32..]),
            attachments: Attachments {
                ptr: probe.input.as_ref().map_or(ptr::null(), ptr::from_ref),
                len: usize::from(probe.input.is_some()),
            },
        };
        let user = Arc::as_ptr(&probe).cast_mut().cast();
        // SAFETY: both tables and callback context stay live until Finish.
        unsafe {
            if interface == INTERFACE_HANDSHAKE {
                let mut token = 0;
                table.call.unwrap()(table.ctx, &header, complete, user, None, &mut token);
                probe.legacy_cancel.store(token, Ordering::Relaxed);
            } else {
                table.invoke.unwrap()(table.ctx, &header, complete, user, stream.then_some(frame));
            }
        }
        probe
    }

    fn grant(&self, probe: &Probe, count: u64, expected: u32) {
        if expected == STATUS_OK {
            probe.events.lock().unwrap().credits += count;
        }
        let table = self.bundle.get().unwrap();
        let status = control("grant", || unsafe {
            table.grant.unwrap()(table.ctx, probe.id, count)
        });
        assert_eq!(status, expected);
    }

    fn cancel(&self, probe: &Probe) {
        let table = self.bundle.get().unwrap();
        control("cancel_call", || unsafe {
            table.cancel_call.unwrap()(table.ctx, probe.id)
        });
    }
}

unsafe extern "C" fn complete(
    user: *mut c_void,
    id: u64,
    status: *const Status,
    response: Bytes,
    attachments: *const Attachments,
) {
    // SAFETY: the runner retains the probe; the peer lends callback payloads.
    let probe = unsafe { &*user.cast::<Probe>() };
    if let Some(control) = CONTROL.get() {
        probe
            .host
            .fault(format!("inline callback during {control} for call {id}"));
    }
    let mut events = probe.events.lock().unwrap();
    if id != probe.id {
        probe
            .host
            .fault(format!("completion call ID {id}, expected {}", probe.id));
    } else if events.terminal.is_some() {
        probe.host.fault(format!("double completion for call {id}"));
    } else {
        let mut output = Vec::new();
        if let Some(attachments) = unsafe { attachments.as_ref() }.filter(|a| a.len > 0) {
            for item in unsafe { std::slice::from_raw_parts(attachments.ptr, attachments.len) } {
                match item.kind {
                    ATTACHMENT_BORROWED => output.push((item.kind, unsafe { copy(item.bytes) })),
                    ATTACHMENT_SLAB => {
                        let Some(backing) = probe.host.anchor.get().slabs.remove(item.slab_id)
                        else {
                            probe
                                .host
                                .fault(format!("invalid slab transfer {}", item.slab_id));
                            continue;
                        };
                        let offset = (item.bytes.ptr as usize).checked_sub(backing.ptr() as usize);
                        if offset.is_some_and(|offset| {
                            offset <= backing.len() && item.bytes.len <= backing.len() - offset
                        }) {
                            output.push((item.kind, unsafe { copy(item.bytes) }));
                        } else {
                            probe
                                .host
                                .fault(format!("invalid slab range {}", item.slab_id));
                        }
                    }
                    kind => probe.host.fault(format!("invalid attachment kind {kind}")),
                }
            }
        }
        events.terminal = Some(Reply {
            code: unsafe { (*status).code },
            bytes: unsafe { copy(response) },
            attachments: output,
        });
    }
    probe.changed.notify_all();
}

unsafe extern "C" fn frame(
    user: *mut c_void,
    id: u64,
    data: Bytes,
    attachments: *const Attachments,
    items: u64,
) {
    let probe = unsafe { &*user.cast::<Probe>() };
    if let Some(control) = CONTROL.get() {
        probe
            .host
            .fault(format!("inline callback during {control} for call {id}"));
    }
    let mut events = probe.events.lock().unwrap();
    if id != probe.id {
        probe
            .host
            .fault(format!("frame call ID {id}, expected {}", probe.id));
    } else if events.terminal.is_some() {
        probe
            .host
            .fault(format!("frame after terminal completion for call {id}"));
    } else if items == 0 || items > events.credits {
        probe.host.fault(format!(
            "frame exceeds granted credits for call {id}: {items} items, {} credits",
            events.credits
        ));
    } else {
        events.credits -= items;
    }
    if unsafe { attachments.as_ref() }.is_some_and(|a| a.len > 0) {
        probe
            .host
            .fault(format!("unexpected stream attachments for call {id}"));
    }
    events.frames.push((items, unsafe { copy(data) }));
    probe.changed.notify_all();
}

unsafe extern "C" fn alloc_slab(
    ctx: *mut c_void,
    size: usize,
    id: *mut Handle,
    out: *mut *mut u8,
) -> StatusCode {
    let host = unsafe { &*ctx.cast::<Host>() };
    let table = &host.anchor.get().table;
    if size > 1024 * 1024 || host.anchor.get().slabs.outstanding() >= 16 {
        return STATUS_RESOURCE_EXHAUSTED;
    }
    unsafe { table.alloc_batch_buf.unwrap()(table.ctx, size, id, out) }
}

unsafe extern "C" fn release_slab(ctx: *mut c_void, id: Handle) {
    unsafe { release_slabs(ctx, &id, 1) };
}

unsafe extern "C" fn release_slabs(ctx: *mut c_void, ids: *const Handle, len: usize) {
    if len == 0 {
        return;
    }
    let host = unsafe { &*ctx.cast::<Host>() };
    let mut released = host.released_slabs.lock().unwrap();
    for &id in unsafe { std::slice::from_raw_parts(ids, len) } {
        if host.anchor.get().slabs.remove(id).is_some() {
            released.insert(id);
        } else if released.contains(&id) {
            host.fault(format!("double release of host slab handle {id}"));
        } else {
            host.fault(format!("invalid host slab handle {id}"));
        }
    }
}

unsafe extern "C" fn open_conduit(
    ctx: *mut c_void,
    token: Handle,
    config: *const ConduitConfig,
    id: *mut Handle,
) -> StatusCode {
    let host = unsafe { &*ctx.cast::<Host>() };
    unsafe { abi::open_batch(host.anchor.get().table.ctx, token, config, id) }
}

unsafe extern "C" fn push_conduit(
    ctx: *mut c_void,
    id: Handle,
    records: *const c_void,
    len: usize,
    stride: usize,
    out: *mut ConduitPushBatchResult,
) -> StatusCode {
    let host = unsafe { &*ctx.cast::<Host>() };
    if len == 2 && stride == size_of::<ConduitRecordHeader>() && !records.is_null() {
        let header = unsafe { records.cast::<ConduitRecordHeader>().read_unaligned() };
        host.anchor.get().slabs.with_entries(|slabs| {
            if let Some(slab) = slabs.get(&header.slab_id) {
                let ptr = slab.ptr().wrapping_add(header.slab_offset);
                host.pushed_ptr.store(ptr as u64, Ordering::Relaxed);
            }
        });
    }
    unsafe { abi::push_batch(host.anchor.get().table.ctx, id, records, len, stride, out) }
}

unsafe extern "C" fn drain_conduit(
    ctx: *mut c_void,
    id: Handle,
    session: u64,
    out: *mut ConduitRead,
    cap: usize,
    len: *mut usize,
) -> StatusCode {
    let host = unsafe { &*ctx.cast::<Host>() };
    let code = unsafe { abi::drain_batch(host.anchor.get().table.ctx, id, session, out, cap, len) };
    if code == STATUS_OK && unsafe { *len } != 0 {
        let ptr = unsafe { (*out).payload.ptr };
        if ptr as u64 != host.drain_ptr.load(Ordering::Relaxed) {
            host.fault("conduit drain changed the slab address");
        }
    }
    code
}

unsafe extern "C" fn close_conduit(
    ctx: *mut c_void,
    id: Handle,
    out: *mut ConduitCloseResult,
) -> StatusCode {
    let host = unsafe { &*ctx.cast::<Host>() };
    unsafe { abi::close(host.anchor.get().table.ctx, id, out) }
}

unsafe extern "C" fn ignore_cancel(_: *mut c_void, _: u64) {}
unsafe extern "C" fn ignore_log(_: *mut c_void, _: u32, _: Bytes, _: Bytes, _: Bytes) {}

unsafe extern "C" fn reverse_call(
    ctx: *mut c_void,
    header: *const CallHeader,
    complete: CompleteFn,
    user: *mut c_void,
    _: Option<FrameFn>,
    cancel: *mut Cancel,
) {
    if !cancel.is_null() {
        unsafe { cancel.write(0) };
    }
    unsafe { reverse_invoke(ctx, header, complete, user, None) };
}

unsafe extern "C" fn reverse_invoke(
    ctx: *mut c_void,
    header: *const CallHeader,
    complete: CompleteFn,
    user: *mut c_void,
    _: Option<FrameBatchFn>,
) {
    let host = unsafe { &*ctx.cast::<Host>() };
    let header = unsafe { &*header };
    let id = header.call_id;
    let encoding = header.encoding;
    let request = || decode::<wire::SessionRef>(encoding, &unsafe { copy(header.request) });
    let code = if header.interface_id != INTERFACE_SESSION_STORE
        || host.negotiated_encoding.get().is_none()
    {
        let kind = if host
            .declared_host_interfaces
            .get()
            .is_some_and(|ids| ids.contains(&header.interface_id))
        {
            "ungranted"
        } else {
            "undeclared"
        };
        host.fault(format!(
            "call to {kind} host interface {}",
            header.interface_id
        ));
        STATUS_UNIMPLEMENTED
    } else if header.method_id != SESSION_STORE_SESSION_EXISTS
        || header.context_token != TOKEN
        || encoding != host.encoding(header.interface_id)
        || !request()
            .is_ok_and(|r| matches!(r.session.as_str(), "conformance" | "conformance-error"))
    {
        host.fault("invalid SessionStore.SessionExists reverse request");
        STATUS_INVALID_ARGUMENT
    } else {
        let request = request().unwrap();
        let application_error = request.session == "conformance-error";
        host.reverse_counts[usize::from(application_error)].fetch_add(1, Ordering::Relaxed);
        // Dispatch may return asynchronously. Reenter Health and chain its
        // result back to the reverse callback without blocking the FFI entry.
        let user = user as usize;
        let worker = std::thread::spawn(move || {
            let handle = *host.service_handle.get().unwrap();
            let health = host.start(
                INTERFACE_SERVICE,
                SERVICE_HEALTH,
                wire::bundle::ExportRef { handle },
                false,
            );
            let healthy = health.terminal(STATUS_OK).is_ok_and(|reply| {
                decode::<wire::bundle::HealthResponse>(encoding, &reply.bytes)
                    .is_ok_and(|r| r.healthy)
            });
            let (code, response) = if healthy && application_error {
                (STATUS_ABORTED, Vec::new())
            } else if healthy {
                (
                    STATUS_OK,
                    encode(encoding, wire::host::SessionExistsResponse { exists: true }),
                )
            } else {
                host.fault("nested Service.Health reverse call failed");
                (STATUS_INTERNAL, Vec::new())
            };
            let status = Status {
                code,
                message: bytes(b""),
                detail: bytes(b""),
            };
            unsafe {
                complete(
                    user as *mut c_void,
                    id,
                    &status,
                    bytes(&response),
                    ptr::null(),
                )
            };
        });
        host.reverse_workers.lock().unwrap().push(worker);
        return;
    };
    let status = Status {
        code,
        message: bytes(b""),
        detail: bytes(b""),
    };
    unsafe { complete(user, id, &status, payload::EMPTY, ptr::null()) };
}

fn output_table(size: usize) -> BundleTable {
    BundleTable {
        abi_major: 0,
        struct_size: size as u32,
        ctx: ptr::null_mut(),
        bootstrap_encoding: 0,
        call: None,
        cancel: None,
        conduit_notify: None,
        grant: None,
        release_handles: None,
        finish: None,
        invoke: None,
        cancel_call: None,
    }
}

fn tool(handle: u64, operation: &str) -> wire::bundle::SubmitBatchRequest {
    wire::bundle::SubmitBatchRequest {
        handle,
        completion_conduit: 0,
        calls: vec![wire::bundle::ToolBatchItem {
            operation_id: operation.into(),
            context_token: TOKEN,
            call: Some(wire::ToolInvocation {
                call_id: operation.into(),
                tool: "conformance".into(),
                arguments: Some(wire::AttachmentRef { index: 0 }),
            }),
            ..Default::default()
        }],
    }
}

/// Run the ABI probes inside the supervised worker process.
pub fn run_worker(path: &Path) -> Result<(), String> {
    run_worker_with_profile(path, HostProfile::Full)
}

/// Run the supervised worker with an explicit capability offer.
pub fn run_worker_with_profile(path: &Path, profile: HostProfile) -> Result<(), String> {
    let path = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
    // Pin as the production loader does. Native code can register TLS and atexit handlers.
    let lib = unsafe {
        libc::dlopen(
            path.as_ptr(),
            libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
        )
    };
    if lib.is_null() {
        return Err(unsafe { std::ffi::CStr::from_ptr(libc::dlerror()) }
            .to_string_lossy()
            .into_owned());
    }
    let symbol = unsafe { libc::dlsym(lib, c"hya_v3_entry".as_ptr()) };
    if symbol.is_null() {
        return Err("missing hya_v3_entry".into());
    }
    let entry = unsafe { std::mem::transmute::<*mut c_void, EntryFn>(symbol) };
    let host_ptr = Host::allocate(profile);
    // SAFETY: keep this allocation pinned until all callbacks quiesce.
    let host = unsafe { &*host_ptr };
    let mut wrong_major = host.table;
    wrong_major.abi_major += 1;
    let mut wrong_output = output_table(size_of::<BundleTable>());
    let status = unsafe { entry(&wrong_major, &mut wrong_output) };
    if status == STATUS_OK {
        finish_table(&wrong_output);
        return Err("entry accepted the wrong host ABI major".into());
    }
    assert_eq!(status, STATUS_FAILED_PRECONDITION);

    let mut short_host = host.table;
    short_host.struct_size = (HOST_TABLE_V3_0_SIZE - 1) as u32;
    let mut output = output_table(size_of::<BundleTable>());
    let status = unsafe { entry(&short_host, &mut output) };
    if status == STATUS_OK {
        finish_table(&output);
    }
    assert_eq!(status, STATUS_FAILED_PRECONDITION);

    let mut short = output_table(BUNDLE_TABLE_V3_0_SIZE - 1);
    let status = unsafe { entry(&host.table, &mut short) };
    if status == STATUS_OK {
        finish_table(&short);
    }
    assert_eq!(status, STATUS_FAILED_PRECONDITION);

    // An older host offers space through invoke, with a partial cancel_call
    // field. Verify that entry leaves that field alone.
    let capacity = offset_of!(BundleTable, cancel_call) + 1;
    let mut shorter = output_table(capacity);
    shorter.cancel_call = Some(ignore_cancel);
    assert_eq!(unsafe { entry(&host.table, &mut shorter) }, STATUS_OK);
    let shorter_finished = finish_table(&shorter);
    assert!(
        (offset_of!(BundleTable, cancel_call)..=capacity).contains(&(shorter.struct_size as usize))
    );
    assert!(
        std::ptr::fn_addr_eq(shorter.cancel_call.unwrap(), ignore_cancel as CancelCallFn),
        "entry wrote a partial tail field"
    );
    assert_eq!(shorter_finished, Some(STATUS_OK));

    let mut table = output_table(size_of::<BundleTable>());
    assert_eq!(unsafe { entry(&host.table, &mut table) }, STATUS_OK);
    host.bundle.set(table).unwrap();
    host.anchor
        .get()
        .conduits
        .activate(table, executor().unwrap().handle());

    let result = std::panic::catch_unwind(|| {
        assert_eq!(table.abi_major, ABI_MAJOR);
        let required = offset_of!(BundleTable, cancel_call) + size_of::<Option<CancelCallFn>>();
        if !(required..=size_of::<BundleTable>()).contains(&(table.struct_size as usize)) {
            return Err(format!(
                "bundle table has invalid size {}",
                table.struct_size
            ));
        }
        assert!(matches!(
            table.bootstrap_encoding,
            ENCODING_PROTOJSON | ENCODING_PROTOBUF
        ));
        assert!(
            table.call.is_some()
                && table.invoke.is_some()
                && table.cancel_call.is_some()
                && table.grant.is_some()
                && table.release_handles.is_some()
                && table.finish.is_some(),
            "bundle table is missing a required conformance callback"
        );
        exercise(host, profile)
    });
    let finished = cleanup(host, !matches!(result, Ok(Ok(()))));
    let diagnostic = host.check();
    let empty = host.anchor.get().slabs.outstanding() == 0;
    if finished == Some(STATUS_OK) {
        // SAFETY: Finish acknowledged quiescence and reverse workers joined.
        unsafe { Box::from_raw(host_ptr) }.anchor.reclaim();
    }
    diagnostic?;
    let result = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    assert_eq!(
        finished,
        Some(STATUS_OK),
        "bundle finish failed (probe result: {result:?})"
    );
    assert!(
        empty,
        "unreleased host slab handles (probe result: {result:?})"
    );
    result
}

fn finish_table(table: &BundleTable) -> Option<u32> {
    let end = offset_of!(BundleTable, finish) + size_of::<Option<FinishFn>>();
    if (table.struct_size as usize) < end {
        return None;
    }
    table.finish.map(|finish| unsafe { finish(table.ctx) })
}

fn cleanup(host: &'static Host, failed: bool) -> Option<u32> {
    let table = host.bundle.get().unwrap();
    if failed {
        let probes = host.probes.lock().unwrap().clone();
        for probe in &probes {
            if probe.events.lock().unwrap().terminal.is_some() {
                continue;
            }
            let token = probe.legacy_cancel.load(Ordering::Relaxed);
            if token != 0 {
                if let Some(cancel) = table.cancel {
                    unsafe { cancel(table.ctx, token) };
                }
            } else if table.cancel_call.is_some() {
                host.cancel(probe);
            }
        }
        let drain_deadline = Instant::now() + Duration::from_secs(1);
        for probe in probes {
            let remaining = drain_deadline.saturating_duration_since(Instant::now());
            let _ = probe
                .changed
                .wait_timeout_while(probe.events.lock().unwrap(), remaining, |events| {
                    events.terminal.is_none()
                })
                .unwrap();
        }
        if table.invoke.is_some()
            && !host.stopped.load(Ordering::Relaxed)
            && host.negotiated_encoding.get().is_some()
            && let Some(handle) = host.service_handle.get()
        {
            let stop = host.start(
                INTERFACE_SERVICE,
                SERVICE_STOP,
                wire::bundle::ExportRef { handle: *handle },
                false,
            );
            let _ = stop.wait(|events| events.terminal.is_some());
        }
    }
    let conduits = &host.anchor.get().conduits;
    conduits.close_all();
    executor().unwrap().block_on(conduits.drained());
    // Join outside the lock. Reverse callbacks may still register work while
    // cleanup is in progress. Finish fences any final registrations.
    let join = || loop {
        let workers = std::mem::take(&mut *host.reverse_workers.lock().unwrap());
        if workers.is_empty() {
            break;
        }
        for worker in workers {
            if worker.join().is_err() {
                host.fault("reverse dispatch worker panicked");
            }
        }
    };
    join();
    let finished = finish_table(table);
    join();
    finished
}

fn exercise(host: &'static Host, profile: HostProfile) -> Result<(), String> {
    use wire::handshake::DescribeResponse;
    let bootstrap = host.encoding(INTERFACE_HANDSHAKE);
    let description = host
        .start(
            INTERFACE_HANDSHAKE,
            HANDSHAKE_DESCRIBE,
            wire::Empty {},
            false,
        )
        .terminal(STATUS_OK)?;
    let desc: DescribeResponse = decode(bootstrap, &description.bytes)?;
    assert!(!desc.bundle_id.is_empty() && !desc.bundle_version.is_empty());
    assert!(desc.requires.iter().any(|r| r.interface == SESSION_STORE));
    let declared = desc
        .requires
        .iter()
        .chain(&desc.optional)
        .filter_map(|r| {
            INTERFACES
                .iter()
                .find(|(name, _)| *name == r.interface)
                .map(|(_, id)| *id)
        })
        .collect::<Vec<_>>();
    host.declared_host_interfaces.set(declared).unwrap();
    let export = |id, name| {
        desc.exports
            .iter()
            .find(|e| {
                e.interface_id == id && e.interface == name && e.revision == 1 && e.handle != 0
            })
            .unwrap_or_else(|| panic!("missing export {name} with interface ID {id}"))
            .handle
    };
    let service = export(INTERFACE_SERVICE, SERVICE_NAME);
    let stream = export(STREAM, STREAM_NAME);
    let tool_handle = desc
        .registrations
        .iter()
        .find(|r| {
            r.interface_id == INTERFACE_TOOL
                && matches!(&r.descriptor, Some(wire::handshake::registration::Descriptor::Tool(t))
            if t.schema.as_ref().is_some_and(|s| s.name == "conformance"))
        })
        .unwrap()
        .handle;
    assert_ne!(tool_handle, 0);
    assert_eq!(service, HANDLE);
    host.service_handle.set(service).unwrap();
    let negotiation = super::platform::negotiate(&desc, profile.interfaces())
        .map_err(|error| error.to_string())?;
    let catalog_available = negotiation
        .granted
        .iter()
        .any(|grant| grant.interface == CATALOG_READER);
    let mut missing_grant = negotiation.clone();
    missing_grant.granted.clear();
    host.start(
        INTERFACE_HANDSHAKE,
        HANDSHAKE_NEGOTIATE,
        missing_grant,
        false,
    )
    .terminal(STATUS_FAILED_PRECONDITION)?;
    let encoding = negotiation.encoding as u32;
    host.start(INTERFACE_HANDSHAKE, HANDSHAKE_NEGOTIATE, negotiation, false)
        .terminal(STATUS_OK)?;
    host.negotiated_encoding.set(encoding).unwrap();

    let service_call = |method| {
        host.start(
            INTERFACE_SERVICE,
            method,
            wire::bundle::ExportRef { handle: service },
            false,
        )
    };
    service_call(SERVICE_START).terminal(STATUS_OK)?;

    let tool_call = |operation| {
        host.start(
            INTERFACE_TOOL,
            TOOL_SUBMIT_BATCH,
            tool(tool_handle, operation),
            false,
        )
    };
    let check = tool_call("check");
    let reply = check.terminal(STATUS_OK)?;
    let output: wire::bundle::SubmitBatchResponse = decode(encoding, &reply.bytes)?;
    assert_eq!(output.completions.len(), 1);
    let item = &output.completions[0];
    assert_eq!(item.operation_id, "check");
    assert!(
        matches!(item.result.as_ref().and_then(|r| r.outcome.as_ref()),
        Some(wire::tool_result::Outcome::Output(index)) if index.index == 0)
    );
    assert_eq!(
        reply.attachments,
        [(ATTACHMENT_SLAB, RAW_JSON.to_vec())],
        "tool output must transfer a live host slab"
    );
    tool_call("reverse-error").terminal(STATUS_ABORTED)?;
    assert_eq!(
        host.reverse_counts
            .each_ref()
            .map(|count| count.load(Ordering::Relaxed)),
        [1, 1],
        "expected one successful and one failing reverse RPC"
    );

    let session = wire::bundle::ServiceSession {
        handle: service,
        session: "idle".into(),
    };
    let cancelled = host
        .start(
            INTERFACE_SERVICE,
            SERVICE_CANCEL_SESSION,
            session.clone(),
            false,
        )
        .terminal(STATUS_OK)?;
    assert!(!decode::<wire::bundle::CancelSessionResponse>(encoding, &cancelled.bytes)?.signalled);
    host.start(INTERFACE_SERVICE, SERVICE_WAIT_SESSION_IDLE, session, false)
        .terminal(STATUS_OK)?;

    let pending = tool_call("wait");
    host.grant(&pending, 1, STATUS_FAILED_PRECONDITION);
    tool_call("check").terminal(STATUS_RESOURCE_EXHAUSTED)?;
    host.cancel(&pending);
    host.cancel(&pending);
    pending.terminal(STATUS_CANCELLED)?;

    let pending = tool_call("wait");
    host.start(
        INTERFACE_TOOL,
        TOOL_CANCEL_OPERATION,
        wire::bundle::CancelOperationRequest {
            handle: tool_handle,
            operation_id: "wait".into(),
        },
        false,
    )
    .terminal(STATUS_OK)?;
    pending.terminal(STATUS_CANCELLED)?;

    exercise_fence(host)?;
    if profile == HostProfile::V3_0Prefix {
        for method in [3, 4] {
            host.start(
                STREAM,
                method,
                wire::bundle::ExportRef { handle: stream },
                false,
            )
            .terminal(STATUS_UNIMPLEMENTED)?;
        }
    } else {
        exercise_conduits(host, stream)?;
    }

    // Revision 2 of the fixture's optional CatalogReader dependency enables its
    // optional RPC. The original C peer only declares revision 1.
    if desc
        .optional
        .iter()
        .any(|item| item.interface == CATALOG_READER && item.min_revision == 2)
    {
        let expected = if catalog_available {
            STATUS_OK
        } else {
            STATUS_UNIMPLEMENTED
        };
        host.start(STREAM, 7, wire::bundle::ExportRef { handle: stream }, false)
            .terminal(expected)?;
    }

    let start_stream = || host.start(STREAM, 1, wire::bundle::ExportRef { handle: stream }, true);
    let first = start_stream();
    host.check()?;
    host.grant(&first, 1, STATUS_OK);
    host.grant(&first, u64::MAX, STATUS_OUT_OF_RANGE);
    host.grant(&first, 1, STATUS_OK);
    let received = |probe: &Probe, expected: usize| -> Result<(), String> {
        probe.wait(|events| events.frames.len() > expected)?;
        let events = probe.events.lock().unwrap();
        host.check()?;
        let (count, payload) = &events.frames[expected];
        let offset = expected * 2 + 1;
        assert_eq!(*count, 2);
        assert_eq!(
            decode::<StreamItems>(encoding, payload)?.items,
            [offset as u32, offset as u32 + 1]
        );
        Ok(())
    };
    received(&first, 0)?;
    host.grant(&first, 2, STATUS_OK);
    received(&first, 1)?;
    empty_stream_terminal(first.terminal(STATUS_OK)?);
    host.grant(&first, 1, STATUS_NOT_FOUND);

    let second = start_stream();
    host.grant(&second, 2, STATUS_OK);
    received(&second, 0)?;
    host.cancel(&second);
    empty_stream_terminal(second.terminal(STATUS_CANCELLED)?);

    host.start(
        INTERFACE_SERVICE,
        SERVICE_STOP,
        wire::bundle::StopRequest {
            handle: service,
            cause: None,
        },
        false,
    )
    .terminal(STATUS_OK)?;
    host.stopped.store(true, Ordering::Relaxed);
    let health = service_call(SERVICE_HEALTH).terminal(STATUS_OK)?;
    assert!(!decode::<wire::bundle::HealthResponse>(encoding, &health.bytes)?.healthy);
    let table = host.bundle.get().unwrap();
    let handles = [service, stream, tool_handle];
    unsafe {
        table.release_handles.unwrap()(table.ctx, handles.as_ptr(), handles.len());
    }
    service_call(SERVICE_HEALTH).terminal(STATUS_NOT_FOUND)?;
    tool_call("check").terminal(STATUS_NOT_FOUND)?;
    start_stream().terminal(STATUS_NOT_FOUND)?;
    Ok(())
}

fn exercise_fence(host: &'static Host) -> Result<(), String> {
    let encoding = host.encoding(STREAM);
    let fence = wire::SessionFence {
        session: "conformance".into(),
        epoch: HANDLE,
        expires_at_millis: Some(i64::MIN),
        ..Default::default()
    };
    let mut requests = vec![encode(encoding, fence.clone())];
    if encoding == ENCODING_PROTOJSON {
        requests.push(br#"{"session":"conformance","epoch":18446744073709551615,"expiresAtMillis":-9223372036854775808,"futureField":true}"#.to_vec());
    } else {
        requests[0].extend([0xf8, 0x07, 1]);
    }
    for request in requests {
        let reply = host
            .start_encoded(STREAM, 2, request, false)
            .terminal(STATUS_OK)?;
        assert_eq!(decode::<wire::SessionFence>(encoding, &reply.bytes)?, fence);
        if encoding == ENCODING_PROTOJSON {
            let json: Value = serde_json::from_slice(&reply.bytes).unwrap();
            assert_eq!(json["epoch"], HANDLE.to_string());
            assert_eq!(json["expiresAtMillis"], i64::MIN.to_string());
        }
    }
    Ok(())
}

fn exercise_conduits(host: &'static Host, stream: Handle) -> Result<(), String> {
    let anchor = host.anchor.get();
    let open = |method| {
        let reply = host
            .start(
                STREAM,
                method,
                wire::bundle::ExportRef { handle: stream },
                false,
            )
            .terminal(STATUS_OK)?;
        decode::<wire::ConduitRef>(host.encoding(STREAM), &reply.bytes)
    };
    let outbound = open(3)?;
    let reader = anchor.conduits.take(outbound.id).unwrap();
    let items = reader.drain_batch(1, 2).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].header.seq, u64::MAX - 1);
    assert_eq!(items[1].header.seq, u64::MAX);
    let slab = items[0].payload.as_ref().unwrap().bytes();
    assert_eq!(slab, CONDUIT_BYTES);
    assert_eq!(
        slab.as_ptr() as u64,
        host.pushed_ptr.load(Ordering::Relaxed)
    );
    assert!(items[1].payload.is_none());
    host.start(STREAM, 6, outbound, false).terminal(STATUS_OK)?;
    assert_eq!(reader.drain_batch(1, 1).unwrap_err(), STATUS_CLOSED);

    let inbound = open(4)?;
    let writer = anchor.conduits.take(inbound.id).unwrap();
    let mut backing = vec![0];
    backing.extend(CONDUIT_BYTES);
    let mut slab = Slab::new(MEDIA_OPAQUE, backing.into_boxed_slice());
    slab.range.start = 1;
    host.drain_ptr
        .store(slab.bytes().as_ptr() as u64, Ordering::Relaxed);
    let mut pending = VecDeque::from([
        ConduitItem {
            header: items[0].header,
            payload: Some(slab),
        },
        ConduitItem {
            header: items[1].header,
            payload: None,
        },
    ]);
    let (status, receipt) = writer.push_batch(&mut pending);
    assert_eq!((status, receipt.consumed), (STATUS_OK, 2));
    assert!(pending.is_empty());
    host.start(STREAM, 5, inbound, false).terminal(STATUS_OK)?;
    assert_eq!(writer.push_batch(&mut pending).0, STATUS_CLOSED);
    Ok(())
}

fn empty_stream_terminal(reply: Reply) {
    assert!(
        reply.attachments.is_empty(),
        "unexpected stream terminal attachments"
    );
    assert!(
        reply.bytes.is_empty()
            || serde_json::from_slice::<Value>(&reply.bytes).is_ok_and(|v| v == json!({})),
        "nonempty stream terminal message"
    );
}

// Native dispatch and finish can block before returning to Rust. The parent
// owns the wall-clock deadline and never loads the library itself.
/// Launch a conformance worker with the supplied arguments, library path and deadline.
pub fn supervise_with(
    program: &Path,
    args: &[&str],
    path: &Path,
    timeout: Duration,
) -> std::io::Result<(Output, bool)> {
    let stdout = tempfile::NamedTempFile::new()?;
    let stderr = tempfile::NamedTempFile::new()?;
    let mut command = Command::new(program);
    command
        .args(args)
        .arg(path.canonicalize()?)
        .stdout(Stdio::from(stdout.reopen()?))
        .stderr(Stdio::from(stderr.reopen()?))
        .process_group(0);
    // SAFETY: setrlimit is async-signal safe. Suppress core dumps for faulty peers.
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::setrlimit(libc::RLIMIT_CORE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn()?;
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status, false);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // SAFETY: child is unreaped, and process_group(0) made it leader.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            // Kill the direct child even if native code changed its group.
            let _ = child.kill();
            break (child.wait()?, true);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    };
    Ok((
        Output {
            status,
            stdout: std::fs::read(stdout.path())?,
            stderr: std::fs::read(stderr.path())?,
        },
        timed_out,
    ))
}

/// Run conformance in a subprocess and return its diagnostic on failure.
pub fn verify(args: &[&str], path: &Path) -> Result<(), String> {
    let (output, timed_out) = std::env::current_exe()
        .and_then(|program| supervise_with(&program, args, path, RUN_TIMEOUT))
        .map_err(|error| format!("start conformance worker for {}: {error}", path.display()))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if timed_out {
        Err(format!("conformance exceeded {RUN_TIMEOUT:?}: {stderr}"))
    } else if !output.status.success() {
        Err(format!(
            "conformance worker exited with {}: {stderr}",
            output.status
        ))
    } else {
        Ok(())
    }
}
