//! One completed callback's writes to the existing auxiliary targets.
//! No task owns these textures: 859 may replace either slot between callbacks.
//! Keep pending pixels local until both scene ranges have completed, without
//! recreating a pool that an independent retained capture has already released.
use super::check_work;
use anyhow::{Context, Result, bail};
use cs2_renderer::{Canvas, RgbaFrame};
use std::sync::{Arc, OnceLock};

/// A completed render target stays on its device until an actual CPU consumer
/// asks for pixels. Clones share both the immutable canvas and one readback.
#[derive(Clone)]
pub(crate) struct RenderSurface(Arc<SurfaceStorage>);

struct SurfaceStorage {
    canvas: Option<Canvas>,
    frame: OnceLock<RgbaFrame>,
    size: [u32; 2],
}

impl RenderSurface {
    pub(crate) fn from_canvas(mut canvas: Canvas) -> Self {
        let size = [canvas.width(), canvas.height()];
        let canvas = canvas.share_snapshot();
        Self(Arc::new(SurfaceStorage { canvas: Some(canvas), frame: OnceLock::new(), size }))
    }

    pub(crate) fn try_canvas(&self) -> Result<Option<&Canvas>> {
        let Some(canvas) = self.0.canvas.as_ref() else { return Ok(None); };
        Ok(Some(crate::scene_render_jobs::resolve_feedback_canvas(canvas)?.unwrap_or(canvas)))
    }
    pub(crate) fn width(&self) -> u32 { self.0.size[0] }
    pub(crate) fn height(&self) -> u32 { self.0.size[1] }
    pub(crate) fn dimensions(&self) -> (u32, u32) { (self.width(), self.height()) }

    #[cfg(test)]
    pub(super) fn pixels(&self) -> &[u8] { self.try_frame().unwrap().pixels() }

    pub(crate) fn try_frame(&self) -> Result<&RgbaFrame> {
        if self.0.frame.get().is_none() {
            let frame = self.try_canvas()?.context("render surface has no pixels")?
                .clone().try_into_frame()?;
            let _ = self.0.frame.set(frame);
        }
        Ok(self.0.frame.get().unwrap())
    }
}

impl From<RgbaFrame> for RenderSurface {
    fn from(frame: RgbaFrame) -> Self {
        let size = [frame.width(), frame.height()];
        Self(Arc::new(SurfaceStorage { canvas: None, frame: OnceLock::from(frame), size }))
    }
}

impl From<Canvas> for RenderSurface {
    fn from(canvas: Canvas) -> Self { Self::from_canvas(canvas) }
}

pub(super) struct SurfacePass<'a> {
    sources: [Option<&'a RenderSurface>; 2],
    writes: [Option<RenderSurface>; 2],
    count: u32,
    pub(super) canvas: Option<Canvas>,
}

impl<'a> SurfacePass<'a> {
    pub(super) fn new(sources: [Option<&'a RenderSurface>; 2], count: u32) -> Self {
        Self {
            sources,
            writes: [None, None],
            count,
            canvas: None,
        }
    }

    pub(super) fn source(&self, slot: u32, size: [u32; 2]) -> Result<&RenderSurface> {
        if slot >= self.count {
            bail!("render callback auxiliary target has been released");
        }
        let frame = self.writes.get(slot as usize).and_then(Option::as_ref)
            .or_else(|| self.sources.get(slot as usize).copied().flatten())
            .context("render callback auxiliary pixels are absent")?;
        if [frame.width(), frame.height()] != size {
            bail!("render callback auxiliary target changed size without registration");
        }
        Ok(frame)
    }

    pub(super) fn replace(&mut self, slot: u32, frame: RenderSurface) -> Result<()> {
        let size = [frame.width(), frame.height()];
        check_work(size)?;
        self.source(slot, size)?;
        self.writes[slot as usize] = Some(frame);
        Ok(())
    }

    pub(super) fn finish(self) -> ([Option<RenderSurface>; 2], Option<Canvas>) {
        (self.writes, self.canvas)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct Readback(Arc<AtomicUsize>);
    impl cs2_renderer::CanvasReadback for Readback {
        fn read_rgba(&self, output: &mut [u8]) -> bool {
            self.0.fetch_add(1, Ordering::Relaxed);
            output.copy_from_slice(&[11, 22, 33, 255]);
            true
        }
        fn as_any(&self) -> &dyn std::any::Any { self }
    }

    #[test]
    fn feedback_leases_materialize_only_at_a_cpu_consumer_and_share_readback() -> Result<()> {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut canvas = Canvas::new(1, 1)?;
        canvas.set_deferred_device_pixels(Arc::new(Readback(reads.clone())));
        let surface = RenderSurface::from_canvas(canvas);
        let captured = surface.clone();
        let sources = [Some(&surface), None];
        let mut pass = SurfacePass::new(sources, 1);
        pass.replace(0, captured.clone())?;
        assert_eq!(pass.source(0, [1, 1])?.dimensions(), (1, 1));
        let ([Some(completed), _], _) = pass.finish() else { panic!("missing completed target"); };
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        assert_eq!(completed.try_frame()?.pixels(), &[11, 22, 33, 255]);
        let canvas = completed.try_canvas()?.context("feedback canvas is absent")?;
        assert!(std::ptr::eq(completed.try_frame()?.pixels(), canvas.try_pixels()?));
        assert_eq!(captured.try_frame()?.pixels(), &[11, 22, 33, 255]);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        Ok(())
    }
}
