use std::ptr::{self, NonNull};

use hya_native_v3_wire::handles::HandleTable;

use super::ffi;

pub(super) type Slabs = HandleTable<SlabAllocation>;

#[derive(Debug)]
pub(super) struct SlabAllocation(
    NonNull<[u8]>,
    #[cfg(test)] pub(super) Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
);

// SAFETY: ownership transfers between threads; only the sole owner accesses the data.
unsafe impl Send for SlabAllocation {}

impl SlabAllocation {
    pub(super) fn new(data: Box<[u8]>) -> Self {
        Self(
            NonNull::from(Box::leak(data)),
            #[cfg(test)]
            None,
        )
    }
    pub(super) fn ptr(&self) -> *mut u8 {
        self.0.as_ptr().cast::<u8>()
    }
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

impl Drop for SlabAllocation {
    fn drop(&mut self) {
        // SAFETY: sole reclamation capability for the leaked boxed slice.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
        #[cfg(test)]
        if let Some(count) = &self.1 {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// An encoded message and its out-of-band attachments.
pub type Payload = hya_native_v3_wire::rpc::Encoded<Attachment>;

/// Attachment data owned by Rust after the FFI callback.
#[derive(Debug)]
pub enum Attachment {
    /// Bytes copied from a borrowed slice.
    Bytes {
        /// ABI media tag.
        media: u32,
        /// Owned copy.
        data: Vec<u8>,
    },
    /// Transferred host allocation. May be retained beyond completion.
    Slab(Slab),
}

/// A transferred slab. Reading its range does not copy the backing buffer.
#[derive(Debug)]
pub struct Slab {
    pub(super) media: u32,
    pub(super) data: SlabAllocation,
    pub(super) range: std::ops::Range<usize>,
}

impl Slab {
    /// Put host-owned bytes in a transferable slab attachment.
    pub fn new(media: u32, data: Box<[u8]>) -> Self {
        let range = 0..data.len();
        Self {
            media,
            data: SlabAllocation::new(data),
            range,
        }
    }
    /// ABI media tag.
    pub fn media(&self) -> u32 {
        self.media
    }
    /// Valid range within the slab.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: exclusive ownership of the allocation and bounds checked on receipt.
        unsafe { &self.data.0.as_ref()[self.range.clone()] }
    }
}

impl AsRef<[u8]> for Slab {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

pub(super) fn bytes(slice: &[u8]) -> ffi::Bytes {
    ffi::Bytes {
        ptr: slice.as_ptr(),
        len: slice.len(),
    }
}

pub(super) const EMPTY: ffi::Bytes = ffi::Bytes {
    ptr: ptr::null(),
    len: 0,
};

pub(super) unsafe fn slice<'a, T>(ptr: *const T, len: usize) -> Option<&'a [T]> {
    if len == 0 {
        Some(&[])
    } else if ptr.is_null() || len > isize::MAX as usize / size_of::<T>() {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(ptr, len) })
    }
}

pub(super) struct BorrowedPayload(pub ffi::Bytes, pub ffi::Attachments);
// SAFETY: request descriptors and their bytes are immutable while lent.
unsafe impl Send for BorrowedPayload {}

impl BorrowedPayload {
    pub(super) unsafe fn receive(self, slabs: &Slabs) -> Option<Payload> {
        unsafe { receive(self.0, self.1, slabs) }
    }
}

pub(super) unsafe fn discard(attachments: ffi::Attachments, slabs: &Slabs) {
    if let Some(descs) = unsafe { slice(attachments.ptr, attachments.len) } {
        for d in descs.iter().filter(|d| d.kind == ffi::ATTACHMENT_SLAB) {
            slabs.remove(d.slab_id);
        }
    }
}

pub(super) unsafe fn receive(
    message: ffi::Bytes,
    attachments: ffi::Attachments,
    slabs: &Slabs,
) -> Option<Payload> {
    let descs = unsafe { slice(attachments.ptr, attachments.len) }?;
    let mut valid = true;
    let attachments = descs
        .iter()
        .filter_map(|a| {
            let item = match a.kind {
                ffi::ATTACHMENT_BORROWED => {
                    unsafe { slice(a.bytes.ptr, a.bytes.len) }.map(|d| Attachment::Bytes {
                        media: a.media,
                        data: d.to_vec(),
                    })
                }
                ffi::ATTACHMENT_SLAB => slabs.remove(a.slab_id).and_then(|data| {
                    let start = (a.bytes.ptr as usize).checked_sub(data.ptr() as usize)?;
                    let end = start.checked_add(a.bytes.len)?;
                    (end <= data.len()).then_some(Attachment::Slab(Slab {
                        media: a.media,
                        data,
                        range: start..end,
                    }))
                }),
                _ => None,
            };
            valid &= item.is_some();
            item
        })
        .collect();
    let message = unsafe { slice(message.ptr, message.len) }?.to_vec();
    valid.then_some(Payload {
        message,
        attachments,
    })
}

pub(super) struct EncodedPayload {
    message: Vec<u8>,
    borrowed: Vec<Vec<u8>>,
    descriptors: Vec<ffi::Attachment>,
}

// SAFETY: descriptors point into immutable buffers or the host slab table.
unsafe impl Send for EncodedPayload {}
unsafe impl Sync for EncodedPayload {}

impl EncodedPayload {
    pub(super) fn new(payload: Payload, slabs: &Slabs) -> Result<Self, ffi::StatusCode> {
        let mut out = Self {
            message: payload.message,
            borrowed: Vec::new(),
            descriptors: Vec::with_capacity(payload.attachments.len()),
        };
        for a in payload.attachments {
            let desc = match a {
                Attachment::Bytes { media, data } => {
                    let b = bytes(&data);
                    out.borrowed.push(data);
                    ffi::Attachment {
                        kind: ffi::ATTACHMENT_BORROWED,
                        bytes: b,
                        slab_id: 0,
                        media,
                    }
                }
                Attachment::Slab(slab) => {
                    let b = ffi::Bytes {
                        ptr: slab.data.ptr().wrapping_add(slab.range.start),
                        len: slab.range.len(),
                    };
                    let Some(id) = slabs.insert(slab.data) else {
                        for d in out
                            .descriptors
                            .iter()
                            .filter(|d| d.kind == ffi::ATTACHMENT_SLAB)
                        {
                            slabs.remove(d.slab_id);
                        }
                        return Err(ffi::STATUS_RESOURCE_EXHAUSTED);
                    };
                    ffi::Attachment {
                        kind: ffi::ATTACHMENT_SLAB,
                        bytes: b,
                        slab_id: id.handle_id,
                        media: slab.media,
                    }
                }
            };
            out.descriptors.push(desc);
        }
        Ok(out)
    }
    pub(super) fn message(&self) -> ffi::Bytes {
        bytes(&self.message)
    }
    pub(super) fn attachments(&self) -> ffi::Attachments {
        ffi::Attachments {
            ptr: out_ptr(&self.descriptors),
            len: self.descriptors.len(),
        }
    }
}

fn out_ptr<T>(v: &[T]) -> *const T {
    v.as_ptr()
}
