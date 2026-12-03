//! One Windows presentation worker, sharing the scene device when available.
use super::*;
#[cfg(feature = "gpu")]
use crate::window_host::WindowGpu;
#[cfg(not(feature = "gpu"))]
use crate::window_host::blit_rgba_to_window;

pub(super) struct WindowRenderer {
    window: Arc<winit::window::Window>,
    #[cfg(feature = "gpu-raster")]
    shared: Option<gpu_raster::WindowsSurface>,
    #[cfg(feature = "gpu-raster")]
    rejected: Option<(gpu_raster::WindowsPresentationDevice, std::time::Instant)>,
    #[cfg(feature = "gpu")]
    fallback: Option<WindowGpu>,
    #[cfg(not(feature = "gpu"))]
    converted: window_pixels::BgraFrame,
}

impl WindowRenderer {
    pub(super) fn new(window: Arc<winit::window::Window>) -> Self {
        Self { window,
            #[cfg(feature = "gpu-raster")]
            shared: None,
            #[cfg(feature = "gpu-raster")]
            rejected: None,
            #[cfg(feature = "gpu")]
            fallback: None,
            #[cfg(not(feature = "gpu"))]
            converted: Default::default(),
        }
    }

    pub(super) fn draw(&mut self, frame: &HostPresentationFrame) -> Result<bool> {
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 { return Ok(false); }
        #[cfg(feature = "gpu-raster")]
        if let Some(device) = &frame.windows_device() {
            if !self.rejected.as_ref().is_some_and(|(old, retry_at)|
                old.matches(device) && std::time::Instant::now() < *retry_at)
            {
                if !self.shared.as_ref().is_some_and(|surface| surface.matches(device)) {
                    self.shared = None;
                    #[cfg(feature = "gpu")]
                    { self.fallback = None; }
                    match gpu_raster::WindowsSurface::new(self.window.clone().into(), [size.width, size.height], device) {
                        Ok(surface) => { self.shared = Some(surface); self.rejected = None; },
                        Err(error) => {
                            gpu_raster::report(&format!("present=cpu reason={error:#}"));
                            self.rejected = Some((device.clone(), std::time::Instant::now() + std::time::Duration::from_secs(1)));
                        }
                    }
                }
                if let Some(surface) = &mut self.shared {
                    match surface.draw(frame, [size.width, size.height]) {
                        Ok(presented) => return Ok(presented),
                        Err(error) => {
                            gpu_raster::report(&format!("present=cpu reason={error:#}"));
                            self.shared = None;
                            self.rejected = Some((device.clone(), std::time::Instant::now() + std::time::Duration::from_secs(1)));
                        }
                    }
                }
            }
        }
        let Ok(pixels) = frame.try_rgba() else { return Ok(false); };
        #[cfg(feature = "gpu")]
        {
            if self.fallback.is_none() { self.fallback = Some(WindowGpu::new(self.window.clone(), frame.size())?); }
            let gpu = self.fallback.as_mut().unwrap();
            if [size.width, size.height] != [gpu.config.width, gpu.config.height] {
                gpu.resize(size.width, size.height);
            }
            gpu.draw(pixels, frame.content_revision())
        }
        #[cfg(not(feature = "gpu"))]
        blit_rgba_to_window(&self.window, pixels, frame.size(), frame.content_revision(), &mut self.converted)
    }
}
