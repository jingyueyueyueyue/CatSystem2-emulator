//! Sparse canvas texture pages and their revision-checked upload cache.
use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::mpsc;

use cs2_renderer::{RgbaFrame, SceneAtlas};

use super::{Raster, RasterRect, UPLOAD, buffer, same_source, visit_changed_viewport};

const ATLAS_TILE: u32 = 256;
const ATLAS_PAGE_BYTES: u64 = (ATLAS_TILE * ATLAS_TILE * 4) as u64;
const UPLOAD_CHUNK_BYTES: u64 = 4 * ATLAS_PAGE_BYTES;
const MAX_RETAINED_UPLOAD_BYTES: u64 = 8 * UPLOAD_CHUNK_BYTES;
const ATLAS_MAX_PAGES: u32 = 256;
const FULL_PAGE: RasterRect = RasterRect { origin: [0; 2], size: [ATLAS_TILE; 2] };

pub(super) struct RasterUploads {
    active: Vec<UploadChunk>,
    free: Vec<wgpu::Buffer>,
    retired: mpsc::Receiver<(wgpu::Buffer, bool)>,
    retire: mpsc::Sender<(wgpu::Buffer, bool)>,
    retained_bytes: u64,
    budget: u64,
}

struct UploadChunk {
    buffer: wgpu::Buffer,
    used: u64,
}

impl Default for RasterUploads {
    fn default() -> Self {
        let (retire, retired) = mpsc::channel();
        Self { active: Vec::new(), free: Vec::new(), retired, retire,
            retained_bytes: 0, budget: UPLOAD_CHUNK_BYTES }
    }
}

impl RasterUploads {
    pub(super) fn set_viewport(&mut self, [width, height]: [u32; 2]) {
        let pages = u64::from(width.div_ceil(ATLAS_TILE)) * u64::from(height.div_ceil(ATLAS_TILE));
        let frame_bytes = pages.min(u64::from(ATLAS_MAX_PAGES)) * ATLAS_PAGE_BYTES;
        self.budget = frame_bytes.div_ceil(UPLOAD_CHUNK_BYTES).max(1)
            .min(MAX_RETAINED_UPLOAD_BYTES / UPLOAD_CHUNK_BYTES) * UPLOAD_CHUNK_BYTES;
        self.collect();
        while self.retained_bytes > self.budget {
            let Some(index) = self.free.iter().enumerate().max_by_key(|(_, buffer)| buffer.size())
                .map(|(index, _)| index) else { break; };
            self.retained_bytes -= self.free.swap_remove(index).size();
        }
    }

    fn collect(&mut self) {
        while let Ok((buffer, mapped)) = self.retired.try_recv() {
            if mapped && self.retained_bytes <= self.budget {
                self.free.push(buffer);
            } else {
                self.retained_bytes -= buffer.size();
            }
        }
    }

    pub(super) fn allocate(&mut self, device: &wgpu::Device, bytes: u64) -> (&wgpu::Buffer, u64) {
        let index = self.active.iter().enumerate()
            .filter_map(|(index, chunk)| {
                let used = chunk.used.next_multiple_of(wgpu::MAP_ALIGNMENT);
                let remaining = chunk.buffer.size().saturating_sub(used);
                (bytes <= remaining).then_some((remaining, index))
            })
            .min().map(|(_, index)| index).unwrap_or_else(|| {
                self.collect();
                let buffer = self.free.iter().enumerate()
                    .filter(|(_, buffer)| buffer.size() >= bytes)
                    .min_by_key(|(_, buffer)| buffer.size())
                    .map(|(index, _)| index)
                    .map(|index| {
                        let buffer = self.free.swap_remove(index);
                        self.retained_bytes -= buffer.size();
                        buffer
                    })
                    .unwrap_or_else(|| device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("CS2 packed raster upload"),
                        size: UPLOAD_CHUNK_BYTES.max(bytes),
                        usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                        mapped_at_creation: true,
                    }));
                let index = self.active.len();
                self.active.push(UploadChunk { buffer, used: 0 });
                index
            });
        let chunk = &mut self.active[index];
        let offset = chunk.used.next_multiple_of(wgpu::MAP_ALIGNMENT);
        chunk.used = offset + bytes;
        (&chunk.buffer, offset)
    }

    pub(super) fn write_buffer(&mut self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder,
        destination: &wgpu::Buffer, data: &[u8],
    ) {
        let bytes = data.len() as u64;
        let (upload, offset) = self.allocate(device, bytes);
        upload.slice(offset..offset + bytes).get_mapped_range_mut().copy_from_slice(data);
        encoder.copy_buffer_to_buffer(upload, offset, destination, 0, bytes);
        crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::BeltBytes, bytes);
    }

    pub(super) fn finish(&mut self) {
        for chunk in &self.active {
            chunk.buffer.unmap();
        }
    }

    pub(super) fn discard_unsubmitted(&mut self) {
        self.active.clear();
    }

    pub(super) fn recall(&mut self) {
        if self.active.is_empty() { return; }
        self.collect();
        for UploadChunk { buffer, .. } in self.active.drain(..) {
            // The encoder keeps transient buffers alive through their copies.
            // Only buffers inside the budget get remapped and kept for reuse.
            if self.retained_bytes + buffer.size() > self.budget { continue; }
            self.retained_bytes += buffer.size();
            let retire = self.retire.clone();
            let retired = buffer.clone();
            buffer.slice(..).map_async(wgpu::MapMode::Write, move |result| {
                let _ = retire.send((retired, result.is_ok()));
            });
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn atlas_upload_pool_reuses_and_caps_retained_bytes() -> anyhow::Result<()> {
        let raster = Raster::new()?;
        let mut uploads = RasterUploads::default();
        let size = UPLOAD_CHUNK_BYTES * 2;
        uploads.set_viewport([4096, 4096]);
        assert_eq!(uploads.budget, MAX_RETAINED_UPLOAD_BYTES);
        let mut encoder = raster.device.create_command_encoder(&Default::default());
        let target = super::buffer(&raster.device, size, wgpu::BufferUsages::COPY_DST);
        for _ in 0..5 {
            let (source, offset) = uploads.allocate(&raster.device, size);
            encoder.copy_buffer_to_buffer(source, offset, &target, 0, size);
        }
        uploads.finish();
        let submission = raster.queue.submit([encoder.finish()]);
        uploads.recall();
        raster.device.poll(wgpu::PollType::Wait {
            submission_index: Some(submission), timeout: Some(std::time::Duration::from_secs(5)),
        })?;
        uploads.collect();
        assert_eq!(uploads.free.len(), 4);
        assert_eq!(uploads.retained_bytes, MAX_RETAINED_UPLOAD_BYTES);
        let mapped = uploads.free.clone();
        let (reused, _) = uploads.allocate(&raster.device, size);
        assert!(mapped.contains(reused));
        uploads.set_viewport([256, 256]);
        assert!(uploads.free.is_empty());
        assert_eq!(uploads.retained_bytes, 0);
        Ok(())
    }
}

pub(super) struct AtlasTexture {
    id: u64,
    revision: u64,
    dimensions: [u32; 2],
    viewport: RgbaFrame,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    page_table: wgpu::Buffer,
    pages: BTreeMap<u32, u32>,
}

impl Raster {
    pub(super) fn atlas_limit(&self) -> u32 {
        self.limits.max_texture_array_layers.min(ATLAS_MAX_PAGES)
    }

    pub(super) fn accepts_atlas(&self, frame: &RgbaFrame, overflow: Option<&dyn SceneAtlas>) -> bool {
        if frame.is_empty() { return false; }
        let dimensions = atlas_dimensions(frame, overflow);
        let grid = dimensions.map(|size| size.div_ceil(ATLAS_TILE));
        let count = u64::from(grid[0]) * u64::from(grid[1]);
        count * 4 <= u64::from(self.limits.max_storage_buffer_binding_size)
            && (count <= u64::from(self.atlas_limit()) || {
                let (id, revision) = atlas_version(overflow);
                self.atlas.as_ref().is_some_and(|atlas| atlas.id == id && atlas.revision == revision
                    && atlas.dimensions == dimensions && atlas.viewport.dimensions() == frame.dimensions())
                    || atlas_pages(frame, overflow, grid[0]).len() <= self.atlas_limit() as usize
            })
    }

    pub(super) fn atlas_texture(&mut self, encoder: &mut wgpu::CommandEncoder,
        viewport: &RgbaFrame, overflow: Option<&dyn SceneAtlas>) -> (wgpu::TextureView, wgpu::Buffer) {
        let (id, revision) = atlas_version(overflow);
        let dimensions = atlas_dimensions(viewport, overflow);
        let grid = dimensions.map(|size| size.div_ceil(ATLAS_TILE));
        let limit = self.atlas_limit();
        let mut dirty = BTreeMap::new();
        let previous = self.atlas.as_ref().filter(|atlas| atlas.id == id && atlas.revision <= revision && atlas.dimensions == dimensions
            && atlas.viewport.dimensions() == viewport.dimensions());
        let unchanged = previous.is_some_and(|atlas| same_source(Some(&atlas.viewport), Some(viewport)));
        if let Some(previous) = previous.filter(|atlas| atlas.revision == revision && unchanged) {
            return (previous.view.clone(), previous.page_table.clone());
        }
        if let Some(previous) = previous {
            if !unchanged {
                visit_changed_viewport(&previous.viewport, viewport, &mut |origin, size, _, _| {
                    mark_pages(&mut dirty, grid[0], origin, size);
                });
            }
            if previous.revision != revision {
                visit_overflow(viewport, overflow, Some(previous.revision), |origin, size| {
                    mark_pages(&mut dirty, grid[0], origin, size);
                });
            }
        }
        let reuse = previous.is_some_and(|atlas| {
            let additions = dirty.keys().filter(|index| !atlas.pages.contains_key(index)).count();
            atlas.pages.len() + additions <= atlas.texture.depth_or_array_layers() as usize
        });
        if !reuse {
            if let Some(previous) = &self.atlas {
                self.bindings.retain(|key, _| key.atlas != previous.view);
            }
            dirty = atlas_pages(viewport, overflow, grid[0]);
            let capacity = (dirty.len() as u32).next_power_of_two().min(limit);
            let texture = atlas_array(&self.device, capacity);
            let view = texture.create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2Array), ..Default::default()
            });
            let page_table = buffer(&self.device, u64::from(grid[0]) * u64::from(grid[1]) * 4, UPLOAD);
            self.atlas = Some(AtlasTexture { id, revision, dimensions, viewport: viewport.clone(),
                texture, view, page_table, pages: BTreeMap::new() });
        }
        let atlas = self.atlas.as_mut().unwrap();
        atlas.viewport = viewport.clone();
        atlas.revision = revision;
        let mut table_changed = false;
        for (page, changed) in dirty {
            let next_slot = atlas.pages.len() as u32;
            let (slot, area) = match atlas.pages.entry(page) {
                Entry::Occupied(entry) => (*entry.get(), changed),
                Entry::Vacant(entry) => {
                    table_changed = true;
                    (*entry.insert(next_slot), FULL_PAGE)
                }
            };
            let [left, top] = area.origin;
            let [width, height] = area.size;
            let origin = [(page % grid[0]) * ATLAS_TILE + left, (page / grid[0]) * ATLAS_TILE + top];
            let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let stride = (width * 4).div_ceil(alignment) * alignment;
            let bytes = u64::from(stride) * u64::from(height);
            let (upload, offset) = self.uploads.allocate(&self.device, bytes);
            read_atlas_region(viewport, overflow, origin, width, stride,
                &mut upload.slice(offset..offset + bytes).get_mapped_range_mut());
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TextureUploadBytes, area.pixels() * 4);
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::BeltBytes, bytes);
            encoder.copy_buffer_to_texture(wgpu::TexelCopyBufferInfo {
                buffer: upload, layout: wgpu::TexelCopyBufferLayout {
                    offset, bytes_per_row: Some(stride), rows_per_image: Some(height),
                },
            }, wgpu::TexelCopyTextureInfo {
                origin: wgpu::Origin3d { x: left, y: top, z: slot }, ..atlas.texture.as_image_copy()
            }, wgpu::Extent3d { width, height, depth_or_array_layers: 1 });
        }
        if table_changed {
            let bytes = u64::from(grid[0]) * u64::from(grid[1]) * 4;
            let (upload, offset) = self.uploads.allocate(&self.device, bytes);
            let mut table = upload.slice(offset..offset + bytes).get_mapped_range_mut();
            table.fill(0);
            for (&page, &slot) in &atlas.pages {
                let offset = page as usize * 4;
                table[offset..offset + 4].copy_from_slice(&(slot + 1).to_le_bytes());
            }
            drop(table);
            encoder.copy_buffer_to_buffer(upload, offset, &atlas.page_table, 0, bytes);
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::BeltBytes, bytes);
        }
        (atlas.view.clone(), atlas.page_table.clone())
    }

    pub(super) fn discard_atlas(&mut self) {
        if let Some(atlas) = self.atlas.take() {
            self.bindings.retain(|key, _| key.atlas != atlas.view);
        }
    }
}

pub(super) fn atlas_dimensions(frame: &RgbaFrame, overflow: Option<&dyn SceneAtlas>) -> [u32; 2] {
    let [width, height] = overflow.map_or([0; 2], SceneAtlas::dimensions);
    [width.max(frame.width()), height.max(frame.height())]
}

pub(super) fn atlas_version(overflow: Option<&dyn SceneAtlas>) -> (u64, u64) {
    overflow.map_or((0, 0), SceneAtlas::version)
}

pub(super) fn atlas_array(device: &wgpu::Device, pages: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("CS2 canvas pages"),
        size: wgpu::Extent3d { width: ATLAS_TILE, height: ATLAS_TILE, depth_or_array_layers: pages },
        mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Uint,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn mark_pages(pages: &mut BTreeMap<u32, RasterRect>, columns: u32, [x, y]: [u32; 2], [w, h]: [u32; 2]) {
    if w == 0 || h == 0 { return; }
    for row in y / ATLAS_TILE..=(y + h - 1) / ATLAS_TILE {
        for col in x / ATLAS_TILE..=(x + w - 1) / ATLAS_TILE {
            let left = col * ATLAS_TILE;
            let top = row * ATLAS_TILE;
            let overlap = RasterRect {
                origin: [x.saturating_sub(left), y.saturating_sub(top)],
                size: [(x + w).min(left + ATLAS_TILE) - x.max(left), (y + h).min(top + ATLAS_TILE) - y.max(top)],
            };
            pages.entry(row * columns + col)
                .and_modify(|existing| *existing = existing.union(overlap))
                .or_insert(overlap);
        }
    }
}

fn atlas_pages(frame: &RgbaFrame, overflow: Option<&dyn SceneAtlas>, columns: u32) -> BTreeMap<u32, RasterRect> {
    let mut pages = BTreeMap::new();
    mark_pages(&mut pages, columns, [0; 2], [frame.width(), frame.height()]);
    visit_overflow(frame, overflow, None, |origin, size| mark_pages(&mut pages, columns, origin, size));
    pages
}

fn visit_overflow(frame: &RgbaFrame, overflow: Option<&dyn SceneAtlas>, after: Option<u64>,
    mut visit: impl FnMut([u32; 2], [u32; 2])) {
    if let Some(overflow) = overflow {
        overflow.visit_tiles(after, &mut |[x, y], [w, h]| {
            let viewport_width = frame.width().saturating_sub(x).min(w);
            let viewport_height = frame.height().saturating_sub(y).min(h);
            visit([x + viewport_width, y], [w - viewport_width, h]);
            visit([x, y + viewport_height], [viewport_width, h - viewport_height]);
        });
    }
}

fn read_atlas_region(frame: &RgbaFrame, overflow: Option<&dyn SceneAtlas>, [x, y]: [u32; 2],
    width: u32, stride: u32, pixels: &mut [u8]) {
    let viewport_stride = frame.width() as usize * 4;
    for (dy, row) in pixels.chunks_exact_mut(stride as usize).enumerate() {
        let y = y + dy as u32;
        let visible = if y < frame.height() { frame.width().saturating_sub(x).min(width) } else { 0 };
        let row = &mut row[..(width * 4) as usize];
        if visible != 0 {
            let at = y as usize * viewport_stride + x as usize * 4;
            row[..(visible * 4) as usize].copy_from_slice(&frame.pixels()[at..at + (visible * 4) as usize]);
        }
        if let Some(overflow) = overflow {
            let mut written = visible;
            while written < width {
                let (count, source) = overflow.row_span(x + written, y, width - written);
                let span = &mut row[(written * 4) as usize..((written + count) * 4) as usize];
                if let Some(source) = source {
                    span.copy_from_slice(source);
                } else {
                    span.fill(0);
                }
                written += count;
            }
        } else {
            row[(visible * 4) as usize..].fill(0);
        }
    }
}

