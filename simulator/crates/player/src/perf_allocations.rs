//! Counts successful Rust allocator requests on the profiled thread.
use std::{alloc::{GlobalAlloc, Layout, System}, cell::Cell};

#[derive(Clone, Copy, Default)]
pub(super) struct Sample {
    pub(super) allocations: u64,
    pub(super) reallocations: u64,
    pub(super) bytes: u64,
}

thread_local! {
    static ACTIVE: Cell<Option<Sample>> = const { Cell::new(None) };
}

fn record(pointer: *mut u8, bytes: usize, reallocation: bool) {
    if pointer.is_null() { return; }
    let _ = ACTIVE.try_with(|active| {
        if let Some(mut sample) = active.get() {
            if reallocation {
                sample.reallocations = sample.reallocations.saturating_add(1);
            } else {
                sample.allocations = sample.allocations.saturating_add(1);
            }
            sample.bytes = sample.bytes.saturating_add(bytes as u64);
            active.set(Some(sample));
        }
    });
}

struct ProfiledAllocator;

#[global_allocator]
static ALLOCATOR: ProfiledAllocator = ProfiledAllocator;

// Delegate each allocation and its layout directly to the system allocator.
unsafe impl GlobalAlloc for ProfiledAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        record(pointer, layout.size(), false);
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        record(pointer, layout.size(), false);
        pointer
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, next_size: usize) -> *mut u8 {
        let next = unsafe { System.realloc(pointer, layout, next_size) };
        record(next, next_size, true);
        next
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout); }
    }
}

struct Capture(Option<Sample>);

impl Drop for Capture {
    fn drop(&mut self) {
        let inner = ACTIVE.with(Cell::take).unwrap_or_default();
        if let Some(mut outer) = self.0 {
            outer.allocations = outer.allocations.saturating_add(inner.allocations);
            outer.reallocations = outer.reallocations.saturating_add(inner.reallocations);
            outer.bytes = outer.bytes.saturating_add(inner.bytes);
            ACTIVE.with(|active| active.set(Some(outer)));
        }
    }
}

pub(super) fn capture<T>(operation: impl FnOnce() -> T) -> (T, Sample) {
    let _restore = Capture(ACTIVE.with(|active| active.replace(Some(Sample::default()))));
    let result = operation();
    (result, ACTIVE.with(Cell::get).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_capture_has_a_known_request_budget() {
        let layout = Layout::from_size_align(24, 8).unwrap();
        let (_, outer) = capture(|| {
            let (pointer, inner) = capture(|| unsafe { ALLOCATOR.alloc_zeroed(layout) });
            assert!(!pointer.is_null());
            assert_eq!(inner.allocations, 1);
            assert_eq!(inner.bytes, 24);
            unsafe { ALLOCATOR.dealloc(pointer, layout); }
        });
        assert_eq!(outer.allocations, 1);
        assert_eq!(outer.bytes, 24);
        let (_, idle) = capture(|| {});
        assert_eq!(idle.allocations, 0);
    }
}
