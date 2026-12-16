//! Count successful System allocations using the test binary's thread-local counters.

use std::alloc::{GlobalAlloc, Layout, System};

use super::{on_alloc, on_dealloc};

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
