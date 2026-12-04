//! The library test binary's one global allocator. Each counter is off
//! (`None`) until a test switches it on for its own thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Live and peak live bytes, for the paged-read memory test.
    pub(crate) static LIVE_PEAK: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    /// Requested bytes, for the request-setup allocation tests.
    pub(crate) static REQUESTED: Cell<Option<usize>> = const { Cell::new(None) };
}

fn live_change(allocated: usize, freed: usize) {
    let _ = LIVE_PEAK.try_with(|state| {
        if let Some((live, peak)) = state.get() {
            let live = live.saturating_sub(freed) + allocated;
            state.set(Some((live, peak.max(live))));
        }
    });
}

fn request(bytes: usize) {
    let _ = REQUESTED.try_with(|counter| {
        if let Some(previous) = counter.get() {
            counter.set(Some(previous + bytes));
        }
    });
}

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        request(layout.size());
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            live_change(layout.size(), 0);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        live_change(0, layout.size());
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        request(size);
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            live_change(size, layout.size());
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;
