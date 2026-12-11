//! Destination handling shared by the ordered particle, model and effect shaders.
use std::sync::{Arc, atomic::Ordering};

use anyhow::{Result, bail};
use cs2_renderer::Canvas;

use super::{Raster, device_frame, profiled_command_encoder, submit_gpu_commands};

impl Raster {
    pub(super) fn begin_compute_scene(
        &mut self, canvas: &Canvas, bytes: u64,
    ) -> Result<wgpu::CommandEncoder> {
        let previous = device_frame(canvas);
        if previous.is_some_and(|frame| !Arc::ptr_eq(&frame.failed, &self.failed))
            || !self.native.commands.flush() || self.failed.load(Ordering::Relaxed)
        {
            bail!("compute scene destination device is unavailable");
        }
        let previous_packed = previous.and_then(|frame| frame.packed.peek());
        let exclusive = canvas.exclusive_deferred_pixels().is_some()
            && Arc::strong_count(&self.target) == 3
            && previous_packed.as_ref().is_some_and(|packed| Arc::ptr_eq(packed, &self.target));
        self.full_target = None;
        let mut encoder = profiled_command_encoder(&self.device, &Default::default());
        if !exclusive {
            self.ensure_target_size(bytes);
            if let Some(source) = previous_packed {
                encoder.copy_buffer_to_buffer(&source, 0, &self.target, 0, bytes);
            } else if let Some(native) = previous.and_then(|frame| frame.native.as_ref()) {
                native.encode_packed(&self.device, &mut encoder, &self.target);
            } else {
                self.queue.write_buffer(&self.target, 0, canvas.try_pixels()?);
            }
        }
        Ok(encoder)
    }

    pub(super) fn commit_compute_scene(
        &mut self, canvas: &mut Canvas, size: [u32; 2], encoder: wgpu::CommandEncoder,
    ) {
        submit_gpu_commands(&self.queue, Some(encoder.finish()));
        self.native_frame = None;
        canvas.set_deferred_device_pixels(self.publish_device_frame(size, true));
    }
}
