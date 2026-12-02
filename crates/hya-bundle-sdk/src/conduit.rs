//! Credited, batched ABI conduits with host-owned slab transfers.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::{MaybeUninit, offset_of, size_of};
use std::ptr;
use std::sync::{Arc, Mutex, Weak};

use hya_native_v3_wire::ffi::{self, *};
use tokio::sync::Notify;

use crate::{entry::Result, lock};

pub use ffi::{
    BUNDLE_TO_HOST, CONDUIT_RECORD_DATA, ConduitPushBatchResult, DELIVERY_CONFLATABLE,
    DELIVERY_DROPPABLE, DELIVERY_LOSSLESS_ORDERED, HOST_TO_BUNDLE,
};

/// Conduit limits and delivery semantics fixed at open.
pub struct ConduitConfig {
    /// Direction of transfer.
    pub direction: u32,
    /// Lossless, conflatable, or droppable delivery.
    pub delivery_class: u32,
    /// Nominal record type for this conduit.
    pub record_kind: u32,
    /// Maximum bytes charged to one session.
    pub session_byte_cap: u64,
    /// Maximum bytes charged across sessions.
    pub global_byte_cap: u64,
    /// Maximum records held for one session.
    pub session_record_cap: usize,
    /// Maximum records held across sessions.
    pub global_record_cap: usize,
}

/// One record's owned payload and routing metadata.
#[derive(Debug, Clone, Default)]
pub struct ConduitRecord {
    /// Payload kind agreed by the peers.
    pub kind: u32,
    /// Application flags.
    pub flags: u32,
    /// Nonzero session lane.
    pub session_id: u64,
    /// Application stream ID.
    pub stream_id: u64,
    /// Replacement key within the session lane.
    pub conflation_key: u64,
    /// Application sequence number.
    pub seq: u64,
    /// Owned payload bytes.
    pub payload: Vec<u8>,
}

/// Ordered records. A push removes the consumed prefix.
pub type ConduitBatch = VecDeque<ConduitRecord>;

/// A generation-bound endpoint. The owning protocol decides when to close it.
pub struct Conduit<'a> {
    id: u64,
    transport: Endpoint<'a>,
}

enum Endpoint<'a> {
    Native(&'a Conduits, Arc<Notify>),
    Memory(&'a crate::test_host::TestHost),
}

impl<'a> Conduit<'a> {
    pub(crate) fn memory(id: u64, host: &'a crate::test_host::TestHost) -> Self {
        Self {
            id,
            transport: Endpoint::Memory(host),
        }
    }

    /// Wire identity to send to the other peer.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Push the batch, waiting for readiness if backpressure blocks a suffix.
    /// Use one writer per ordered session lane.
    pub async fn push(&self, batch: &mut ConduitBatch) -> Result<ConduitPushBatchResult> {
        let (host, changed) = match &self.transport {
            Endpoint::Native(host, changed) => (*host, changed),
            Endpoint::Memory(host) => return host.push_conduit(self.id, batch).await,
        };
        let push = host.push.ok_or(STATUS_UNIMPLEMENTED)?;
        let mut slabs = batch
            .iter()
            .map(|item| host.allocate(&item.payload))
            .collect::<Result<VecDeque<_>>>()?;
        let mut total = ConduitPushBatchResult::default();
        while !batch.is_empty() {
            let ready = changed.notified();
            let headers: Vec<_> = batch
                .iter()
                .zip(&slabs)
                .map(|(item, slab)| ConduitRecordHeader {
                    header_size: size_of::<ConduitRecordHeader>() as u32,
                    kind: item.kind,
                    flags: item.flags,
                    session_id: item.session_id,
                    stream_id: item.stream_id,
                    seq: item.seq,
                    conflation_key: item.conflation_key,
                    slab_id: slab.id,
                    slab_offset: 0,
                    payload_len: item.payload.len(),
                })
                .collect();
            let mut result = ConduitPushBatchResult::default();
            // SAFETY: headers own their storage, and slabs stay live through transfer.
            let code = unsafe {
                push(
                    host.ctx,
                    self.id,
                    headers.as_ptr().cast(),
                    headers.len(),
                    size_of::<ConduitRecordHeader>(),
                    &mut result,
                )
            };
            if !matches!(code, STATUS_OK | STATUS_TRY_AGAIN) {
                return Err(code.into());
            }
            for mut _slab in slabs.drain(..result.consumed) {
                _slab.id = 0;
            }
            batch.drain(..result.consumed);
            total.consumed += result.consumed;
            total.dropped += result.dropped;
            total.conflated += result.conflated;
            if code == STATUS_TRY_AGAIN {
                ready.await;
            }
        }
        Ok(total)
    }

    /// Drain a nonempty batch, waiting for a readable edge if necessary.
    /// Zero selects round robin across session lanes.
    pub async fn read(&self, session_id: u64, capacity: usize) -> Result<ConduitBatch> {
        if capacity == 0 {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let (host, changed) = match &self.transport {
            Endpoint::Native(host, changed) => (*host, changed),
            Endpoint::Memory(host) => {
                return host.read_conduit(self.id, session_id, capacity).await;
            }
        };
        let drain = host.drain.ok_or(STATUS_UNIMPLEMENTED)?;
        loop {
            let ready = changed.notified();
            if let Some(items) = try_drain(host, drain, self.id, session_id, capacity)? {
                return Ok(items);
            }
            ready.await;
        }
    }

    /// Close explicitly and return the number of undelivered lossless records.
    pub fn close(&self) -> Result<u64> {
        match self.transport {
            Endpoint::Native(host, _) => {
                let close = host.close.ok_or(STATUS_UNIMPLEMENTED)?;
                let mut result = MaybeUninit::uninit();
                status(unsafe { close(host.ctx, self.id, result.as_mut_ptr()) })?;
                Ok(unsafe { result.assume_init() }.undelivered_lossless)
            }
            Endpoint::Memory(host) => host.close_conduit(self.id),
        }
    }
}

fn try_drain(
    host: &Conduits,
    drain: ConduitDrainBatchFn,
    id: u64,
    session_id: u64,
    capacity: usize,
) -> Result<Option<ConduitBatch>> {
    let mut records = vec![MaybeUninit::<ConduitRead>::uninit(); capacity];
    let mut count = 0;
    // SAFETY: the host initializes the returned prefix.
    status(unsafe {
        drain(
            host.ctx,
            id,
            session_id,
            records.as_mut_ptr().cast(),
            capacity,
            &mut count,
        )
    })?;
    if count == 0 {
        return Ok(None);
    }
    let mut items = ConduitBatch::with_capacity(count);
    for slot in &records[..count] {
        let ConduitRead { header, payload } = unsafe { slot.assume_init() };
        let _allocation = Slab {
            host,
            id: header.slab_id,
        };
        let bytes = if payload.len == 0 {
            Vec::new()
        } else {
            // SAFETY: the transferred slab remains live until _allocation drops.
            unsafe { std::slice::from_raw_parts(payload.ptr, payload.len) }.to_vec()
        };
        items.push_back(ConduitRecord {
            kind: header.kind,
            flags: header.flags,
            session_id: header.session_id,
            stream_id: header.stream_id,
            conflation_key: header.conflation_key,
            seq: header.seq,
            payload: bytes,
        });
    }
    Ok(Some(items))
}

fn status(code: StatusCode) -> Result<()> {
    if code == STATUS_OK {
        Ok(())
    } else {
        Err(code.into())
    }
}

pub(crate) struct Conduits {
    ctx: *mut c_void,
    alloc: Option<AllocBatchBufFn>,
    release: Option<ReleaseBatchBufFn>,
    release_handles: Option<ReleaseHandlesFn>,
    open: Option<ConduitOpenBatchFn>,
    push: Option<ConduitPushBatchFn>,
    drain: Option<ConduitDrainBatchFn>,
    close: Option<ConduitCloseFn>,
    edges: Mutex<HashMap<u64, Weak<Notify>>>,
}

// SAFETY: the generation owns the C pointers and the ABI permits concurrent calls.
unsafe impl Send for Conduits {}
unsafe impl Sync for Conduits {}

impl Conduits {
    pub(crate) unsafe fn from_host(host: *const HostTable) -> Self {
        let size = unsafe { (*host).struct_size } as usize;
        macro_rules! slot {
            ($name:ident, $ty:ty) => {
                if size >= offset_of!(HostTable, $name) + size_of::<Option<$ty>>() {
                    unsafe { (*host).$name }
                } else {
                    None
                }
            };
        }
        Self {
            ctx: unsafe { (*host).ctx },
            alloc: slot!(alloc_batch_buf, AllocBatchBufFn),
            release: slot!(release_batch_buf, ReleaseBatchBufFn),
            release_handles: slot!(release_handles, ReleaseHandlesFn),
            open: slot!(conduit_open_batch, ConduitOpenBatchFn),
            push: slot!(conduit_push_batch, ConduitPushBatchFn),
            drain: slot!(conduit_drain_batch, ConduitDrainBatchFn),
            close: slot!(conduit_close, ConduitCloseFn),
            edges: Mutex::default(),
        }
    }

    pub(crate) fn release_handles(&self, ids: &[u64]) {
        if let Some(release) = self.release_handles {
            unsafe { release(self.ctx, ids.as_ptr(), ids.len()) };
        }
    }

    pub(crate) fn notify(&self, id: u64, edge: u32) {
        let mut edges = lock(&self.edges);
        let ready = if edge == CONDUIT_CLOSED {
            edges.remove(&id)
        } else {
            edges.get(&id).cloned()
        };
        if let Some(ready) = ready.and_then(|weak| weak.upgrade()) {
            ready.notify_waiters();
        }
    }

    pub(crate) fn bind(&self, id: u64) -> Conduit<'_> {
        let mut edges = lock(&self.edges);
        edges.retain(|_, readiness| readiness.strong_count() != 0);
        let changed = edges.get(&id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let changed = Arc::new(Notify::new());
            edges.insert(id, Arc::downgrade(&changed));
            changed
        });
        Conduit {
            id,
            transport: Endpoint::Native(self, changed),
        }
    }

    pub(crate) fn open(&self, token: u64, config: ConduitConfig) -> Result<Conduit<'_>> {
        let open = self.open.ok_or(STATUS_UNIMPLEMENTED)?;
        let config = ffi::ConduitConfig {
            struct_size: size_of::<ffi::ConduitConfig>() as u32,
            direction: config.direction,
            delivery_class: config.delivery_class,
            record_kind: config.record_kind,
            session_byte_cap: config.session_byte_cap,
            global_byte_cap: config.global_byte_cap,
            session_record_cap: config.session_record_cap,
            global_record_cap: config.global_record_cap,
        };
        let mut id = 0;
        status(unsafe { open(self.ctx, token, &config, &mut id) })?;
        Ok(self.bind(id))
    }

    fn allocate(&self, bytes: &[u8]) -> Result<Slab<'_>> {
        let mut slab = Slab { host: self, id: 0 };
        if !bytes.is_empty() {
            let alloc = self
                .alloc
                .filter(|_| self.release.is_some())
                .ok_or(STATUS_UNIMPLEMENTED)?;
            let mut out = ptr::null_mut();
            status(unsafe { alloc(self.ctx, bytes.len(), &mut slab.id, &mut out) })?;
            unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len()) };
        }
        Ok(slab)
    }
}

struct Slab<'a> {
    host: &'a Conduits,
    id: u64,
}

impl Drop for Slab<'_> {
    fn drop(&mut self) {
        if self.id != 0
            && let Some(release) = self.host.release
        {
            unsafe { release(self.host.ctx, self.id) };
        }
    }
}
