//! Credited, batched ABI conduits with host-owned slab transfers.
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::{MaybeUninit, offset_of, size_of};
use std::ptr;
use std::sync::{Arc, Mutex, Weak};

use hya_native_v3_wire::ffi::{self, *};
use tokio::sync::Notify;

use crate::{Res, lock, ok};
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
pub struct Conduit<'a>(u64, Endpoint<'a>);

enum Endpoint<'a> {
    Native(&'a Conduits, Arc<Notify>),
    Memory(&'a crate::test_host::TestHost),
}

impl<'a> Conduit<'a> {
    pub(crate) fn memory(id: u64, host: &'a crate::test_host::TestHost) -> Self {
        Self(id, Endpoint::Memory(host))
    }
    /// Wire identity to send to the other peer.
    pub fn id(&self) -> u64 {
        self.0
    }
    /// Push the batch, waiting for readiness if backpressure blocks a suffix.
    pub async fn push(&self, batch: &mut ConduitBatch) -> Res<ConduitPushBatchResult> {
        let (h, changed) = match &self.1 {
            Endpoint::Native(h, c) => (*h, c),
            Endpoint::Memory(h) => return h.push_dir(self.0, batch, BUNDLE_TO_HOST).await,
        };
        let push = h.push.ok_or(STATUS_UNIMPLEMENTED)?;
        let mut slabs = VecDeque::with_capacity(batch.len());
        for i in batch.iter() {
            slabs.push_back(h.alloc(&i.payload)?);
        }
        let (mut tot, hsz) = (
            ConduitPushBatchResult::default(),
            size_of::<ConduitRecordHeader>(),
        );
        while !batch.is_empty() {
            let ready = changed.notified();
            let hdrs: Vec<_> = batch
                .iter()
                .zip(&slabs)
                .map(|(i, s)| hdr(i, s.1, hsz))
                .collect();
            let (ptr, len, mut r) = (
                hdrs.as_ptr().cast(),
                hdrs.len(),
                ConduitPushBatchResult::default(),
            );
            // SAFETY: hdrs own their storage, and slabs stay live through transfer.
            let code = unsafe { push(h.ctx, self.0, ptr, len, hsz, &mut r) };
            ok(matches!(code, STATUS_OK | STATUS_TRY_AGAIN), code)?;
            slabs.drain(..r.consumed).for_each(|mut s| s.1 = 0);
            batch.drain(..r.consumed);
            tot.consumed += r.consumed;
            tot.dropped += r.dropped;
            tot.conflated += r.conflated;
            if code == STATUS_TRY_AGAIN {
                ready.await;
            }
        }
        Ok(tot)
    }
    /// Drain a nonempty batch, waiting for a readable edge if necessary.
    pub async fn read(&self, session_id: u64, capacity: usize) -> Res<ConduitBatch> {
        ok(capacity != 0, STATUS_INVALID_ARGUMENT)?;
        let (h, changed) = match &self.1 {
            Endpoint::Native(h, c) => (*h, c),
            Endpoint::Memory(h) => {
                return h
                    .read_dir(self.0, session_id, capacity, HOST_TO_BUNDLE)
                    .await;
            }
        };
        let drain = h.drain.ok_or(STATUS_UNIMPLEMENTED)?;
        loop {
            let ready = changed.notified();
            if let Some(items) = try_drain(h, drain, self.0, session_id, capacity)? {
                return Ok(items);
            }
            ready.await;
        }
    }
    /// Close explicitly and return the number of undelivered lossless records.
    pub fn close(&self) -> Res<u64> {
        match self.1 {
            Endpoint::Native(h, _) => {
                let close = h.close.ok_or(STATUS_UNIMPLEMENTED)?;
                let mut r = MaybeUninit::uninit();
                ok_code(unsafe { close(h.ctx, self.0, r.as_mut_ptr()) })?;
                Ok(unsafe { r.assume_init() }.undelivered_lossless)
            }
            Endpoint::Memory(h) => h.close_conduit(self.0),
        }
    }
}

fn hdr(i: &ConduitRecord, slab_id: u64, hsz: usize) -> ConduitRecordHeader {
    ConduitRecordHeader {
        header_size: hsz as u32,
        kind: i.kind,
        flags: i.flags,
        session_id: i.session_id,
        stream_id: i.stream_id,
        seq: i.seq,
        conflation_key: i.conflation_key,
        slab_id,
        slab_offset: 0,
        payload_len: i.payload.len(),
    }
}

fn try_drain(
    h: &Conduits,
    f: ConduitDrainBatchFn,
    id: u64,
    sid: u64,
    cap: usize,
) -> Res<Option<ConduitBatch>> {
    let mut recs = vec![MaybeUninit::<ConduitRead>::uninit(); cap];
    let (ptr, mut n) = (recs.as_mut_ptr().cast(), 0);
    // SAFETY: the host initializes the returned prefix.
    ok_code(unsafe { f(h.ctx, id, sid, ptr, cap, &mut n) })?;
    if n == 0 {
        return Ok(None);
    }
    let mut items = ConduitBatch::with_capacity(n);
    for slot in &recs[..n] {
        let ConduitRead {
            header: r,
            payload: p,
        } = unsafe { slot.assume_init() };
        let _slab = Slab(h, r.slab_id);
        // SAFETY: the transferred slab remains live until _slab drops.
        let payload = if p.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(p.ptr, p.len) }.to_vec()
        };
        items.push_back(ConduitRecord {
            kind: r.kind,
            flags: r.flags,
            session_id: r.session_id,
            stream_id: r.stream_id,
            conflation_key: r.conflation_key,
            seq: r.seq,
            payload,
        });
    }
    Ok(Some(items))
}

fn ok_code(code: StatusCode) -> Res<()> {
    ok(code == STATUS_OK, code)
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
        let sz = unsafe { (*host).struct_size } as usize;
        macro_rules! slot {
            ($n:ident, $t:ty) => {
                if sz >= offset_of!(HostTable, $n) + size_of::<Option<$t>>() {
                    unsafe { (*host).$n }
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
        if let Some(f) = self.release_handles {
            unsafe { f(self.ctx, ids.as_ptr(), ids.len()) };
        }
    }
    pub(crate) fn notify(&self, id: u64, edge: u32) {
        let mut e = lock(&self.edges);
        let ready = if edge == CONDUIT_CLOSED {
            e.remove(&id)
        } else {
            e.get(&id).cloned()
        };
        if let Some(n) = ready.and_then(|w| w.upgrade()) {
            n.notify_waiters();
        }
    }
    pub(crate) fn bind(&self, id: u64) -> Conduit<'_> {
        let mut e = lock(&self.edges);
        e.retain(|_, w| w.strong_count() != 0);
        let n = e.get(&id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let n = Arc::new(Notify::new());
            e.insert(id, Arc::downgrade(&n));
            n
        });
        Conduit(id, Endpoint::Native(self, n))
    }
    pub(crate) fn open(&self, token: u64, c: ConduitConfig) -> Res<Conduit<'_>> {
        let open = self.open.ok_or(STATUS_UNIMPLEMENTED)?;
        let cfg = ffi::ConduitConfig {
            struct_size: size_of::<ffi::ConduitConfig>() as u32,
            direction: c.direction,
            delivery_class: c.delivery_class,
            record_kind: c.record_kind,
            session_byte_cap: c.session_byte_cap,
            global_byte_cap: c.global_byte_cap,
            session_record_cap: c.session_record_cap,
            global_record_cap: c.global_record_cap,
        };
        let mut id = 0;
        ok_code(unsafe { open(self.ctx, token, &cfg, &mut id) })?;
        Ok(self.bind(id))
    }
    fn alloc(&self, bytes: &[u8]) -> Res<Slab<'_>> {
        let mut s = Slab(self, 0);
        if !bytes.is_empty() {
            let f = self.alloc.filter(|_| self.release.is_some());
            let f = f.ok_or(STATUS_UNIMPLEMENTED)?;
            let mut out = ptr::null_mut();
            ok_code(unsafe { f(self.ctx, bytes.len(), &mut s.1, &mut out) })?;
            unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len()) };
        }
        Ok(s)
    }
}

struct Slab<'a>(&'a Conduits, u64);
impl Drop for Slab<'_> {
    fn drop(&mut self) {
        if self.1 != 0
            && let Some(f) = self.0.release
        {
            unsafe { f(self.0.ctx, self.1) };
        }
    }
}
