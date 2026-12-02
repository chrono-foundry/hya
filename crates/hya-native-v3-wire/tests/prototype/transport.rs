use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashSet, VecDeque},
    ffi::c_void,
    mem::{MaybeUninit, size_of},
    ptr,
    rc::Rc,
};

use hya_native_v3_wire::ffi::*;
use prost::Message;
use serde::{Serialize, de::DeserializeOwned};

use super::operations::{State, dispatch};

pub const EMPTY: Bytes = bytes(&[]);
pub const NO_ATTACHMENTS: Attachments = attachments(&[]);

pub const fn bytes(value: &[u8]) -> Bytes {
    Bytes {
        ptr: value.as_ptr(),
        len: value.len(),
    }
}

pub const fn attachments(value: &[Attachment]) -> Attachments {
    Attachments {
        ptr: value.as_ptr(),
        len: value.len(),
    }
}

pub fn borrowed(value: &[u8], media: u32) -> Attachment {
    Attachment {
        kind: ATTACHMENT_BORROWED,
        bytes: bytes(value),
        slab_id: 0,
        media,
    }
}

// All raw views are consumed within the lifetime documented by the C table.
pub unsafe fn slice<'a, T>(ptr: *const T, len: usize) -> &'a [T] {
    if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Encoding {
    Protobuf = ENCODING_PROTOBUF as isize,
    Protojson = ENCODING_PROTOJSON as isize,
}

impl Encoding {
    fn from_raw(raw: u32) -> Result<Self, StatusCode> {
        match raw {
            ENCODING_PROTOBUF => Ok(Self::Protobuf),
            ENCODING_PROTOJSON => Ok(Self::Protojson),
            _ => Err(STATUS_INVALID_ARGUMENT),
        }
    }

    pub fn encode(self, value: &(impl Message + Serialize)) -> Vec<u8> {
        match self {
            Self::Protobuf => value.encode_to_vec(),
            Self::Protojson => serde_json::to_vec(value).unwrap(),
        }
    }

    pub fn decode<T: Message + Default + DeserializeOwned>(
        self,
        data: &[u8],
    ) -> Result<T, StatusCode> {
        match self {
            Self::Protobuf => T::decode(data).map_err(|_| STATUS_INVALID_ARGUMENT),
            Self::Protojson => serde_json::from_slice(data).map_err(|_| STATUS_INVALID_ARGUMENT),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub copies: u64,
    pub request_bytes: u64,
    pub response_bytes: u64,
    pub calls: u64,
    pub callbacks: u64,
    pub pushes: u64,
    pub drains: u64,
    pub readable: u64,
    pub writable: u64,
}

pub struct Packet {
    pub body: Vec<u8>,
    pub attachments: Vec<Attachment>,
}

impl Packet {
    pub fn encoded(encoding: Encoding, value: &(impl Message + Serialize)) -> Self {
        Self {
            body: encoding.encode(value),
            attachments: Vec::new(),
        }
    }
}

pub struct Incoming<'a> {
    pub encoding: Encoding,
    pub body: &'a [u8],
    pub attachments: &'a [Attachment],
}

impl Incoming<'_> {
    pub fn decode<T: Message + Default + DeserializeOwned>(&self) -> Result<T, StatusCode> {
        self.encoding.decode(self.body)
    }
}

pub type Reply = Result<Packet, StatusCode>;

pub struct Endpoint {
    pub state: RefCell<State>,
    pub counts: Cell<Counts>,
    transport: RefCell<Transport>,
    host: HostTable,
    bundle: BundleTable,
    next_call: Cell<u64>,
}

impl Endpoint {
    pub fn new(state: State) -> Rc<Self> {
        Rc::new_cyclic(|weak: &std::rc::Weak<Self>| {
            let host = HostTable {
                abi_major: ABI_MAJOR,
                struct_size: size_of::<HostTable>() as u32,
                ctx: weak.as_ptr().cast_mut().cast(),
                call: Some(call),
                cancel: Some(cancel),
                alloc_batch_buf: Some(alloc),
                release_batch_buf: Some(release),
                conduit_open: Some(hya_v3_conduit_open),
                conduit_push: Some(hya_v3_conduit_push),
                conduit_drain: Some(hya_v3_conduit_drain),
                conduit_close: Some(hya_v3_conduit_close),
                log: None,
                grant: None,
                release_handles: None,
                release_batch_bufs: None,
                invoke: None,
                cancel_call: None,
                conduit_open_batch: None,
                conduit_push_batch: None,
                conduit_drain_batch: None,
            };
            let mut bundle = BundleTable {
                abi_major: 0,
                struct_size: size_of::<BundleTable>() as u32,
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
            };
            let entry: EntryFn = hya_v3_entry;
            assert_eq!(unsafe { entry(&host, &mut bundle) }, STATUS_OK);
            Self {
                state: RefCell::new(state),
                counts: Cell::default(),
                transport: RefCell::default(),
                host,
                bundle,
                next_call: Cell::new(1),
            }
        })
    }

    fn notify(&self, id: Handle, edge: u32) {
        unsafe { self.bundle.conduit_notify.unwrap()(self.bundle.ctx, id, edge) };
    }

    pub fn count(&self, update: impl FnOnce(&mut Counts)) {
        let mut counts = self.counts.get();
        update(&mut counts);
        self.counts.set(counts);
    }

    pub fn invoke<R, F: FnOnce(StatusCode, &[u8], &[Attachment]) -> R>(
        &self,
        host_call: bool,
        encoding: Encoding,
        route: (u32, u32),
        body: &[u8],
        input: &[Attachment],
        accept: F,
    ) -> R {
        struct Completion<F, R> {
            id: u64,
            accept: Option<F>,
            result: Option<R>,
        }

        unsafe extern "C" fn complete<R, F: FnOnce(StatusCode, &[u8], &[Attachment]) -> R>(
            user: *mut c_void,
            id: u64,
            status: *const Status,
            body: Bytes,
            att: *const Attachments,
        ) {
            let completion = unsafe { &mut *user.cast::<Completion<F, R>>() };
            assert_eq!(id, completion.id);
            let (status, att) = unsafe { ((*status).code, *att) };
            completion.result = Some(completion.accept.take().unwrap()(
                status,
                unsafe { slice(body.ptr, body.len) },
                unsafe { slice(att.ptr, att.len) },
            ));
        }

        let id = self.next_call.get();
        self.next_call.set(id + 1);
        let mut result = Completion {
            id,
            accept: Some(accept),
            result: None,
        };
        let header = CallHeader {
            struct_size: size_of::<CallHeader>() as u32,
            call_id: id,
            interface_id: route.0,
            method_id: route.1,
            encoding: encoding as u32,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: 1,
            request: bytes(body),
            attachments: attachments(input),
        };
        let (ctx, call) = if host_call {
            (self.host.ctx, self.host.call)
        } else {
            (self.bundle.ctx, self.bundle.call)
        };
        let mut cancellation = u64::MAX;
        unsafe {
            call.unwrap()(
                ctx,
                &header,
                complete::<R, F>,
                ptr::from_mut(&mut result).cast(),
                None,
                &mut cancellation,
            )
        };
        assert_eq!(cancellation, 0);
        result.result.unwrap()
    }

    pub fn slab(&self, size: usize, media: u32, fill: impl FnOnce(&mut [u8])) -> Attachment {
        let mut handle = 0;
        let mut pointer = ptr::null_mut();
        assert_eq!(
            unsafe {
                self.host.alloc_batch_buf.unwrap()(self.host.ctx, size, &mut handle, &mut pointer)
            },
            STATUS_OK
        );
        fill(unsafe { std::slice::from_raw_parts_mut(pointer, size) });
        Attachment {
            kind: ATTACHMENT_SLAB,
            bytes: Bytes {
                ptr: pointer,
                len: size,
            },
            slab_id: handle,
            media,
        }
    }

    pub fn copy_to_slab(&self, data: &[u8], media: u32) -> Attachment {
        self.count(|counts| counts.copies += 1);
        self.slab(data.len(), media, |dest| dest.copy_from_slice(data))
    }

    pub fn release_slab(&self, att: Attachment) {
        unsafe { self.host.release_batch_buf.unwrap()(self.host.ctx, att.slab_id) };
    }

    pub fn owns_slab(&self, att: Attachment) -> bool {
        self.transport
            .borrow()
            .slabs
            .get(&att.slab_id)
            .is_some_and(|slab| slab.available_range(att.bytes))
    }

    pub fn read_slab<R>(&self, att: Attachment, read: impl FnOnce(&[u8]) -> R) -> R {
        let transport = self.transport.borrow();
        assert!(transport.slabs[&att.slab_id].available_range(att.bytes));
        read(unsafe { slice(att.bytes.ptr, att.bytes.len) })
    }

    pub fn open(&self, encoding: Encoding, cap: u64, message_type: &str) -> ConduitGrant {
        let desc = ConduitDesc {
            struct_size: size_of::<ConduitDesc>() as u32,
            direction: BUNDLE_TO_HOST,
            delivery_class: DELIVERY_LOSSLESS_ORDERED,
            encoding: encoding as u32,
            session_byte_cap: cap,
            message_type: bytes(message_type.as_bytes()),
            filter: EMPTY,
        };
        let mut grant = MaybeUninit::uninit();
        assert_eq!(
            unsafe { self.host.conduit_open.unwrap()(self.host.ctx, 1, &desc, grant.as_mut_ptr()) },
            STATUS_OK
        );
        unsafe { grant.assume_init() }
    }

    pub fn push(&self, id: Handle, records: &[ConduitRecord]) -> (StatusCode, ConduitPushResult) {
        let batch = ConduitBatch {
            ptr: records.as_ptr(),
            len: records.len(),
        };
        let mut result = ConduitPushResult {
            accepted: 0,
            dropped: 0,
            conflated: 0,
            credit_bytes: 0,
        };
        let status =
            unsafe { self.host.conduit_push.unwrap()(self.host.ctx, id, &batch, &mut result) };
        (status, result)
    }

    pub unsafe fn drain<R>(
        &self,
        id: Handle,
        limit: u64,
        read: impl FnOnce(&[ConduitRecord]) -> R,
    ) -> R {
        let mut batch = MaybeUninit::uninit();
        assert_eq!(
            unsafe {
                self.host.conduit_drain.unwrap()(self.host.ctx, id, limit, batch.as_mut_ptr())
            },
            STATUS_OK
        );
        let batch = unsafe { batch.assume_init() };
        // The benchmark consumer does not reenter drain/close while reading the view.
        read(unsafe { slice(batch.ptr, batch.len) })
    }

    pub fn close(&self, id: Handle) -> ConduitCloseResult {
        let mut result = MaybeUninit::uninit();
        assert_eq!(
            unsafe { self.host.conduit_close.unwrap()(self.host.ctx, id, result.as_mut_ptr()) },
            STATUS_OK
        );
        unsafe { result.assume_init() }
    }
}

unsafe extern "C" fn hya_v3_entry(host: *const HostTable, bundle: *mut BundleTable) -> StatusCode {
    if unsafe { (*host).abi_major } != ABI_MAJOR
        || (unsafe { (*host).struct_size } as usize) < HOST_TABLE_V3_0_SIZE
        || (unsafe { (*bundle).struct_size } as usize) < BUNDLE_TABLE_V3_0_SIZE
    {
        return STATUS_FAILED_PRECONDITION;
    }
    // This in-process fixture shares one context and dispatcher across both tables.
    let offered = unsafe { (*bundle).struct_size };
    unsafe {
        bundle.write(BundleTable {
            abi_major: ABI_MAJOR,
            struct_size: offered.min(size_of::<BundleTable>() as u32),
            ctx: (*host).ctx,
            bootstrap_encoding: ENCODING_PROTOBUF,
            call: Some(call),
            cancel: Some(cancel),
            conduit_notify: Some(notify),
            grant: None,
            release_handles: None,
            finish: None,
            invoke: None,
            cancel_call: None,
        });
    }
    STATUS_OK
}

unsafe extern "C" fn notify(ctx: *mut c_void, _: Handle, edge: u32) {
    let endpoint = unsafe { &*ctx.cast::<Endpoint>() };
    endpoint.count(|counts| {
        if edge == CONDUIT_READABLE {
            counts.readable += 1
        } else {
            counts.writable += 1
        }
    });
}

unsafe extern "C" fn cancel(_: *mut c_void, _: Cancel) {}

unsafe extern "C" fn call(
    ctx: *mut c_void,
    header: *const CallHeader,
    complete: CompleteFn,
    user: *mut c_void,
    _: Option<FrameFn>,
    out_cancel: *mut Cancel,
) {
    let endpoint = unsafe { &*ctx.cast::<Endpoint>() };
    endpoint.count(|counts| counts.calls += 1);
    unsafe { out_cancel.write(0) };
    let id = unsafe { (*header).call_id };
    let reply = if (unsafe { (*header).struct_size } as usize) < CALL_HEADER_V3_0_SIZE {
        Err(STATUS_INVALID_ARGUMENT)
    } else {
        let header = unsafe { &*header };
        endpoint.count(|counts| counts.request_bytes += header.request.len as u64);
        Encoding::from_raw(header.encoding).and_then(|encoding| {
            let incoming = Incoming {
                encoding,
                body: unsafe { slice(header.request.ptr, header.request.len) },
                attachments: unsafe { slice(header.attachments.ptr, header.attachments.len) },
            };
            dispatch(endpoint, header.interface_id, header.method_id, incoming)
        })
    };
    let (code, packet) = match &reply {
        Ok(packet) => (STATUS_OK, Some(packet)),
        Err(code) => (*code, None),
    };
    let status = Status {
        code,
        message: EMPTY,
        detail: EMPTY,
    };
    let body = packet.map_or(EMPTY, |packet| bytes(&packet.body));
    let att = packet.map_or(NO_ATTACHMENTS, |packet| attachments(&packet.attachments));
    endpoint.count(|counts| {
        counts.callbacks += 1;
        counts.response_bytes += body.len as u64;
    });
    unsafe { complete(user, id, &status, body, &att) };
}

const SLAB_CAP: usize = 32 * 1024 * 1024;
const CONDUIT_CAP: usize = 16 * 1024 * 1024;
const RECORD_CAP: usize = 64 * 1024;

struct Slab {
    bytes: Vec<u8>,
    queued: bool,
}

impl Slab {
    fn available_range(&self, range: Bytes) -> bool {
        !self.queued
            && range
                .ptr
                .addr()
                .checked_sub(self.bytes.as_ptr().addr())
                .is_some_and(|offset| {
                    offset <= self.bytes.len() && range.len <= self.bytes.len() - offset
                })
    }
}

#[derive(Default)]
struct Transport {
    next: Handle,
    slabs: BTreeMap<Handle, Slab>,
    slab_bytes: usize,
    conduits: BTreeMap<Handle, Conduit>,
    reserved: usize,
}

impl Transport {
    fn handle(&mut self) -> Handle {
        self.next += 1;
        self.next
    }

    fn release(&mut self, id: Handle) {
        if let Some(data) = self.slabs.remove(&id) {
            self.slab_bytes -= data.bytes.len();
        }
    }
}

unsafe extern "C" fn alloc(
    ctx: *mut c_void,
    size: usize,
    id: *mut Handle,
    out: *mut *mut u8,
) -> StatusCode {
    let endpoint = unsafe { &*ctx.cast::<Endpoint>() };
    let mut transport = endpoint.transport.borrow_mut();
    if size > SLAB_CAP - transport.slab_bytes {
        return STATUS_RESOURCE_EXHAUSTED;
    }
    let handle = transport.handle();
    let mut buffer = vec![0; size];
    unsafe {
        id.write(handle);
        out.write(buffer.as_mut_ptr());
    }
    transport.slabs.insert(
        handle,
        Slab {
            bytes: buffer,
            queued: false,
        },
    );
    transport.slab_bytes += size;
    STATUS_OK
}

unsafe extern "C" fn release(ctx: *mut c_void, id: Handle) {
    let endpoint = unsafe { &*ctx.cast::<Endpoint>() };
    let mut transport = endpoint.transport.borrow_mut();
    if transport.slabs.get(&id).is_some_and(|slab| !slab.queued) {
        transport.release(id);
    }
}

struct Stored {
    record: ConduitRecord,
    // The descriptors point into these allocations, which survive moves of Stored.
    _inline: Vec<Vec<u8>>,
    _attachments: Vec<Attachment>,
    charge: usize,
}

#[derive(Default)]
struct Conduit {
    cap: usize,
    max_record: usize,
    used: usize,
    waiting: bool,
    pending: VecDeque<Stored>,
    read: VecDeque<Stored>,
    view: Vec<ConduitRecord>,
}

unsafe extern "C" fn hya_v3_conduit_open(
    ctx: *mut c_void,
    token: Handle,
    desc: *const ConduitDesc,
    grant: *mut ConduitGrant,
) -> StatusCode {
    let endpoint = unsafe { &*ctx.cast::<Endpoint>() };
    if (unsafe { (*desc).struct_size } as usize) < size_of::<ConduitDesc>() || token != 1 {
        return STATUS_INVALID_ARGUMENT;
    }
    let desc = unsafe { &*desc };
    if desc.delivery_class != DELIVERY_LOSSLESS_ORDERED
        || desc.direction != BUNDLE_TO_HOST
        || Encoding::from_raw(desc.encoding).is_err()
        || desc.session_byte_cap == 0
    {
        return STATUS_INVALID_ARGUMENT;
    }
    let mut transport = endpoint.transport.borrow_mut();
    let cap = (desc.session_byte_cap.min(CONDUIT_CAP as u64) as usize)
        .min(CONDUIT_CAP - transport.reserved);
    if cap < size_of::<ConduitRecord>() {
        return STATUS_RESOURCE_EXHAUSTED;
    }
    let max_record = cap.min(RECORD_CAP);
    let id = transport.handle();
    transport.reserved += cap;
    transport.conduits.insert(
        id,
        Conduit {
            cap,
            max_record,
            ..Conduit::default()
        },
    );
    unsafe {
        grant.write(ConduitGrant {
            id,
            conduit_cap: cap as u64,
            max_record_bytes: max_record as u64,
        })
    };
    STATUS_OK
}

unsafe extern "C" fn hya_v3_conduit_push(
    ctx: *mut c_void,
    id: Handle,
    batch: *const ConduitBatch,
    result: *mut ConduitPushResult,
) -> StatusCode {
    let endpoint = unsafe { &*ctx.cast::<Endpoint>() };
    endpoint.count(|counts| counts.pushes += 1);
    let mut transport = endpoint.transport.borrow_mut();
    let Transport {
        slabs, conduits, ..
    } = &mut *transport;
    let Some(conduit) = conduits.get_mut(&id) else {
        return STATUS_NOT_FOUND;
    };
    let batch = unsafe { *batch };
    let records = unsafe { slice(batch.ptr, batch.len) };
    let mut slab_ids = HashSet::new();
    let mut charges = Vec::with_capacity(records.len());
    for record in records {
        if record.kind != CONDUIT_RECORD_DATA
            || record.conflation_key.len != 0
            || record.dropped != 0
            || record.attachments.len > conduit.max_record / size_of::<Attachment>()
        {
            return STATUS_INVALID_ARGUMENT;
        }
        let local = unsafe { slice(record.attachments.ptr, record.attachments.len) };
        let mut charge = size_of::<ConduitRecord>() + size_of_val(local);
        for att in std::iter::once(&record.payload).chain(local) {
            match att.kind {
                ATTACHMENT_BORROWED
                    if att.bytes.len <= conduit.max_record - charge.min(conduit.max_record) =>
                {
                    charge += att.bytes.len;
                }
                ATTACHMENT_SLAB
                    if slabs
                        .get(&att.slab_id)
                        .is_some_and(|slab| slab.available_range(att.bytes))
                        && slab_ids.insert(att.slab_id) => {}
                _ => return STATUS_INVALID_ARGUMENT,
            }
        }
        if charge > conduit.max_record {
            return STATUS_INVALID_ARGUMENT;
        }
        charges.push(charge);
    }

    let was_empty = conduit.pending.is_empty();
    let mut accepted = 0;
    for (record, charge) in records.iter().zip(charges) {
        if charge > conduit.cap - conduit.used {
            break;
        }
        let mut record = *record;
        let mut inline = Vec::new();
        let mut copy = |mut att: Attachment| {
            if att.kind == ATTACHMENT_BORROWED && att.bytes.len != 0 {
                inline.push(unsafe { slice(att.bytes.ptr, att.bytes.len) }.to_vec());
                att.bytes = bytes(inline.last().unwrap());
                endpoint.count(|counts| counts.copies += 1);
            } else if att.kind == ATTACHMENT_SLAB {
                slabs.get_mut(&att.slab_id).unwrap().queued = true;
            }
            att
        };
        let local: Vec<_> = unsafe { slice(record.attachments.ptr, record.attachments.len) }
            .iter()
            .copied()
            .map(&mut copy)
            .collect();
        record.payload = copy(record.payload);
        record.attachments = attachments(&local);
        conduit.pending.push_back(Stored {
            record,
            _inline: inline,
            _attachments: local,
            charge,
        });
        conduit.used += charge;
        accepted += 1;
    }
    if was_empty && accepted != 0 {
        endpoint.notify(id, CONDUIT_READABLE);
    }
    let full = accepted != records.len();
    conduit.waiting |= full;
    unsafe {
        result.write(ConduitPushResult {
            accepted,
            dropped: 0,
            conflated: 0,
            credit_bytes: if full {
                0
            } else {
                (conduit.cap - conduit.used) as u64
            },
        });
    }
    if full {
        STATUS_RESOURCE_EXHAUSTED
    } else {
        STATUS_OK
    }
}

unsafe extern "C" fn hya_v3_conduit_drain(
    ctx: *mut c_void,
    id: Handle,
    max_bytes: u64,
    out: *mut ConduitBatch,
) -> StatusCode {
    let endpoint = unsafe { &*ctx.cast::<Endpoint>() };
    endpoint.count(|counts| counts.drains += 1);
    let mut transport = endpoint.transport.borrow_mut();
    let Transport {
        slabs, conduits, ..
    } = &mut *transport;
    let Some(conduit) = conduits.get_mut(&id) else {
        return STATUS_NOT_FOUND;
    };
    conduit.view.clear();
    conduit.read.clear();
    let mut remaining = max_bytes;
    while conduit
        .pending
        .front()
        .is_some_and(|record| record.charge as u64 <= remaining)
    {
        let stored = conduit.pending.pop_front().unwrap();
        remaining -= stored.charge as u64;
        conduit.used -= stored.charge;
        for att in std::iter::once(&stored.record.payload).chain(&stored._attachments) {
            if att.kind == ATTACHMENT_SLAB {
                slabs.get_mut(&att.slab_id).unwrap().queued = false;
            }
        }
        conduit.view.push(stored.record);
        conduit.read.push_back(stored);
    }
    if conduit.waiting && conduit.cap - conduit.used >= conduit.max_record {
        conduit.waiting = false;
        endpoint.notify(id, CONDUIT_WRITABLE);
    }
    unsafe {
        out.write(ConduitBatch {
            ptr: conduit.view.as_ptr(),
            len: conduit.view.len(),
        })
    };
    STATUS_OK
}

unsafe extern "C" fn hya_v3_conduit_close(
    ctx: *mut c_void,
    id: Handle,
    out: *mut ConduitCloseResult,
) -> StatusCode {
    let endpoint = unsafe { &*ctx.cast::<Endpoint>() };
    let mut transport = endpoint.transport.borrow_mut();
    let Some(conduit) = transport.conduits.remove(&id) else {
        return STATUS_NOT_FOUND;
    };
    let undelivered_lossless = conduit.pending.len() as u64;
    for stored in conduit.pending {
        for att in std::iter::once(&stored.record.payload).chain(&stored._attachments) {
            if att.kind == ATTACHMENT_SLAB {
                transport.release(att.slab_id);
            }
        }
    }
    transport.reserved -= conduit.cap;
    unsafe {
        out.write(ConduitCloseResult {
            undelivered_lossless,
        })
    };
    STATUS_OK
}

pub fn record(seq: u64, payload: Attachment, local: &[Attachment]) -> ConduitRecord {
    ConduitRecord {
        kind: CONDUIT_RECORD_DATA,
        seq,
        conflation_key: EMPTY,
        payload,
        dropped: 0,
        attachments: attachments(local),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn independent_c_bundle_transfers_slab_and_drains_conduit() {
    use std::{ffi::CString, os::unix::ffi::OsStrExt, path::Path, process::Command};

    let crate_path = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("hya-abi-v3-ffi.so");
    let build = Command::new("cc")
        .args([
            "-std=c11", "-Wall", "-Wextra", "-Werror", "-fPIC", "-shared",
        ])
        .arg("-I")
        .arg(crate_path.join("include"))
        .arg(crate_path.join("tests/prototype/ffi_probe.c"))
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let path = CString::new(output.as_os_str().as_bytes()).unwrap();
    let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    assert!(!library.is_null());
    let drive = unsafe { libc::dlsym(library, c"drive_v3".as_ptr()) };
    assert!(!drive.is_null());
    type Drive = unsafe extern "C" fn(*const HostTable) -> libc::c_int;
    let drive: Drive = unsafe { std::mem::transmute(drive) };
    let endpoint = super::operations::endpoint();
    let status = unsafe { drive(&endpoint.host) };
    assert_eq!(unsafe { libc::dlclose(library) }, 0);
    assert_eq!(status, 0);
    let transport = endpoint.transport.borrow();
    assert!(transport.slabs.is_empty());
    assert!(transport.conduits.is_empty());
    let counts = endpoint.counts.get();
    assert_eq!(
        (
            counts.calls,
            counts.pushes,
            counts.drains,
            counts.readable,
            counts.copies
        ),
        (0, 1, 1, 1, 0)
    );
}
