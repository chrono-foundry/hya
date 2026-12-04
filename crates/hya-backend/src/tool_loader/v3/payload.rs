use std::ptr::{self, NonNull};

use hya_native_v3_wire::handles::HandleTable;

use super::ffi;

pub(super) type Slabs = HandleTable<SlabAllocation>;

/// Owns the allocation while a foreign peer holds the raw data pointer.
#[derive(Debug)]
pub(super) struct SlabAllocation(
    NonNull<[u8]>,
    #[cfg(test)] pub(super) Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
);

// SAFETY: ownership is transferred between threads. The registry does not
// access the data until its one owner takes it back from the peer.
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
        // SAFETY: this owner is the only capability to reclaim the allocation.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
        #[cfg(test)]
        if let Some(count) = &self.1 {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// An encoded message and its out-of-band attachments.
pub(crate) type Payload = hya_native_v3_wire::rpc::Encoded<Attachment>;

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
        // SAFETY: receipt took exclusive ownership of the allocation and
        // checked the range. A Rust borrow now keeps the buffer alive.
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

/// Caller must supply a live, initialized array for the duration of the borrow.
pub(super) unsafe fn slice<'a, T>(pointer: *const T, len: usize) -> Option<&'a [T]> {
    if len == 0 {
        Some(&[])
    } else if pointer.is_null() || len > isize::MAX as usize / size_of::<T>() {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(pointer, len) })
    }
}

// These pointers are lent through terminal completion by the ABI caller.
pub(super) struct BorrowedPayload(pub ffi::Bytes, pub ffi::Attachments);

// SAFETY: request descriptors and their bytes are immutable while lent.
unsafe impl Send for BorrowedPayload {}

impl BorrowedPayload {
    pub(super) unsafe fn receive(self, slabs: &Slabs) -> Option<Payload> {
        unsafe { receive(self.0, self.1, slabs) }
    }
}

pub(super) unsafe fn discard(attachments: ffi::Attachments, slabs: &Slabs) {
    if let Some(descriptors) = unsafe { slice(attachments.ptr, attachments.len) } {
        for descriptor in descriptors {
            if descriptor.kind == ffi::ATTACHMENT_SLAB {
                slabs.remove(descriptor.slab_id);
            }
        }
    }
}

// Slab IDs are consumed on receipt. Validate the range against the
// allocation and use the allocation's provenance to access its bytes.
pub(super) unsafe fn receive(
    message: ffi::Bytes,
    attachments: ffi::Attachments,
    slabs: &Slabs,
) -> Option<Payload> {
    let descriptors = unsafe { slice(attachments.ptr, attachments.len) }?;
    let mut valid = true;
    let attachments = descriptors
        .iter()
        .filter_map(|attachment| {
            let result = match attachment.kind {
                ffi::ATTACHMENT_BORROWED => unsafe {
                    slice(attachment.bytes.ptr, attachment.bytes.len)
                }
                .map(|data| Attachment::Bytes {
                    media: attachment.media,
                    data: data.to_vec(),
                }),
                ffi::ATTACHMENT_SLAB => slabs.remove(attachment.slab_id).and_then(|data| {
                    let start = (attachment.bytes.ptr as usize).checked_sub(data.ptr() as usize)?;
                    let end = start.checked_add(attachment.bytes.len)?;
                    (end <= data.len()).then_some(Attachment::Slab(Slab {
                        media: attachment.media,
                        data,
                        range: start..end,
                    }))
                }),
                _ => None,
            };
            valid &= result.is_some();
            result
        })
        .collect();
    let message = unsafe { slice(message.ptr, message.len) }?.to_vec();
    valid.then_some(Payload {
        message,
        attachments,
    })
}

// Owns borrowed bytes until the caller or callback returns. Slabs transfer
// independently of this backing storage.
pub(super) struct EncodedPayload {
    message: Vec<u8>,
    borrowed: Vec<Vec<u8>>,
    descriptors: Vec<ffi::Attachment>,
}

// SAFETY: descriptors point into owned immutable buffers or into the host slab
// table. Rust never dereferences the descriptors after transferring the slabs.
unsafe impl Send for EncodedPayload {}
// SAFETY: the borrowed buffers and descriptor array are immutable.
unsafe impl Sync for EncodedPayload {}

impl EncodedPayload {
    pub(super) fn new(payload: Payload, slabs: &Slabs) -> Result<Self, ffi::StatusCode> {
        let mut encoded = Self {
            message: payload.message,
            borrowed: Vec::new(),
            descriptors: Vec::with_capacity(payload.attachments.len()),
        };
        for attachment in payload.attachments {
            let desc = match attachment {
                Attachment::Bytes { media, data } => {
                    let bytes = bytes(&data);
                    encoded.borrowed.push(data);
                    ffi::Attachment {
                        kind: ffi::ATTACHMENT_BORROWED,
                        bytes,
                        slab_id: 0,
                        media,
                    }
                }
                Attachment::Slab(slab) => {
                    let ptr = slab.data.ptr();
                    let bytes = ffi::Bytes {
                        ptr: ptr.wrapping_add(slab.range.start),
                        len: slab.range.len(),
                    };
                    let Some(id) = slabs.insert(slab.data) else {
                        for desc in &encoded.descriptors {
                            if desc.kind == ffi::ATTACHMENT_SLAB {
                                slabs.remove(desc.slab_id);
                            }
                        }
                        return Err(ffi::STATUS_RESOURCE_EXHAUSTED);
                    };
                    ffi::Attachment {
                        kind: ffi::ATTACHMENT_SLAB,
                        bytes,
                        slab_id: id.handle_id,
                        media: slab.media,
                    }
                }
            };
            encoded.descriptors.push(desc);
        }
        Ok(encoded)
    }

    pub(super) fn message(&self) -> ffi::Bytes {
        bytes(&self.message)
    }

    pub(super) fn attachments(&self) -> ffi::Attachments {
        ffi::Attachments {
            ptr: self.descriptors.as_ptr(),
            len: self.descriptors.len(),
        }
    }
}
