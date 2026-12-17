//! The library test binary's one global allocator. The counter is off
//! (`None`) until a test switches it on for its own thread.

use std::cell::Cell;

thread_local! {
    /// Net and gross allocated bytes, for the store read-in-code tests.
    pub(crate) static ALLOCATED: Cell<Option<(i64, u64)>> = const { Cell::new(None) };
}

/// Count gross allocation requests on the current test thread.
pub(crate) fn count_allocations(run: impl FnOnce()) -> u64 {
    ALLOCATED.set(Some((0, 0)));
    run();
    let Some((_, bytes)) = ALLOCATED.take() else {
        panic!("the measured code disabled allocation tracking");
    };
    bytes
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

#[path = "../../../tests/fixtures/counting_allocator.rs"]
mod counting;
