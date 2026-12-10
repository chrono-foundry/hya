//! The library test binary's one global allocator. All counters are off
//! (`None`) until a test switches one on for its own thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Live and peak live bytes, for the paged-read memory test.
    pub(crate) static LIVE_PEAK: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

fn on_alloc(bytes: usize) {
    let _ = LIVE_PEAK.try_with(|s| {
        if let Some((live, peak)) = s.get() {
            let live = live + bytes;
            s.set(Some((live, peak.max(live))));
        }
    });
}

fn on_dealloc(bytes: usize) {
    let _ = LIVE_PEAK.try_with(|s| {
        if let Some((live, peak)) = s.get() {
            s.set(Some((live.saturating_sub(bytes), peak)));
        }
    });
}

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            on_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        on_dealloc(layout.size());
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            on_dealloc(layout.size());
            on_alloc(size);
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;
