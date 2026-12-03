//! Scoped counters for full-canvas memory work. Disabled outside an explicit
//! profiling capture; these counters do not sample the global allocator.
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Default)]
pub struct CanvasMemorySample {
    pub compared_bytes: u64,
    pub copied_bytes: u64,
    pub allocated_bytes: u64,
    pub allocations: u64,
}

thread_local! {
    static SAMPLE: Cell<Option<CanvasMemorySample>> = const { Cell::new(None) };
}

struct Restore(Option<CanvasMemorySample>);
impl Drop for Restore {
    fn drop(&mut self) { SAMPLE.with(|sample| sample.set(self.0)); }
}

impl CanvasMemorySample {
    pub fn capture<T>(operation: impl FnOnce() -> T) -> (T, Self) {
        let previous = SAMPLE.with(|sample| sample.replace(Some(Self::default())));
        let _restore = Restore(previous);
        let result = operation();
        let sample = SAMPLE.with(|sample| sample.take().unwrap_or_default());
        (result, sample)
    }
}

pub(crate) fn compared(bytes: usize) {
    update(|sample| sample.compared_bytes = sample.compared_bytes.saturating_add(bytes as u64));
}
pub(crate) fn copied(bytes: usize) {
    update(|sample| sample.copied_bytes = sample.copied_bytes.saturating_add(bytes as u64));
}
pub(crate) fn allocated(bytes: usize) {
    if bytes == 0 { return; }
    update(|sample| {
        sample.allocations = sample.allocations.saturating_add(1);
        sample.allocated_bytes = sample.allocated_bytes.saturating_add(bytes as u64);
    });
}
fn update(operation: impl FnOnce(&mut CanvasMemorySample)) {
    SAMPLE.with(|slot| {
        if let Some(mut sample) = slot.get() { operation(&mut sample); slot.set(Some(sample)); }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Canvas, Color};

    #[test]
    fn identity_checks_and_shared_snapshots_avoid_measured_full_canvas_work() -> crate::Result<()> {
        let mut canvas = Canvas::new(8, 8)?;
        canvas.clear(Color::rgba(1, 2, 3, 255));
        let (_, sample) = CanvasMemorySample::capture(|| {
            let shared = canvas.share_snapshot();
            assert!(canvas.try_eq(&shared).unwrap());
        });
        assert_eq!((sample.compared_bytes, sample.copied_bytes, sample.allocated_bytes), (0, 0, 0));
        let mut target = Canvas::new(8, 8)?;
        let (_, sample) = CanvasMemorySample::capture(|| target.copy_from_canvas(&canvas).unwrap());
        assert_eq!(sample.copied_bytes, 256);
        let (_, outer) = CanvasMemorySample::capture(|| {
            copied(2);
            let (_, inner) = CanvasMemorySample::capture(|| copied(3));
            assert_eq!(inner.copied_bytes, 3);
            copied(5);
        });
        assert_eq!(outer.copied_bytes, 7);
        Ok(())
    }
}
