//! The library test binary's one global allocator. The counter is off
//! (`None`) until a test switches it on for its own thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Requested bytes, for the request-setup allocation tests.
    pub(crate) static REQUESTED: Cell<Option<usize>> = const { Cell::new(None) };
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
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        request(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;
