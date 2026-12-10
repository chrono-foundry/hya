//! The library test binary's one global allocator. The counter is off
//! (`None`) until a test switches it on for its own thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Net and gross allocated bytes, for the store read-in-code tests.
    pub(crate) static ALLOCATED: Cell<Option<(i64, u64)>> = const { Cell::new(None) };
}

fn on_alloc(bytes: usize) {
    let _ = ALLOCATED.try_with(|c| {
        if let Some((net, gross)) = c.get() {
            c.set(Some((net + bytes as i64, gross + bytes as u64)));
        }
    });
}

fn on_dealloc(bytes: usize) {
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
