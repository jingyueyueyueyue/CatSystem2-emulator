//! Type61's ordered f32 sprite/depth/blend equations on the raster device.
//! Geometry preparation never visits destination pixels. Only an eight-byte
//! diagnostic counter crosses back, asynchronously, after the scene submits.

use super::{RASTER, Raster, RasterRect, TARGET, UPLOAD, buffer, device_frame};
use anyhow::{Context, Result, bail};
use cs2_renderer::Canvas;
use cs2_runtime::effekseer::{Quad, Resource};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak, atomic::{AtomicU8, AtomicU64, Ordering}};

#[derive(Clone)]
pub(crate) struct PixelReceipt {
    state: Arc<ReceiptState>,
    device: wgpu::Device,
}
struct ReceiptState { status: AtomicU8, value: AtomicU64 }
impl PixelReceipt {
    /// Polling drives callbacks but never waits for a submission or fence.
    pub(crate) fn ready(&self) -> Option<u64> {
        if self.state.status.load(Ordering::Acquire) == 0 {
            let _ = self.device.poll(wgpu::PollType::Poll);
        }
        match self.state.status.load(Ordering::Acquire) {
            1 => Some(self.state.value.load(Ordering::Relaxed)),
            2 => Some(0), // A lost-device diagnostic never blocks game state.
            _ => None,
        }
    }
}

struct CachedTexture {
    owner: Weak<Resource>, index: usize, bytes: usize,
    _texture: wgpu::Texture, view: wgpu::TextureView,
}
pub(super) struct EffekseerRaster {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    parameters: wgpu::Buffer,
    triangles: wgpu::Buffer,
    tiles: wgpu::Buffer,
    depth: wgpu::Buffer,
    uploads: wgpu::util::StagingBelt,
    readbacks: Arc<Mutex<Vec<wgpu::Buffer>>>,
    textures: VecDeque<CachedTexture>,
    texture_bytes: usize,
}
impl EffekseerRaster {
    #[cfg(target_os = "android")]
    pub(super) fn trim(&mut self) {
        self.textures.clear();
        self.texture_bytes = 0;
        self.readbacks.lock().unwrap_or_else(|error| error.into_inner()).clear();
    }

    fn new(device: &wgpu::Device) -> Result<Self> {
        let validation = super::lock_validation_scope();
        device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("CS2 Type61 ordered sprites"),
            source: wgpu::ShaderSource::Wgsl(include_str!("gpu_effekseer.wgsl").into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("CS2 Type61 ordered sprites"), layout: None, module: &shader,
            entry_point: Some("effekseer"), compilation_options: Default::default(), cache: None,
        });
        if let Some(error) = pollster::block_on(device.pop_error_scope()) {
            bail!("compile Effekseer shader: {error}");
        }
        drop(validation);
        let layout = pipeline.get_bind_group_layout(0);
        Ok(Self { pipeline, layout,
            parameters: buffer(device, 48, wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST),
            triangles: buffer(device, 176, UPLOAD), tiles: buffer(device, 8, UPLOAD),
            depth: buffer(device, 12, TARGET), uploads: wgpu::util::StagingBelt::new(1024 * 1024),
            readbacks: Arc::default(), textures: VecDeque::new(), texture_bytes: 0,
        })
    }

    fn source(&mut self, device: &wgpu::Device, queue: &wgpu::Queue,
        owner: &Arc<Resource>, index: usize) -> wgpu::TextureView {
        if let Some(at) = self.textures.iter().position(|entry|
            entry.index == index && entry.owner.upgrade().is_some_and(|cached| Arc::ptr_eq(&cached, owner)))
        {
            let entry = self.textures.remove(at).unwrap();
            let view = entry.view.clone();
            self.textures.push_back(entry);
            return view;
        }
        let source = &owner.textures[index];
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("CS2 Type61 immutable texture"),
            size: wgpu::Extent3d { width: source.width, height: source.height, depth_or_array_layers: 1 },
            mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(texture.as_image_copy(), &source.rgba, wgpu::TexelCopyBufferLayout {
            offset: 0, bytes_per_row: Some(source.width * 4), rows_per_image: Some(source.height),
        }, texture.size());
        let view = texture.create_view(&Default::default());
        let bytes = source.rgba.len();
        // Dedicated effects cannot retain the whole runtime resource bank.
        // Keep only source images fitting the same bounded raster cache budget.
        if bytes <= super::SOURCE_CACHE_BYTES {
            while self.texture_bytes + bytes > super::SOURCE_CACHE_BYTES
                || self.textures.len() >= super::SOURCE_CACHE_ENTRIES
            {
                if let Some(old) = self.textures.pop_front() { self.texture_bytes -= old.bytes; }
                else { break; }
            }
            self.texture_bytes += bytes;
            self.textures.push_back(CachedTexture { owner: Arc::downgrade(owner), index,
                bytes, _texture: texture, view: view.clone() });
        }
        view
    }
}

struct PreparedGroup {
    source: Option<(Arc<Resource>, usize)>, region: RasterRect,
    triangles: Vec<u8>, tiles: Vec<u8>, indices: Vec<u8>,
}
fn words(bytes: &mut Vec<u8>, values: impl IntoIterator<Item = u32>) {
    bytes.extend(values.into_iter().flat_map(u32::to_le_bytes));
}
fn same_source(group: &PreparedGroup, quad: &Quad) -> bool {
    match &group.source {
        Some((resource, index)) => quad.texture >= 0 && *index == quad.texture as usize
            && Arc::ptr_eq(resource, &quad.resource),
        None => quad.texture < 0,
    }
}
fn triangle_bounds(vertices: &[cs2_runtime::effekseer::Vertex; 3], size: [u32; 2]) -> Option<RasterRect> {
    let lower: [u32; 2] = std::array::from_fn(|axis| vertices.iter()
        .map(|v| v.position[axis]).fold(f32::INFINITY, f32::min)
        .ceil().max(0.).min(size[axis] as f32) as u32);
    let upper: [u32; 2] = std::array::from_fn(|axis| (vertices.iter()
        .map(|v| v.position[axis]).fold(f32::NEG_INFINITY, f32::max)
        .floor().max(0.).min(size[axis].saturating_sub(1) as f32) as u32).saturating_add(1));
    (0..2).all(|axis| lower[axis] < upper[axis]).then(|| RasterRect {
        origin: lower, size: std::array::from_fn(|axis| upper[axis] - lower[axis]),
    })
}
fn prepare(size: [u32; 2], quads: &[Quad]) -> Result<Vec<PreparedGroup>> {
    if size.contains(&0) { return Ok(Vec::new()); }
    if quads.len() > 65_536 { bail!("effekseer_quad_limit"); }
    let mut groups = Vec::<PreparedGroup>::new();
    let mut bounds = Vec::<Vec<RasterRect>>::new();
    for quad in quads {
        if !(0..=4).contains(&quad.blend) { bail!("unknown Effekseer blend state"); }
        if quad.vertices.iter().any(|v| !v.position.iter().chain(&v.uv).all(|value| value.is_finite())) {
            bail!("nonfinite projected sprite");
        }
        let texture = if quad.texture < 0 { None } else { Some(quad.resource.textures
            .get(quad.texture as usize).context("missing sprite texture")?) };
        // Rust saturates float-to-i32 conversions. Keep exceptionally large
        // address arithmetic on that reference path, where ix+1 is defined by
        // the existing checked/debug behavior. Ordinary UVs have no guard.
        if texture.is_some_and(|texture| quad.vertices.iter().any(|vertex|
            (0..2).any(|axis| (vertex.uv[axis] * [texture.width, texture.height][axis] as f32).abs() > 1e9))) {
            bail!("effekseer_texture_address_range");
        }
        if groups.last().is_none_or(|group| !same_source(group, quad)) {
            groups.push(PreparedGroup { source: (quad.texture >= 0).then(||
                (quad.resource.clone(), quad.texture as usize)), region: RasterRect { origin: [0; 2], size: [0; 2] },
                triangles: Vec::new(), tiles: Vec::new(), indices: Vec::new() });
            bounds.push(Vec::new());
        }
        let group = groups.last_mut().unwrap();
        let group_bounds = bounds.last_mut().unwrap();
        for indices in [[0, 1, 2], [2, 1, 3]] {
            let mut vertices = indices.map(|index| quad.vertices[index]);
            let edge = |a: [f32; 3], b: [f32; 3], c: [f32; 3]|
                (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
            let area = edge(vertices[0].position, vertices[1].position, vertices[2].position);
            if area == 0. { continue; }
            if !area.is_finite() { bail!("effekseer_projected_area_overflow"); }
            if area < 0. { vertices.swap(1, 2); }
            let Some(rect) = triangle_bounds(&vertices, size) else { continue; };
            group.region = if group_bounds.is_empty() { rect } else { group.region.union(rect) };
            group_bounds.push(rect);
            for vertex in vertices {
                words(&mut group.triangles, [vertex.position[0], vertex.position[1], vertex.position[2], 0.,
                    vertex.uv[0], vertex.uv[1], 0., 0., vertex.color[0] as f32, vertex.color[1] as f32,
                    vertex.color[2] as f32, vertex.color[3] as f32].map(f32::to_bits));
            }
            words(&mut group.triangles, [rect.origin[0], rect.origin[1], rect.size[0], rect.size[1],
                quad.blend as u32, quad.filter as u32, quad.wrap as u32,
                u32::from(quad.ztest) | u32::from(quad.zwrite) << 1]);
        }
    }
    let mut total_indices = 0usize;
    for (group, bounds) in groups.iter_mut().zip(bounds) {
        if bounds.is_empty() { continue; }
        let columns = group.region.size[0].div_ceil(8);
        let rows = group.region.size[1].div_ceil(8);
        let tile_count = u64::from(columns) * u64::from(rows);
        if tile_count > 1_048_576 { bail!("effekseer_tile_limit"); }
        let mut counts = vec![0u32; tile_count as usize];
        let ranges: Vec<_> = bounds.iter().map(|rect| {
            let start: [u32; 2] = std::array::from_fn(|axis| (rect.origin[axis] - group.region.origin[axis]) / 8);
            let end: [u32; 2] = std::array::from_fn(|axis|
                (rect.origin[axis] + rect.size[axis] - group.region.origin[axis]).div_ceil(8));
            (start, end)
        }).collect();
        let mut total = 0usize;
        for &(start, end) in &ranges {
            total += ((end[0] - start[0]) * (end[1] - start[1])) as usize;
            if total_indices + total > 4 * 1024 * 1024 { bail!("effekseer_tile_index_limit"); }
            for y in start[1]..end[1] { for x in start[0]..end[0] { counts[(y * columns + x) as usize] += 1; } }
        }
        let mut offsets = Vec::with_capacity(counts.len());
        let mut cursor = 0u32;
        for count in counts {
            offsets.push(cursor); words(&mut group.tiles, [cursor, count]); cursor += count;
        }
        let mut indices = vec![0u32; total];
        for (index, &(start, end)) in ranges.iter().enumerate() {
            for y in start[1]..end[1] { for x in start[0]..end[0] {
                let offset = &mut offsets[(y * columns + x) as usize];
                indices[*offset as usize] = index as u32; *offset += 1;
            } }
        }
        words(&mut group.indices, indices);
        total_indices += total;
    }
    groups.retain(|group| !group.triangles.is_empty());
    Ok(groups)
}

pub(crate) fn draw(canvas: &mut Canvas, quads: &[Quad]) -> Option<PixelReceipt> {
    RASTER.with_borrow_mut(|slot| {
        let raster = slot.as_mut()?;
        match raster.draw_effekseer(canvas, quads) {
            Ok(receipt) => Some(receipt),
            Err(error) => { super::scene_cpu_fallback(&format!("effekseer: {error:#}")); None }
        }
    })
}

impl Raster {
    fn draw_effekseer(&mut self, canvas: &mut Canvas, quads: &[Quad]) -> Result<PixelReceipt> {
        if self.failed.load(Ordering::Relaxed) || !self.direct_output_enabled() { bail!("raster_unavailable"); }
        let size = [canvas.width(), canvas.height()];
        let bytes = u64::from(size[0]) * u64::from(size[1]) * 4;
        let groups = prepare(size, quads)?;
        let limits = self.device.limits();
        let storage_limit = u64::from(limits.max_storage_buffer_binding_size).min(limits.max_buffer_size);
        if bytes + 8 > storage_limit || bytes == 0 || bytes / 4 > 16 * 1024 * 1024
            || groups.iter().any(|group| [group.triangles.len(), group.tiles.len() + group.indices.len()]
                .iter().any(|&size| size as u64 > storage_limit)
                || group.region.size.iter().any(|&axis| axis.div_ceil(8) > limits.max_compute_workgroups_per_dimension)
                || group.source.as_ref().is_some_and(|(resource, index)| {
                    let texture = &resource.textures[*index];
                    texture.width > limits.max_texture_dimension_2d || texture.height > limits.max_texture_dimension_2d
                })) { bail!("effekseer_device_limits"); }
        let previous = device_frame(canvas);
        if previous.is_some_and(|frame| !Arc::ptr_eq(&frame.failed, &self.failed)) { bail!("foreign_device_generation"); }
        if self.effekseer.is_none() {
            self.effekseer = Some(EffekseerRaster::new(&self.device)?);
        }
        self.native.commands.flush();
        let previous = previous.map(super::DeviceFrame::packed_buffer).transpose()?;
        self.ensure_target_size(bytes);
        self.full_target = None;
        let mut encoder = super::profiled_command_encoder(&self.device, &Default::default());
        if let Some(previous) = previous { encoder.copy_buffer_to_buffer(&previous, 0, &self.target, 0, bytes); }
        else { self.queue.write_buffer(&self.target, 0, canvas.try_pixels()?); }
        let effect = self.effekseer.as_mut().unwrap();
        if effect.depth.size() < bytes + 8 { effect.depth = buffer(&self.device, bytes + 8, TARGET); }
        encoder.clear_buffer(&effect.depth, 0, Some(bytes + 8));
        for mut group in groups {
            let (source, source_size) = if let Some((resource, index)) = &group.source {
                let texture = &resource.textures[*index];
                (effect.source(&self.device, &self.queue, resource, *index), [texture.width, texture.height])
            } else { (self.empty_source.clone(), [0; 2]) };
            let index_offset = group.tiles.len() as u32 / 4;
            group.tiles.extend_from_slice(&group.indices);
            for (slot, content) in [(&mut effect.triangles, &group.triangles),
                (&mut effect.tiles, &group.tiles)]
            {
                if slot.size() < content.len() as u64 { *slot = buffer(&self.device, content.len() as u64, UPLOAD); }
                upload(&mut effect.uploads, &self.device, &mut encoder, slot, content);
            }
            let mut parameters = Vec::with_capacity(48);
            words(&mut parameters, [group.region.origin[0], group.region.origin[1], group.region.size[0], group.region.size[1],
                size[0], group.region.size[0].div_ceil(8), index_offset, (bytes / 4) as u32,
                source_size[0], source_size[1], 0, 0]);
            upload(&mut effect.uploads, &self.device, &mut encoder, &effect.parameters, &parameters);
            let bindings = super::profiled_bind_group(&self.device, &wgpu::BindGroupDescriptor {
                label: Some("CS2 Type61 ordered sprite inputs"), layout: &effect.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: self.target.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&source) },
                    wgpu::BindGroupEntry { binding: 2, resource: effect.triangles.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 3, resource: effect.parameters.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 4, resource: effect.tiles.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 6, resource: effect.depth.as_entire_binding() },
                ],
            });
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&effect.pipeline); pass.set_bind_group(0, &bindings, &[]);
            pass.dispatch_workgroups(group.region.size[0].div_ceil(8), group.region.size[1].div_ceil(8), 1);
        }
        let readback = effect.readbacks.lock().unwrap_or_else(|error| error.into_inner()).pop()
            .unwrap_or_else(|| buffer(&self.device, 8, super::DOWNLOAD));
        encoder.copy_buffer_to_buffer(&effect.depth, bytes, &readback, 0, 8);
        effect.uploads.finish();
        super::submit_gpu_commands(&self.queue, Some(encoder.finish()));
        effect.uploads.recall();
        let _ = self.device.poll(wgpu::PollType::Poll);
        self.native_frame = None;
        canvas.set_deferred_device_pixels(self.publish_device_frame(size, true));
        let state = Arc::new(ReceiptState { status: AtomicU8::new(0), value: AtomicU64::new(0) });
        let output = state.clone();
        let mapped = readback.clone();
        let pool = self.effekseer.as_ref().unwrap().readbacks.clone();
        readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            if result.is_ok() {
                let bytes = mapped.slice(..).get_mapped_range();
                let value = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                drop(bytes); mapped.unmap();
                output.value.store(value, Ordering::Relaxed);
                output.status.store(1, Ordering::Release);
                let mut pool = pool.lock().unwrap_or_else(|error| error.into_inner());
                if pool.len() < 8 { pool.push(mapped); }
            } else {
                output.status.store(2, Ordering::Release);
                super::report("effekseer_counter status=device_unavailable");
            }
        });
        Ok(PixelReceipt { state, device: self.device.clone() })
    }
}
fn upload(belt: &mut wgpu::util::StagingBelt, device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder, target: &wgpu::Buffer, bytes: &[u8]) {
    crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::BeltBytes, bytes.len() as u64);
    belt.write_buffer(encoder, target, 0, std::num::NonZeroU64::new(bytes.len() as u64).unwrap(), device)
        .copy_from_slice(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource() -> Arc<Resource> {
        let mut bytes = b"SKFE".to_vec();
        bytes.extend([0i32, 0, -1, 0].into_iter().flat_map(i32::to_le_bytes));
        let mut effect = cs2_runtime::effekseer::Effect::parse(&bytes).unwrap();
        effect.textures.push("sprite".into());
        Arc::new(Resource::new(effect, vec![cs2_runtime::effekseer::Texture::new(1, 1, vec![11, 22, 33, 44]).unwrap()]).unwrap())
    }
    fn quad(resource: Arc<Resource>, origin: [f32; 2], texture: i32) -> Quad {
        let vertex = |x, y| cs2_runtime::effekseer::Vertex { position: [x, y, 0.25],
            uv: [x / 8., y / 8.], color: [51, 102, 153, 204] };
        Quad { resource, texture, blend: 3, filter: 1, wrap: 0, ztest: true, zwrite: false,
            vertices: [vertex(origin[0], origin[1]), vertex(origin[0] + 8., origin[1]),
                vertex(origin[0], origin[1] + 8.), vertex(origin[0] + 8., origin[1] + 8.)] }
    }

    #[test]
    fn tile_plan_keeps_resource_switches_and_original_strip_order() -> Result<()> {
        let first = resource();
        let second = resource();
        let quads = [quad(first.clone(), [1., 2.], 0), quad(first.clone(), [3., 4.], 0),
            quad(second, [1., 2.], 0), quad(first.clone(), [1., 2.], -1), quad(first, [1., 2.], 0)];
        let groups = prepare([16, 16], &quads)?;
        assert_eq!(groups.len(), 4, "resource and untextured switches retain submission order");
        assert_eq!(groups[0].triangles.len(), 4 * 176);
        let read = |bytes: &[u8], word: usize| u32::from_le_bytes(bytes[word * 4..word * 4 + 4].try_into().unwrap());
        let first_triangle = &groups[0].triangles[..176];
        let second_triangle = &groups[0].triangles[176..352];
        assert_eq!(f32::from_bits(read(first_triangle, 0)), 1.);
        assert_eq!(f32::from_bits(read(first_triangle, 12)), 9.);
        assert_eq!(f32::from_bits(read(second_triangle, 0)), 1.);
        assert_eq!(f32::from_bits(read(second_triangle, 1)), 10.);
        assert_eq!(read(first_triangle, 40), 3);
        assert_eq!(read(first_triangle, 43), 1, "Z test without write remains distinct");
        for group in groups {
            let indices: Vec<_> = group.indices.chunks_exact(4).map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap())).collect();
            for tile in group.tiles.chunks_exact(8) {
                let offset = u32::from_le_bytes(tile[..4].try_into().unwrap()) as usize;
                let count = u32::from_le_bytes(tile[4..].try_into().unwrap()) as usize;
                assert!(indices[offset..offset + count].windows(2).all(|pair| pair[0] < pair[1]),
                    "every pixel traverses the same triangle order as the CPU receiver");
            }
        }
        Ok(())
    }

    #[test]
    fn clipping_and_validation_do_not_allocate_a_destination_pixel_grid() -> Result<()> {
        let source = resource();
        assert!(prepare([16, 16], &[quad(source.clone(), [32., 32.], 0)])?.is_empty());
        let mut invalid = quad(source.clone(), [1., 1.], 0);
        invalid.texture = 7;
        assert!(prepare([16, 16], &[invalid]).is_err());
        let mut invalid = quad(source, [1., 1.], 0);
        invalid.vertices[1].position[0] = f32::NAN;
        assert!(prepare([16, 16], &[invalid]).is_err());
        Ok(())
    }

    #[test]
    fn ordered_sprite_shader_has_a_portable_valid_layout() -> anyhow::Result<()> {
        let module = naga::front::wgsl::parse_str(include_str!("gpu_effekseer.wgsl"))?;
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty())
            .validate(&module)?;
        Ok(())
    }
}
