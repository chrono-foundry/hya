//! Strict ABI v3 callback and ownership checks for compiled bundle libraries.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{CString, c_void};
use std::mem::{offset_of, size_of};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hya_native_v3_wire::{dispatch::*, ffi::*, wire};
use serde_json::{Value, json};

const SESSION_STORE: &str = "hya.native.v3.host.SessionStore";
const SERVICE_NAME: &str = "hya.native.v3.bundle.Service";
const STREAM_NAME: &str = "hya.conformance.Stream";
const RUN_TIMEOUT: Duration = Duration::from_secs(15);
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
    events: Mutex<Events>,
    changed: Condvar,
}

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

#[derive(Default)]
struct Slabs {
    next: u64,
    live: HashMap<u64, Box<[u8]>>,
}

struct Host {
    table: HostTable,
    bundle: OnceLock<BundleTable>,
    service_handle: OnceLock<u64>,
    reverse_granted: OnceLock<bool>,
    declared_host_interfaces: OnceLock<Vec<u32>>,
    stopped: std::sync::atomic::AtomicBool,
    next: AtomicU64,
    probes: Mutex<Vec<Arc<Probe>>>,
    slabs: Mutex<Slabs>,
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
    fn allocate() -> *mut Self {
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
                conduit_close: None,
                log: Some(ignore_log),
                grant: None,
                release_handles: None,
                release_batch_bufs: Some(release_slabs),
                invoke: Some(reverse_invoke),
                cancel_call: Some(ignore_cancel),
                conduit_open_batch: None,
                conduit_push_batch: None,
                conduit_drain_batch: None,
            },
            bundle: OnceLock::new(),
            service_handle: OnceLock::new(),
            reverse_granted: OnceLock::new(),
            declared_host_interfaces: OnceLock::new(),
            stopped: Default::default(),
            next: AtomicU64::new(1),
            probes: Mutex::default(),
            slabs: Mutex::default(),
            diagnostic: Mutex::default(),
            reverse_counts: Default::default(),
            reverse_workers: Mutex::default(),
        }));
        // SAFETY: host is initialized and has no aliases until it is passed to entry.
        unsafe {
            (*host).table.ctx = host.cast();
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

    fn start(
        &'static self,
        interface: u32,
        method: u32,
        request: &Value,
        stream: bool,
    ) -> Arc<Probe> {
        let table = self.bundle.get().unwrap();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        // Offset the borrowed pointer so that free() cannot validly free it.
        let mut backing = vec![0; 32];
        serde_json::to_writer(&mut backing, request).unwrap();
        let probe = Arc::new(Probe {
            host: self,
            id,
            legacy_cancel: AtomicU64::default(),
            request: backing.into_boxed_slice(),
            events: Mutex::default(),
            changed: Condvar::new(),
        });
        self.probes.lock().unwrap().push(Arc::clone(&probe));
        let header = CallHeader {
            struct_size: size_of::<CallHeader>() as u32,
            call_id: id,
            interface_id: interface,
            method_id: method,
            encoding: table.bootstrap_encoding,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: if interface == INTERFACE_HANDSHAKE {
                0
            } else {
                TOKEN
            },
            request: bytes(&probe.request[32..]),
            attachments: Attachments {
                ptr: ptr::null(),
                len: 0,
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
                        let mut slabs = probe.host.slabs.lock().unwrap();
                        let Some(backing) = slabs.live.remove(&item.slab_id) else {
                            probe
                                .host
                                .fault(format!("invalid slab transfer {}", item.slab_id));
                            continue;
                        };
                        let offset =
                            (item.bytes.ptr as usize).checked_sub(backing.as_ptr() as usize);
                        match offset.and_then(|offset| backing.get(offset..)?.get(..item.bytes.len))
                        {
                            Some(slice) => output.push((item.kind, slice.to_vec())),
                            None => probe
                                .host
                                .fault(format!("invalid slab range {}", item.slab_id)),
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
    let mut slabs = host.slabs.lock().unwrap();
    if size == 0 || size > 1024 * 1024 || slabs.live.len() >= 16 {
        return STATUS_RESOURCE_EXHAUSTED;
    }
    let mut backing = vec![0; size].into_boxed_slice();
    slabs.next += 1;
    let token = slabs.next;
    unsafe {
        id.write(token);
        out.write(backing.as_mut_ptr());
    }
    slabs.live.insert(token, backing);
    STATUS_OK
}

unsafe extern "C" fn release_slab(ctx: *mut c_void, id: Handle) {
    unsafe { release_slabs(ctx, &id, 1) };
}

unsafe extern "C" fn release_slabs(ctx: *mut c_void, ids: *const Handle, len: usize) {
    if len == 0 {
        return;
    }
    let host = unsafe { &*ctx.cast::<Host>() };
    let mut slabs = host.slabs.lock().unwrap();
    for &id in unsafe { std::slice::from_raw_parts(ids, len) } {
        if slabs.live.remove(&id).is_none() {
            if id > 0 && id <= slabs.next {
                host.fault(format!("double release of host slab handle {id}"));
            } else {
                host.fault(format!("invalid host slab handle {id}"));
            }
        }
    }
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
    let code = if header.interface_id != INTERFACE_SESSION_STORE
        || host.reverse_granted.get() != Some(&true)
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
        || header.encoding != ENCODING_PROTOJSON
        || !serde_json::from_slice::<wire::SessionRef>(&unsafe { copy(header.request) })
            .is_ok_and(|r| matches!(r.session.as_str(), "conformance" | "conformance-error"))
    {
        host.fault("invalid SessionStore.SessionExists reverse request");
        STATUS_INVALID_ARGUMENT
    } else {
        let request: wire::SessionRef =
            serde_json::from_slice(&unsafe { copy(header.request) }).unwrap();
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
                &json!({"handle": handle.to_string()}),
                false,
            );
            let healthy = health.terminal(STATUS_OK).is_ok_and(|reply| {
                serde_json::from_slice::<wire::bundle::HealthResponse>(&reply.bytes)
                    .is_ok_and(|r| r.healthy)
            });
            let (code, response) = if healthy && application_error {
                (STATUS_ABORTED, bytes(b"{}"))
            } else if healthy {
                (STATUS_OK, bytes(br#"{"exists":true}"#))
            } else {
                host.fault("nested Service.Health reverse call failed");
                (STATUS_INTERNAL, bytes(b"{}"))
            };
            let status = Status {
                code,
                message: bytes(b""),
                detail: bytes(b""),
            };
            unsafe { complete(user as *mut c_void, id, &status, response, ptr::null()) };
        });
        host.reverse_workers.lock().unwrap().push(worker);
        return;
    };
    let status = Status {
        code,
        message: bytes(b""),
        detail: bytes(b""),
    };
    unsafe { complete(user, id, &status, bytes(b"{}"), ptr::null()) };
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

fn tool(handle: u64, operation: &str) -> Value {
    json!({"handle": handle.to_string(), "calls": [{
        "operationId": operation, "contextToken": TOKEN.to_string(),
        "call": {"callId": operation, "tool": "conformance"},
    }]})
}

fn run(path: &Path) -> Result<(), String> {
    let path = CString::new(path.canonicalize().unwrap().as_os_str().as_encoded_bytes()).unwrap();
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
    let host_ptr = Host::allocate();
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

    let result = std::panic::catch_unwind(|| {
        assert_eq!(table.abi_major, ABI_MAJOR);
        assert_eq!(table.struct_size as usize, size_of::<BundleTable>());
        assert_eq!(table.bootstrap_encoding, ENCODING_PROTOJSON);
        assert!(
            table.call.is_some()
                && table.invoke.is_some()
                && table.cancel_call.is_some()
                && table.grant.is_some()
                && table.release_handles.is_some()
                && table.finish.is_some()
        );
        exercise(host)
    });
    let finished = cleanup(host, !matches!(result, Ok(Ok(()))));
    let diagnostic = host.check();
    let empty = host.slabs.lock().unwrap().live.is_empty();
    if finished == Some(STATUS_OK) {
        // SAFETY: Finish acknowledged quiescence and reverse workers joined.
        unsafe { drop(Box::from_raw(host_ptr)) };
    }
    diagnostic?;
    match result {
        Err(panic) => std::panic::resume_unwind(panic),
        Ok(result) => result?,
    }
    assert_eq!(finished, Some(STATUS_OK), "bundle finish failed");
    assert!(empty, "unreleased host slab handles");
    Ok(())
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
            && let Some(handle) = host.service_handle.get()
        {
            let stop = host.start(
                INTERFACE_SERVICE,
                SERVICE_STOP,
                &json!({"handle": handle.to_string()}),
                false,
            );
            let _ = stop.wait(|events| events.terminal.is_some());
        }
    }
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

fn exercise(host: &'static Host) -> Result<(), String> {
    use wire::handshake::{
        DescribeResponse, InterfaceGrant, NegotiateRequest, UnavailableInterface, UnavailableReason,
    };
    let description = host
        .start(INTERFACE_HANDSHAKE, HANDSHAKE_DESCRIBE, &json!({}), false)
        .terminal(STATUS_OK)?;
    let desc: DescribeResponse = serde_json::from_slice(&description.bytes).unwrap();
    assert!(!desc.bundle_id.is_empty() && !desc.bundle_version.is_empty());
    assert!(desc.encodings.contains(&(wire::Encoding::Protojson as i32)));
    assert!(
        desc.requires
            .iter()
            .any(|r| r.interface == SESSION_STORE && r.min_revision == 1)
    );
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
    host.service_handle.set(service).unwrap();
    let mut negotiation = NegotiateRequest {
        host_version: "1.0.0".into(),
        encoding: wire::Encoding::Protojson as i32,
        encodings: vec![wire::Encoding::Protojson as i32],
        unavailable: desc
            .optional
            .iter()
            .map(|r| UnavailableInterface {
                interface: r.interface.clone(),
                reason: UnavailableReason::NotOffered as i32,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    host.start(
        INTERFACE_HANDSHAKE,
        HANDSHAKE_NEGOTIATE,
        &serde_json::to_value(&negotiation).unwrap(),
        false,
    )
    .terminal(STATUS_FAILED_PRECONDITION)?;
    negotiation.granted.push(InterfaceGrant {
        interface: SESSION_STORE.into(),
        interface_id: INTERFACE_SESSION_STORE,
        revision: 1,
    });
    host.start(
        INTERFACE_HANDSHAKE,
        HANDSHAKE_NEGOTIATE,
        &serde_json::to_value(&negotiation).unwrap(),
        false,
    )
    .terminal(STATUS_OK)?;
    host.reverse_granted.set(true).unwrap();

    let service_call = |method| {
        host.start(
            INTERFACE_SERVICE,
            method,
            &json!({"handle": service.to_string()}),
            false,
        )
    };
    service_call(SERVICE_START).terminal(STATUS_OK)?;

    let tool_call = |operation| {
        host.start(
            INTERFACE_TOOL,
            TOOL_SUBMIT_BATCH,
            &tool(tool_handle, operation),
            false,
        )
    };
    let check = tool_call("check");
    let reply = check.terminal(STATUS_OK)?;
    let output: wire::bundle::SubmitBatchResponse = serde_json::from_slice(&reply.bytes).unwrap();
    assert_eq!(output.completions.len(), 1);
    let item = &output.completions[0];
    assert_eq!(item.operation_id, "check");
    assert!(
        matches!(item.result.as_ref().and_then(|r| r.outcome.as_ref()),
        Some(wire::tool_result::Outcome::Output(index)) if index.index == 0)
    );
    assert_eq!(
        reply.attachments,
        [(ATTACHMENT_SLAB, br#"{"exists":true}"#.to_vec())],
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

    let pending = tool_call("wait");
    host.grant(&pending, 1, STATUS_FAILED_PRECONDITION);
    tool_call("check").terminal(STATUS_RESOURCE_EXHAUSTED)?;
    host.cancel(&pending);
    host.cancel(&pending);
    pending.terminal(STATUS_CANCELLED)?;

    let start_stream = || host.start(STREAM, 1, &json!({"handle": stream.to_string()}), true);
    let first = start_stream();
    host.check()?;
    host.grant(&first, 1, STATUS_OK);
    host.grant(&first, u64::MAX, STATUS_OUT_OF_RANGE);
    host.grant(&first, 1, STATUS_OK);
    let received = |probe: &Probe, expected| -> Result<(), String> {
        probe.wait(|events| events.frames.len() > expected)?;
        let events = probe.events.lock().unwrap();
        host.check()?;
        let (count, payload) = &events.frames[expected];
        let offset = expected * 2 + 1;
        assert_eq!(*count, 2);
        assert_eq!(
            serde_json::from_slice::<Value>(payload).unwrap(),
            json!({"items":[offset, offset+1]})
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

    service_call(SERVICE_STOP).terminal(STATUS_OK)?;
    host.stopped.store(true, Ordering::Relaxed);
    let health = service_call(SERVICE_HEALTH).terminal(STATUS_OK)?;
    assert!(
        !serde_json::from_slice::<wire::bundle::HealthResponse>(&health.bytes)
            .unwrap()
            .healthy
    );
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

fn compile(dir: &Path, fault: &str) -> PathBuf {
    // Embed the sources so this also runs from the archived CI test binary.
    let source = dir.join("conformance.c");
    std::fs::write(&source, include_str!("fixtures/conformance.c")).unwrap();
    std::fs::write(
        dir.join("hya_bundle.h"),
        include_str!("../../hya-native-v3-wire/include/hya_bundle.h"),
    )
    .unwrap();
    let path = dir.join(format!("{fault}{}", std::env::consts::DLL_SUFFIX));
    let output = Command::new("cc")
        .args([
            "-std=c11", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-pthread",
        ])
        .arg(format!("-DCONFORMANCE_FAULT={fault}"))
        .arg(source)
        .arg("-o")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

// Native dispatch and finish can block before returning to Rust. The parent
// owns the wall-clock deadline and never loads the library itself.
fn run_child(path: &Path, timeout: Duration) -> (Output, bool) {
    let stdout = tempfile::NamedTempFile::new().unwrap();
    let stderr = tempfile::NamedTempFile::new().unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "library_child", "--nocapture"])
        .env(
            "HYA_V3_CONFORMANCE_CHILD_LIBRARY",
            path.canonicalize().unwrap(),
        )
        .stdout(Stdio::from(stdout.reopen().unwrap()))
        .stderr(Stdio::from(stderr.reopen().unwrap()))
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
    let mut child = command.spawn().unwrap();
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break (status, false);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // SAFETY: child is unreaped, and process_group(0) made it leader.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            // Kill the direct child even if native code changed its group.
            let _ = child.kill();
            break (child.wait().unwrap(), true);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    };
    (
        Output {
            status,
            stdout: std::fs::read(stdout.path()).unwrap(),
            stderr: std::fs::read(stderr.path()).unwrap(),
        },
        timed_out,
    )
}

fn assert_conforms(path: &Path) {
    let (output, timed_out) = run_child(path, RUN_TIMEOUT);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !timed_out,
        "conformance run exceeded {RUN_TIMEOUT:?}: {stderr}"
    );
    assert!(output.status.success(), "{stderr}");
}

#[test]
fn c_fixture_conforms() {
    let dir = tempfile::tempdir().unwrap();
    assert_conforms(&compile(dir.path(), "CLEAN"));
}

#[test]
fn detects_protocol_faults() {
    let dir = tempfile::tempdir().unwrap();
    for (fault, expected) in [
        ("DOUBLE_COMPLETE", "double completion"),
        ("LATE_FRAME", "frame after terminal completion"),
        ("OVER_CREDIT", "frame exceeds granted credits"),
        ("DOUBLE_RELEASE", "double release of host slab handle"),
        ("INVALID_RELEASE", "invalid host slab handle"),
        ("UNDECLARED", "call to undeclared host interface 2"),
        ("UNGRANTED", "call to ungranted host interface 6"),
        (
            "BORROWED_OUTPUT",
            "tool output must transfer a live host slab",
        ),
        ("NO_HANDLE_RELEASE", "returned status 0, expected 5"),
        ("NONEMPTY_TERMINAL", "nonempty stream terminal message"),
        ("MISSING_TERMINAL", "timed out waiting for a callback"),
    ] {
        let (output, timed_out) = run_child(&compile(dir.path(), fault), RUN_TIMEOUT);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !timed_out && output.status.code() == Some(101),
            "{fault}: {output:?}"
        );
        assert!(stderr.contains(expected), "{fault}: {stderr}");
        if fault == "MISSING_TERMINAL" {
            assert!(stderr.contains("fixture: finish joined worker"), "{stderr}");
        }
    }
}

#[test]
fn blocking_invoke_is_killed_and_reaped() {
    let dir = tempfile::tempdir().unwrap();
    let path = compile(dir.path(), "BLOCKING_INVOKE");
    let (output, timed_out) = run_child(&path, Duration::from_secs(3));
    assert!(timed_out, "{output:?}");
    assert_eq!(output.status.signal(), Some(libc::SIGKILL));
    assert!(String::from_utf8_lossy(&output.stderr).contains("fixture: blocking inside invoke"));
}

#[test]
fn foreign_free_crashes_only_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let path = compile(dir.path(), "FOREIGN_FREE");
    let (output, timed_out) = run_child(&path, RUN_TIMEOUT);
    assert!(!timed_out, "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fixture: freeing borrowed request"),
        "{output:?}"
    );
    assert!(
        matches!(
            output.status.signal(),
            Some(libc::SIGABRT | libc::SIGSEGV | libc::SIGBUS)
        ),
        "foreign free did not crash: {output:?}"
    );
}

#[test]
#[ignore = "supply a library implementing the documented conformance profile"]
fn compiled_library() {
    let path = std::env::var_os("HYA_V3_CONFORMANCE_LIBRARY")
        .unwrap_or_else(|| panic!("set HYA_V3_CONFORMANCE_LIBRARY to the compiled library path"));
    assert_conforms(Path::new(&path));
}

#[test]
#[ignore = "internal subprocess entry point"]
fn library_child() {
    if let Some(path) = std::env::var_os("HYA_V3_CONFORMANCE_CHILD_LIBRARY") {
        run(Path::new(&path)).unwrap();
    }
}
