//! Buffer pooling and synchronization for GPU pixels requested by CPU consumers.
use std::sync::{atomic::{AtomicBool, Ordering}, mpsc};
use std::time::Duration;

use super::{DOWNLOAD, buffer, profiled_command_encoder, report, submit_gpu_commands};
use crate::perf_detail::{ReadbackKind, ReadbackTimer};

impl super::DeviceFrame {
    pub(super) fn read_canvas(&self, output: &mut [u8]) -> bool {
        // A native RGBA8 surface already has the CPU byte order. Only rows
        // with no transfer padding can go straight into the mapped buffer.
        let stride = self.size[0] * 4;
        if let Some(native) = &self.native
            && stride.is_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            && self.packed.peek().is_none()
        {
            if !self.native_commands.flush() { return false; }
            self.readback_buffers.download(&self.device, &self.queue, &self.failed,
                ReadbackKind::Device, output, |encoder, buffer| {
                    let destination = wgpu::TexelCopyBufferInfo {
                        buffer,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0, bytes_per_row: Some(stride), rows_per_image: None,
                        },
                    };
                    let texture = native.texture();
                    encoder.copy_texture_to_buffer(texture.as_image_copy(), destination, texture.size());
                })
        } else {
            let Ok(packed) = self.packed_buffer() else { return false; };
            self.readback_buffers.read(&self.device, &self.queue, &packed, &self.failed, ReadbackKind::Device, output)
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ReadbackBuffers(std::sync::Mutex<Vec<wgpu::Buffer>>);

impl ReadbackBuffers {
    pub(super) fn read(
        &self, device: &wgpu::Device, queue: &wgpu::Queue, source: &wgpu::Buffer,
        failed: &AtomicBool, kind: ReadbackKind, output: &mut [u8],
    ) -> bool {
        let size = output.len() as u64;
        self.download(device, queue, failed, kind, output, |encoder, readback| {
            encoder.copy_buffer_to_buffer(source, 0, readback, 0, size);
        })
    }

    fn download(
        &self, device: &wgpu::Device, queue: &wgpu::Queue, failed: &AtomicBool,
        kind: ReadbackKind, output: &mut [u8],
        encode: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::Buffer),
    ) -> bool {
        let size = output.len() as u64;
        let readback = self.acquire(device, size);
        let measurement = ReadbackTimer::start(kind, size);
        let mut encoder = profiled_command_encoder(device, &Default::default());
        encode(&mut encoder, &readback);
        let submitted = submit_gpu_commands(queue, Some(encoder.finish()));
        let copied = self.finish(device, readback, submitted, failed, kind, output);
        if copied && let Some(measurement) = measurement { measurement.complete(); }
        copied
    }

    pub(super) fn acquire(&self, device: &wgpu::Device, size: u64) -> wgpu::Buffer {
        let mut spares = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let spare = spares.iter().enumerate().filter(|(_, entry)| entry.size() >= size)
            .min_by_key(|(_, entry)| entry.size()).map(|(index, _)| index);
        let spare = spare.map(|index| spares.swap_remove(index));
        drop(spares);
        spare.unwrap_or_else(|| buffer(device, size, DOWNLOAD))
    }

    pub(super) fn finish(
        &self, device: &wgpu::Device, readback: wgpu::Buffer, submitted: wgpu::SubmissionIndex,
        failed: &AtomicBool, kind: ReadbackKind, output: &mut [u8],
    ) -> bool {
        let slice = readback.slice(..output.len() as u64);
        let (send, receive) = mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |value| { let _ = send.send(value); });
        let ready = device.poll(wgpu::PollType::Wait {
            submission_index: Some(submitted), timeout: Some(Duration::from_millis(250)),
        });
        if ready.is_err() || !matches!(receive.try_recv(), Ok(Ok(()))) || failed.load(Ordering::Relaxed) {
            readback.unmap();
            let label = match kind { ReadbackKind::Device => "canvas", ReadbackKind::Packed => "packed", ReadbackKind::Emote => "emote" };
            report_readback_failure(label, &ready);
            return false;
        }
        output.copy_from_slice(&slice.get_mapped_range());
        readback.unmap();
        let mut spares = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if spares.len() < 3 && readback.size() + spares.iter().map(wgpu::Buffer::size).sum::<u64>() <= 16 * 1024 * 1024 {
            spares.push(readback);
        }
        true
    }
}

pub(super) fn report_readback_failure(kind: &str, poll: &Result<wgpu::PollStatus, wgpu::PollError>) {
    let reason = if matches!(poll, Err(wgpu::PollError::Timeout)) { "readback_timeout" } else { "readback_failed" };
    crate::perf_detail::emote_fallback(reason);
    report(&format!("gpu_readback kind={kind} reason={reason}"));
}

#[cfg(all(test, windows))]
mod tests {
    use super::super::{Canvas, CanvasReadback, DeferredSceneReadback, Draw, PackedSceneScope,
        Raster, RasterJob, RasterOutput, RasterRect, RgbaFrame, device_frame};

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn native_readback_preserves_channels_and_only_packs_unaligned_rows() -> anyhow::Result<()> {
        let _deferred = DeferredSceneReadback::begin();
        let _native = PackedSceneScope::begin(false);
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        for width in [64, 65, 128] {
            let height = 7;
            let rect = RasterRect { origin: [0; 2], size: [width, height] };
            let mut canvas = Canvas::new(width, height)?;
            let pixels = (0..width * height).flat_map(|index| {
                let v = index as u8;
                [v, v.wrapping_add(3), v.rotate_left(2), !v]
            }).collect();
            let frame = RgbaFrame::from_rgba8(width, height, pixels)?;
            let job = RasterJob { rect, source: Some(&frame), atlas: None,
                operation: Draw::Copy { source_origin: [0; 2] } };
            assert!(raster.draw_jobs(&mut canvas, &[rect], &[job], RasterOutput::Canvas, false)?);
            let device = device_frame(&canvas).expect("device-backed copy");
            assert!(device.native.is_some() && device.packed.peek().is_none());
            assert_eq!(canvas.try_pixels()?, frame.pixels());
            assert_eq!(device.packed.peek().is_some(), width == 65);
            // A subsequent GPU consumer can still materialize the packed view.
            device.packed_buffer()?;
            let mut packed = vec![0; frame.pixels().len()];
            assert!(device.read_rgba(&mut packed));
            assert_eq!(packed, frame.pixels());
        }
        Ok(())
    }
}

