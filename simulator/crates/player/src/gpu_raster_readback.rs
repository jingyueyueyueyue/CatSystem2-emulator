//! Buffer pooling and synchronization for GPU pixels requested by CPU consumers.
use std::sync::{atomic::{AtomicBool, Ordering}, mpsc};
use std::time::Duration;

use super::{DOWNLOAD, buffer, profiled_command_encoder, report, submit_gpu_commands};
use crate::perf_detail::{ReadbackKind, ReadbackTimer};

#[derive(Debug, Default)]
pub(super) struct ReadbackBuffers(std::sync::Mutex<Vec<wgpu::Buffer>>);

impl ReadbackBuffers {
    pub(super) fn read(
        &self, device: &wgpu::Device, queue: &wgpu::Queue, source: &wgpu::Buffer,
        failed: &AtomicBool, kind: ReadbackKind, output: &mut [u8],
    ) -> bool {
        let size = output.len() as u64;
        let readback = self.acquire(device, size);
        let measurement = ReadbackTimer::start(kind, size);
        let mut encoder = profiled_command_encoder(device, &Default::default());
        encoder.copy_buffer_to_buffer(source, 0, &readback, 0, size);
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

