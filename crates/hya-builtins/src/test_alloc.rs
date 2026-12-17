//! The library test binary's one global allocator. All counters are off
//! (`None`) until a test switches one on for its own thread.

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

#[path = "../../../tests/fixtures/counting_allocator.rs"]
mod counting;
