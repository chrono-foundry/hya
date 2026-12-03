use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use anyhow::{Context as _, ensure};
use hya_proto::{MessageId, SessionId};
use hya_provider::{Decoder as _, OpenAiChatDecoder};

thread_local! {
    static ALLOCATIONS: Cell<Option<u64>> = const { Cell::new(None) };
}

struct CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn count() {
    // The counter is thread-local so SQLite and Tokio workers cannot add noise.
    let _ = ALLOCATIONS.try_with(|count| {
        if let Some(value) = count.get() {
            count.set(Some(value + 1));
        }
    });
}

// SAFETY: allocation, reallocation and deallocation all delegate to System.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the allocator caller supplies a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the allocator caller supplies a valid layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        // SAFETY: the pointer and layouts satisfy the allocator contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the pointer and layout identify a live System allocation.
        unsafe { System.dealloc(ptr, layout) }
    }
}

pub(super) fn allocations_per_frame() -> anyhow::Result<u64> {
    const FRAME: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":0,"model":"gpt-5","choices":[{"index":0,"delta":{"content":" tok"},"finish_reason":null}]}"#;

    let mut decoder = OpenAiChatDecoder::new(SessionId::new(), MessageId::new());
    decoder
        .push(FRAME)
        .context("prime the OpenAI Chat decoder")?;
    let mut peak = 0;
    for _ in 0..64 {
        ALLOCATIONS.set(Some(0));
        let decoded = decoder.push(std::hint::black_box(FRAME));
        let allocations = ALLOCATIONS
            .replace(None)
            .context("decoder allocation counter")?;
        ensure!(!decoded?.is_empty(), "decoder discarded the fixture delta");
        peak = peak.max(allocations);
    }
    Ok(peak)
}
