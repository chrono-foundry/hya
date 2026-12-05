//! The library test binary's one global allocator. All counters are off
//! (`None`) until a test switches one on for its own thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Requested bytes, for the request-setup allocation tests.
    pub(crate) static REQUESTED: Cell<Option<usize>> = const { Cell::new(None) };
    /// Live and peak live bytes, for the paged-read memory test.
    pub(crate) static LIVE_PEAK: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    /// Net and gross allocated bytes, for the store read-in-code tests.
    pub(crate) static ALLOCATED: Cell<Option<(i64, u64)>> = const { Cell::new(None) };
}

fn on_alloc(bytes: usize) {
    let _ = REQUESTED.try_with(|c| {
        if let Some(prev) = c.get() {
            c.set(Some(prev + bytes));
        }
    });
    let _ = LIVE_PEAK.try_with(|s| {
        if let Some((live, peak)) = s.get() {
            let live = live + bytes;
            s.set(Some((live, peak.max(live))));
        }
    });
    let _ = ALLOCATED.try_with(|c| {
        if let Some((net, gross)) = c.get() {
            c.set(Some((net + bytes as i64, gross + bytes as u64)));
        }
    });
}

fn on_dealloc(bytes: usize) {
    let _ = LIVE_PEAK.try_with(|s| {
        if let Some((live, peak)) = s.get() {
            s.set(Some((live.saturating_sub(bytes), peak)));
        }
    });
    let _ = ALLOCATED.try_with(|c| {
        if let Some((net, gross)) = c.get() {
            c.set(Some((net - bytes as i64, gross)));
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
