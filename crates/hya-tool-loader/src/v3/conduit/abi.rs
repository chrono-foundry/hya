use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr;

use super::*;
use crate::tool_loader::v3::generation::Anchor;
use crate::tool_loader::v3::payload::EMPTY;

pub(in crate::tool_loader::v3) unsafe extern "C" fn open_batch(
    ctx: *mut c_void,
    token: Handle,
    config: *const ConduitConfig,
    out: *mut ConduitHandle,
) -> StatusCode {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    anchor.guarded(STATUS_INTERNAL, || {
        if out.is_null()
            || config.is_null()
            || (unsafe { config.cast::<u32>().read() } as usize) < size_of::<ConduitConfig>()
        {
            return STATUS_INVALID_ARGUMENT;
        }
        unsafe { out.write(0) };
        let Some(inbound) = anchor.inbound.upgrade() else {
            return STATUS_CLOSED;
        };
        if anchor.conduits.workers.is_closed() {
            return STATUS_CLOSED;
        }
        if !lock(&inbound.controls.scopes).contains_key(&token) {
            return STATUS_PERMISSION_DENIED;
        }
        match anchor
            .conduits
            .open(unsafe { config.read() }, &anchor.runtime)
        {
            Ok(id) => {
                unsafe { out.write(id) };
                STATUS_OK
            }
            Err(code) => code,
        }
    })
}

pub(in crate::tool_loader::v3) unsafe extern "C" fn push_batch(
    ctx: *mut c_void,
    id: ConduitHandle,
    headers: *const c_void,
    len: usize,
    stride: usize,
    out: *mut ConduitPushBatchResult,
) -> StatusCode {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    anchor.guarded(STATUS_INTERNAL, || {
        let Some(out) = (unsafe { out.as_mut() }) else {
            return STATUS_INVALID_ARGUMENT;
        };
        *out = ConduitPushBatchResult::default();
        let Ok(queue) = anchor.conduits.get(id) else {
            return STATUS_CLOSED;
        };
        let base = size_of::<ConduitRecordHeader>();
        if len != 0 && (headers.is_null() || stride < base || len > isize::MAX as usize / stride) {
            return STATUS_INVALID_ARGUMENT;
        }
        let status = queue.write(BUNDLE_TO_HOST, out, |state| {
            anchor.slabs.with_entries(|slabs| {
                let mut seen = HashSet::new();
                let mut parsed = Vec::with_capacity(len);
                for i in 0..len {
                    // SAFETY: C lends len strided headers, with the known prefix initialized.
                    let header = unsafe {
                        headers
                            .cast::<u8>()
                            .add(i * stride)
                            .cast::<ConduitRecordHeader>()
                            .read_unaligned()
                    };
                    if !(base..=stride).contains(&(header.header_size as usize)) {
                        return Err(STATUS_INVALID_ARGUMENT);
                    }
                    let backing = if header.slab_id == 0 {
                        if header.slab_offset != 0 || header.payload_len != 0 {
                            return Err(STATUS_INVALID_ARGUMENT);
                        }
                        0
                    } else {
                        let slab = slabs.get(&header.slab_id).ok_or(STATUS_INVALID_ARGUMENT)?;
                        if !seen.insert(header.slab_id)
                            || header.slab_offset > slab.len()
                            || header.payload_len > slab.len() - header.slab_offset
                        {
                            return Err(STATUS_INVALID_ARGUMENT);
                        }
                        slab.len()
                    };
                    parsed.push((queue.candidate(header, backing)?, header));
                }
                Ok(queue.push(state, parsed, |mut header| {
                    let payload = slabs.remove(&header.slab_id).map(|data| Slab {
                        media: MEDIA_OPAQUE,
                        data,
                        range: header.slab_offset..header.slab_offset + header.payload_len,
                    });
                    header.header_size = base as u32;
                    header.slab_id = 0;
                    ConduitItem { header, payload }
                }))
            })
        });
        if status == STATUS_OK && out.consumed != len {
            STATUS_TRY_AGAIN
        } else {
            status
        }
    })
}

pub(in crate::tool_loader::v3) unsafe extern "C" fn drain_batch(
    ctx: *mut c_void,
    id: ConduitHandle,
    session_id: u64,
    out: *mut ConduitRead,
    capacity: usize,
    out_len: *mut usize,
) -> StatusCode {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    anchor.guarded(STATUS_INTERNAL, || {
        if out_len.is_null()
            || (capacity != 0 && out.is_null())
            || capacity > isize::MAX as usize / size_of::<ConduitRead>()
        {
            return STATUS_INVALID_ARGUMENT;
        }
        unsafe { out_len.write(0) };
        let items = match anchor
            .conduits
            .get(id)
            .and_then(|queue| queue.drain(HOST_TO_BUNDLE, session_id, capacity))
        {
            Ok(items) => items,
            Err(code) => return code,
        };
        let mut allocations = Vec::new();
        let mut rows = Vec::with_capacity(items.len());
        for ConduitItem { header, payload } in items {
            let has_slab = payload.is_some();
            let bytes = payload.map_or(EMPTY, |slab| {
                let bytes = Bytes {
                    ptr: slab.data.ptr().wrapping_add(slab.range.start),
                    len: slab.range.len(),
                };
                allocations.push(slab.data);
                bytes
            });
            rows.push((
                has_slab,
                ConduitRead {
                    header,
                    payload: bytes,
                },
            ));
        }
        let Some(ids) = anchor.slabs.insert_batch(allocations) else {
            // No further reads can transfer slabs once the ID space is exhausted.
            anchor.conduits.close_all();
            return STATUS_RESOURCE_EXHAUSTED;
        };
        let count = rows.len();
        let mut slab_id = ids.start;
        for (i, (has_slab, mut row)) in rows.into_iter().enumerate() {
            if has_slab {
                row.header.slab_id = slab_id;
                slab_id += 1;
            }
            unsafe { out.add(i).write(row) };
        }
        unsafe { out_len.write(count) };
        STATUS_OK
    })
}

pub(in crate::tool_loader::v3) unsafe extern "C" fn close(
    ctx: *mut c_void,
    id: Handle,
    out: *mut ConduitCloseResult,
) -> StatusCode {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    anchor.guarded(STATUS_INTERNAL, || {
        if out.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        match anchor.conduits.close(id) {
            Ok(undelivered_lossless) => {
                unsafe {
                    ptr::write(
                        out,
                        ConduitCloseResult {
                            undelivered_lossless,
                        },
                    )
                };
                STATUS_OK
            }
            Err(code) => code,
        }
    })
}
