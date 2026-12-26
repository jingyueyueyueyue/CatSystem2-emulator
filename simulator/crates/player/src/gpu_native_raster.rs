//! Ordered texture RenderPass backend. Integer composition matches the legacy
//! canvas shader; RGBA8Unorm attachments keep filterable device images.

use super::{CachedTexture, Draw, RasterArgs, RasterJob, RasterRect, SourceUpload, MAX_RASTER_RECORD_BYTES};
use cs2_renderer::RgbaFrame;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::sync::atomic::{AtomicBool, Ordering};

const SOURCE_BYTES: usize = 48 * 1024 * 1024;
const SOURCE_ENTRIES: usize = 48;
const TARGET_SLOTS: usize = 12;
const TARGET_BYTES: u64 = 96 * 1024 * 1024;
const SHADER_SOURCE: &str = concat!(
    include_str!("gpu_raster_blend.wgsl"), include_str!("gpu_native_raster.wgsl"),
);

struct Source {
    opaque: bool,
    layer: Arc<SourceLayer>,
}

/// Same-sized sprites share array allocations. D2 layer views preserve the
/// original sampling coordinates and leases protect a prepared draw group.
#[derive(Debug)]
struct SourceLayer {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    layer: u32,
    _lease: Arc<()>,
}

struct SourcePage {
    texture: wgpu::Texture,
    size: [u32; 2],
    slots: Vec<Weak<()>>,
}

fn free_source_layer<'a>(pages: impl Iterator<Item = ([u32; 2], &'a [Weak<()>])>, size: [u32; 2]) -> Option<(usize, usize)> {
    pages.enumerate().find_map(|(page, (dimensions, slots))| (dimensions == size)
        .then(|| slots.iter().position(|slot| slot.strong_count() == 0).map(|slot| (page, slot))).flatten())
}

#[derive(Default)]
struct SourceLayers { pages: Vec<SourcePage> }

impl SourceLayers {
    fn acquire(&mut self, device: &wgpu::Device, size: [u32; 2], budget: usize) -> Arc<SourceLayer> {
        self.pages.retain(|page| page.slots.iter().any(|slot| slot.strong_count() != 0));
        let free = free_source_layer(self.pages.iter().map(|page| (page.size, page.slots.as_slice())), size);
        let (page, slot) = free.unwrap_or_else(|| {
            let bytes = u64::from(size[0]) * u64::from(size[1]) * 4;
            let repeated = self.pages.iter().any(|page| page.size == size);
            let allocated = self.pages.iter().map(|page| u64::from(page.size[0]) * u64::from(page.size[1])
                * 4 * page.slots.len() as u64).sum::<u64>();
            let available = (budget as u64).saturating_sub(allocated);
            let layers = if repeated { (available.min(4 * 1024 * 1024) / bytes.max(1)).clamp(1, 4) as u32 }
                else { 1 };
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::Texture, 1);
            let image = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("CS2 native sprite layer arena"),
                size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: layers },
                mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            self.pages.push(SourcePage { texture: image, size, slots: vec![Weak::new(); layers as usize] });
            (self.pages.len() - 1, 0)
        });
        let page = &mut self.pages[page];
        let view = page.texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2), base_array_layer: slot as u32,
            array_layer_count: Some(1), ..Default::default()
        });
        let token = Arc::new(());
        page.slots[slot] = Arc::downgrade(&token);
        let lease = Arc::new(SourceLayer { texture: page.texture.clone(), view, layer: slot as u32, _lease: token });
        lease
    }
}

#[derive(PartialEq, Eq, Hash)]
struct SpanBindingKey {
    arguments: wgpu::Buffer,
    source: wgpu::TextureView,
    range: ArgumentRange,
}

#[derive(PartialEq, Eq, Hash)]
struct OrderedBindingKey {
    arguments: wgpu::Buffer,
    source: wgpu::TextureView,
    previous: wgpu::TextureView,
    mask: wgpu::TextureView,
    range: ArgumentRange,
    triangles: bool,
}

const NATIVE_ARGS_ALIGNMENT: u64 = 256;
const ACCELERATED_SAMPLING_OFFSET: usize = (4 + 17) * 4;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ArgumentRange {
    offset: u64,
    size: u64,
}

impl ArgumentRange {
    fn binding(self, buffer: &wgpu::Buffer) -> wgpu::BindingResource<'_> {
        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: self.offset,
            size: std::num::NonZeroU64::new(self.size),
        })
    }
}

pub(super) struct NativePlan {
    pub(super) parameters: Vec<u8>,
    ranges: Vec<ArgumentRange>,
}

#[derive(Debug)]
struct NativeTexture {
    size: [u32; 2],
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    srgb: wgpu::TextureView,
}

struct LeasePool<T> { slots: Vec<Arc<T>> }

impl<T> Default for LeasePool<T> {
    fn default() -> Self { Self { slots: Vec::new() } }
}

impl<T> LeasePool<T> {
    fn acquire(&mut self, limit: usize, matches: impl Fn(&T) -> bool, create: impl FnOnce() -> T) -> Arc<T> {
        // A resolution change retires idle old-size attachments even when a
        // reusable current-size attachment can satisfy this acquisition.
        let old_count = self.slots.len();
        self.slots.retain(|old| matches(old) || Arc::strong_count(old) > 1);
        crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TargetEviction,
            (old_count - self.slots.len()) as u64);
        if let Some(slot) = self.slots.iter().find(|slot| matches(slot) && Arc::strong_count(slot) == 1) {
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TargetHit, 1);
            return Arc::clone(slot);
        }
        crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TargetAllocation, 1);
        let slot = Arc::new(create());
        self.slots.retain(|old| matches(old) || Arc::strong_count(old) > 1);
        if self.slots.len() < limit { self.slots.push(Arc::clone(&slot)); }
        slot
    }

    fn clear(&mut self) {
        crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TargetEviction, self.slots.len() as u64);
        self.slots.clear();
    }
}

/// Immutable published texture. A pool slot is reusable only after every
/// DeviceFrame/presenter snapshot releases this lease.
#[derive(Clone, Debug)]
pub(crate) struct NativeFrame {
    texture: Arc<NativeTexture>,
    pack: wgpu::ComputePipeline,
    source_leases: Vec<Arc<SourceLayer>>,
    // Moved to the pending encoder before this frame is published.
    sampled_target: Option<Arc<NativeTexture>>,
}

struct PendingLease {
    _source: Option<Arc<SourceLayer>>,
    _buffer: Option<Arc<wgpu::Buffer>>,
}

struct PendingCommands<E = wgpu::CommandEncoder, L = PendingLease> {
    encoder: Option<E>,
    owner: Option<Arc<super::RasterSessionState>>,
    mesh: Option<Arc<super::emote_raster::MeshSubmission>>,
    source_leases: Vec<L>,
    sampled_targets: Vec<Arc<NativeTexture>>,
    groups: usize,
}

impl<E, L> Default for PendingCommands<E, L> {
    fn default() -> Self { Self { encoder: None, owner: None, mesh: None, source_leases: Vec::new(),
        sampled_targets: Vec::new(), groups: 0 } }
}

impl<E, L> PendingCommands<E, L> {
    fn boundary(&self, owner: &Arc<super::RasterSessionState>) -> bool {
        self.owner.as_ref().is_some_and(|previous| !Arc::ptr_eq(previous, owner)) || self.groups >= 128
            || self.sampled_targets.len() >= 4
            || self.sampled_targets.iter().map(|frame| u64::from(frame.size[0]) * u64::from(frame.size[1]) * 4)
                .sum::<u64>() >= TARGET_BYTES / 2
    }

    fn submit_with(&mut self, submit: impl FnOnce(E)) {
        let Some(encoder) = self.encoder.take() else { return; };
        submit(encoder);
        self.source_leases.clear();
        self.sampled_targets.clear();
        self.owner = None;
        self.groups = 0;
    }
}

/// Ordered uploads and render passes share one encoder until a real consumer
/// or the scene boundary submits it. The belt reuses mapped upload chunks;
/// every copy precedes its own draw even when destination buffers are reused.
pub(super) struct NativeCommands {
    device: wgpu::Device,
    queue: wgpu::Queue,
    failed: Arc<AtomicBool>,
    pending: Mutex<PendingCommands>,
    uploads: Mutex<wgpu::util::StagingBelt>,
}

impl std::fmt::Debug for NativeCommands {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("NativeCommands") }
}

impl NativeCommands {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, failed: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self { device: device.clone(), queue: queue.clone(), failed, pending: Mutex::default(),
            uploads: Mutex::new(wgpu::util::StagingBelt::new(1024 * 1024)) })
    }

    pub(super) fn upload(&self, encoder: &mut wgpu::CommandEncoder, target: &wgpu::Buffer, bytes: &[u8]) {
        if bytes.is_empty() { return; }
        crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::BeltBytes, bytes.len() as u64);
        let mut uploads = self.uploads.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        uploads.write_buffer(encoder, target, 0, std::num::NonZeroU64::new(bytes.len() as u64).unwrap(),
            &self.device).copy_from_slice(bytes);
    }

    fn upload_texture(&self, encoder: &mut wgpu::CommandEncoder, layer: &SourceLayer,
        frame: &RgbaFrame, region: cs2_renderer::Rect) {
        let row_bytes = region.width as usize * 4;
        let stride = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        let bytes = stride * region.height as usize;
        if bytes == 0 { return; }
        crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TextureUploadBytes,
            row_bytes as u64 * u64::from(region.height));
        crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::BeltBytes, bytes as u64);
        let mut uploads = self.uploads.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(allocation) = std::num::NonZeroU64::new(bytes as u64) else { return; };
        let alignment = std::num::NonZeroU64::MIN.saturating_add(wgpu::COPY_BUFFER_ALIGNMENT - 1);
        let slice = uploads.allocate(allocation, alignment, &self.device);
        {
            let mut mapped = slice.get_mapped_range_mut();
            let source_stride = frame.width() as usize * 4;
            let start = region.y as usize * source_stride + region.x as usize * 4;
            if row_bytes == stride && stride == source_stride {
                mapped.copy_from_slice(&frame.pixels()[start..start + bytes]);
            } else {
                for row in 0..region.height as usize {
                    mapped[row * stride..row * stride + row_bytes]
                        .copy_from_slice(&frame.pixels()[start + row * source_stride..start + row * source_stride + row_bytes]);
                }
            }
        }
        encoder.copy_buffer_to_texture(wgpu::TexelCopyBufferInfo {
            buffer: slice.buffer(), layout: wgpu::TexelCopyBufferLayout {
                offset: slice.offset(), bytes_per_row: Some(stride as u32), rows_per_image: Some(region.height),
            },
        }, wgpu::TexelCopyTextureInfo {
            origin: wgpu::Origin3d { x: region.x as u32, y: region.y as u32, z: layer.layer },
            ..layer.texture.as_image_copy()
        }, wgpu::Extent3d { width: region.width, height: region.height, depth_or_array_layers: 1 });
    }

    pub(super) fn record(&self, encode: impl FnOnce(&mut wgpu::CommandEncoder) -> Option<NativeFrame>) -> Option<NativeFrame> {
        self.record_with_buffers(&[], encode)
    }

    pub(super) fn record_with_buffers(&self, buffers: &[Arc<wgpu::Buffer>],
        encode: impl FnOnce(&mut wgpu::CommandEncoder) -> Option<NativeFrame>) -> Option<NativeFrame> {
        self.record_with_mesh(buffers, None, encode)
    }

    pub(super) fn record_with_mesh(&self, buffers: &[Arc<wgpu::Buffer>],
        mesh: Option<&Arc<super::emote_raster::MeshSubmission>>,
        encode: impl FnOnce(&mut wgpu::CommandEncoder) -> Option<NativeFrame>) -> Option<NativeFrame> {
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.failed.load(Ordering::Relaxed) { return None; }
        let owner = super::capture_context().session;
        if (pending.boundary(&owner) || matches!((&pending.mesh, mesh), (Some(old), Some(new)) if !Arc::ptr_eq(old, new)))
            && !self.flush_locked(&mut pending, None)
        {
            return None;
        }
        pending.owner = Some(owner);
        let encoder = pending.encoder.get_or_insert_with(|| crate::gpu_raster::profiled_command_encoder(&self.device, &Default::default()));
        let mut frame = encode(encoder)?;
        // An upload may have retired this device while encoding. Its source
        // revisions and pending commands belong exclusively to that device.
        if self.failed.load(Ordering::Relaxed) { return None; }
        if let Some(mesh) = mesh { pending.mesh = Some(mesh.clone()); }
        if let Some(target) = frame.sampled_target.take() { pending.sampled_targets.push(target); }
        pending.source_leases.extend(std::mem::take(&mut frame.source_leases).into_iter().map(|source|
            PendingLease { _source: Some(source), _buffer: None }));
        pending.source_leases.extend(buffers.iter().map(|buffer|
            PendingLease { _source: None, _buffer: Some(buffer.clone()) }));
        pending.groups += 1;
        crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::NativeGroup, 1);
        Some(frame)
    }

    pub(super) fn flush(&self) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.flush_locked(&mut pending, None)
    }

    #[cfg(target_os = "android")]
    fn trim_uploads(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.flush_locked(&mut pending, None) {
            let mut uploads = self.uploads.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            *uploads = wgpu::util::StagingBelt::new(1024 * 1024);
        }
    }

    #[cfg(target_os = "android")]
    pub(super) fn submit_present(&self, present: wgpu::CommandBuffer) -> bool {
        self.submit_after_pending(present)
    }

    pub(super) fn submit_after_pending(&self, consumer: wgpu::CommandBuffer) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.flush_locked(&mut pending, Some(consumer))
    }

    fn flush_locked(&self, pending: &mut PendingCommands, consumer: Option<wgpu::CommandBuffer>) -> bool {
        if self.failed.load(Ordering::Relaxed) { return false; }
        if pending.encoder.is_none() {
            if let Some(consumer) = consumer { super::submit_gpu_commands(&self.queue, Some(consumer)); }
            return !self.failed.load(Ordering::Relaxed);
        }
        let mesh = pending.mesh.take();
        let mut submitted = true;
        pending.submit_with(|encoder| {
            self.uploads.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).finish();
            let scene = std::iter::once(encoder.finish()).chain(consumer);
            if let Some(mesh) = mesh {
                submitted = mesh.submit_with_scene(&self.queue, scene);
            } else {
                super::submit_gpu_commands(&self.queue, scene);
            }
            self.uploads.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).recall();
            // Return completed mapped chunks to the belt during ordinary
            // device-only scenes too; no frame readback or fence wait occurs.
            let _ = self.device.poll(wgpu::PollType::Poll);
        });
        if !submitted {
            // The drained scene has already published its device frame. Retire
            // this generation before another consumer can read unwritten pixels.
            self.failed.store(true, Ordering::Relaxed);
        }
        !self.failed.load(Ordering::Relaxed)
    }

}

impl Drop for NativeCommands { fn drop(&mut self) { self.flush(); } }

impl NativeFrame {
    pub(crate) fn size(&self) -> [u32; 2] { self.texture.size }
    pub(crate) fn texture(&self) -> &wgpu::Texture { &self.texture.texture }
    pub(crate) fn view(&self) -> &wgpu::TextureView { &self.texture.view }
    pub(crate) fn view_srgb(&self) -> &wgpu::TextureView { &self.texture.srgb }
    /// Record the packed bridge only for a consumer that needs integer storage.
    /// Callers submit this encoder before publishing the cached packed buffer.
    pub(super) fn encode_packed(&self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder,
        packed: &wgpu::Buffer) {
        let size = self.size();
        let binding = crate::gpu_raster::profiled_bind_group(&device, &wgpu::BindGroupDescriptor {
            label: Some("CS2 native packed output"), layout: &self.pack.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(self.view()) },
                wgpu::BindGroupEntry { binding: 6, resource: packed.as_entire_binding() },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&self.pack);
        pass.set_bind_group(0, &binding, &[]);
        pass.dispatch_workgroups(size[0].div_ceil(8), size[1].div_ceil(8), 1);
    }
}

struct DirtyTargets {
    current: usize,
    dirty: RasterRect,
}

impl DirtyTargets {
    fn new(size: [u32; 2]) -> Self {
        Self { current: 0, dirty: RasterRect { origin: [0; 2], size } }
    }

    fn advance(&mut self, draw: RasterRect) -> (usize, usize, RasterRect) {
        // The two textures differ only in the previous draw rectangle. Repair
        // that region before overwriting this draw's destination rectangle.
        let read = self.current;
        self.current = 1 - read;
        let repair = std::mem::replace(&mut self.dirty, draw);
        (read, self.current, repair)
    }

    fn overwrite(&mut self, draw: RasterRect) {
        self.dirty = self.dirty.union(draw);
    }
}

pub(super) struct NativeRaster {
    pub(super) commands: Arc<NativeCommands>,
    seed: wgpu::RenderPipeline,
    draw: wgpu::RenderPipeline,
    triangles: wgpu::RenderPipeline,
    scene: wgpu::RenderPipeline,
    spans: wgpu::RenderPipeline,
    pose: wgpu::RenderPipeline,
    pack: wgpu::ComputePipeline,
    linear: wgpu::Sampler,
    accelerated_sampling: bool,
    hardware_geometry: bool,
    vertices: wgpu::Buffer,
    scene_vertices: wgpu::Buffer,
    scene_parameters: wgpu::Buffer,
    pose_parameters: wgpu::Buffer,
    arguments: wgpu::Buffer,
    targets: LeasePool<NativeTexture>,
    empty: wgpu::TextureView,
    sources: VecDeque<CachedTexture<Source>>,
    source_bytes: usize,
    source_budget: usize,
    target_budget: Option<u64>,
    source_layers: SourceLayers,
    span_bindings: HashMap<SpanBindingKey, wgpu::BindGroup>,
    ordered_bindings: HashMap<OrderedBindingKey, wgpu::BindGroup>,
}

pub(in crate) const MAX_SCENE_EMOTE_POSES: usize = 4;
const POSE_PARAMETER_BYTES: usize = 32;

#[derive(Clone, Copy)]
pub(super) struct NativePose<'a> {
    pub(super) buffer: &'a wgpu::Buffer,
    pub(super) size: [u32; 2],
    pub(super) origin: [i32; 2],
    pub(super) blend: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoseOutput { Fullscreen, FullCopy, StripCopy }

fn pose_output() -> PoseOutput {
    static OUTPUT: std::sync::OnceLock<PoseOutput> = std::sync::OnceLock::new();
    *OUTPUT.get_or_init(|| {
        #[cfg(target_os = "android")]
        let value = super::android_property(c"debug.cs2.emote_copy", |value| match value {
            b"0" => PoseOutput::FullCopy,
            b"1" => PoseOutput::StripCopy,
            _ => PoseOutput::Fullscreen,
        });
        #[cfg(windows)]
        let value = std::env::var_os("CS2_GPU_EMOTE_COPY").map(|value| match value.to_str() {
            Some("0") => PoseOutput::FullCopy,
            Some("1") => PoseOutput::StripCopy,
            _ => PoseOutput::Fullscreen,
        });
        value.unwrap_or(PoseOutput::Fullscreen)
    })
}

fn overwrites_destination(operation: &Draw<'_>, opaque: bool) -> bool {
    matches!(operation, Draw::Copy { .. }) || opaque && matches!(operation,
        Draw::PlaneSpan { opacity: 255, blend: cs2_renderer::BlendMode::SourceOver, .. }
            | Draw::ImageSpan { opacity: 255, .. })
}

pub(super) fn starts_with_full_copy(size: [u32; 2], draws: &[RasterJob<'_>]) -> bool {
    let Some(draw) = draws.first().filter(|draw| draw.rect.origin == [0; 2] && draw.rect.size == size)
        else { return false; };
    let source_origin = match draw.operation {
        Draw::Copy { .. } => return true,
        Draw::PlaneSpan { source_origin, opacity: 255, blend: cs2_renderer::BlendMode::SourceOver }
        | Draw::ImageSpan { source_origin, opacity: 255 } => source_origin,
        _ => return false,
    };
    draw.source.is_some_and(|source| {
        let source_size = [source.width(), source.height()];
        (0..2).all(|axis| source_origin[axis].checked_add(size[axis])
            .is_some_and(|end| end <= source_size[axis])) && !source.has_alpha()
    })
}

fn overwrite_run_length(overwrites: impl IntoIterator<Item = bool>) -> usize {
    overwrites.into_iter().take_while(|overwrite| *overwrite).count()
}

fn disjoint_run_length(rectangles: impl IntoIterator<Item = RasterRect>) -> usize {
    let mut accepted = Vec::new();
    for rect in rectangles {
        if accepted.iter().any(|previous: &RasterRect| previous.overlaps(rect)) { break; }
        accepted.push(rect);
    }
    accepted.len()
}

fn triangle_bounds(triangle: &[[f32; 6]; 3], clip: RasterRect) -> RasterRect {
    let origin = std::array::from_fn(|axis| (triangle[0][axis] as u32)
        .min(triangle[1][axis] as u32).min(triangle[2][axis] as u32).max(clip.origin[axis])
        .min(clip.origin[axis] + clip.size[axis]));
    let end: [u32; 2] = std::array::from_fn(|axis| (triangle[0][axis] as u32)
        .max(triangle[1][axis] as u32).max(triangle[2][axis] as u32).min(clip.origin[axis] + clip.size[axis]));
    RasterRect { origin, size: std::array::from_fn(|axis| end[axis].saturating_sub(origin[axis])) }
}

fn pose_region(size: [u32; 2], source_size: [u32; 2], origin: [i32; 2], blend: u32) -> Option<RasterRect> {
    if blend != 0 { return Some(RasterRect { origin: [0; 2], size }); }
    let start = origin.map(|value| i64::from(value).max(0));
    let end: [i64; 2] = std::array::from_fn(|axis|
        (i64::from(origin[axis]) + i64::from(source_size[axis])).min(i64::from(size[axis])));
    if (0..2).any(|axis| start[axis] >= end[axis]) { return None; }
    Some(RasterRect { origin: start.map(|value| value as u32),
        size: std::array::from_fn(|axis| (end[axis] - start[axis]) as u32) })
}

/// Complete preflight precedes texture allocation, uploads and encoder writes.
/// Every job either belongs to this ordered pass sequence or the whole group
/// stays with the existing compute backend, including virtual canvas atlases.
#[cfg(test)]
pub(super) fn plan(size: [u32; 2], draws: &[RasterJob<'_>], max_texture: u32,
    max_arguments: u64) -> Option<NativePlan> {
    plan_with_source(size, draws, max_texture, max_arguments, NATIVE_ARGS_ALIGNMENT, None)
}

pub(super) fn plan_with_source(size: [u32; 2], draws: &[RasterJob<'_>], max_texture: u32,
    max_arguments: u64, alignment: u64, source_size: Option<[u32; 2]>) -> Option<NativePlan> {
    if size.contains(&0) || size.into_iter().any(|axis| axis > max_texture)
        || draws.is_empty() { return None; }
    let alignment = alignment.max(NATIVE_ARGS_ALIGNMENT);
    let bytes = (draws.len() as u64).checked_mul(alignment)?;
    if bytes > max_arguments || bytes > usize::MAX as u64 { return None; }
    let mut parameters = Vec::with_capacity(bytes as usize);
    let mut ranges = Vec::with_capacity(draws.len());
    let mut record = [0; MAX_RASTER_RECORD_BYTES as usize - 4];
    for draw in draws {
        if draw.atlas.is_some() || draw.rect.size.contains(&0)
            || (0..2).any(|axis| draw.rect.origin[axis].checked_add(draw.rect.size[axis])
                .is_none_or(|end| end > size[axis]))
            || draw.source.is_some_and(|source| source.is_empty()
                || source.width().max(source.height()) > max_texture)
        { return None; }
        if let Draw::Wipe { mask, .. } = draw.operation
            && (mask.is_empty() || mask.width().max(mask.height()) > max_texture)
        { return None; }
        if let Draw::PlaneTriangles { vertices, .. } = draw.operation
            && vertices.iter().flatten().flatten().any(|v| !v.is_finite())
        { return None; }
        let mut args = RasterArgs::new(&mut record);
        let dimensions = source_size.unwrap_or_else(|| draw.source.map_or([0; 2], |frame| [frame.width(), frame.height()]));
        args.extend([0, 0, size[0], 0, draw.operation.code() as u32,
            draw.rect.origin[0], draw.rect.origin[1], draw.rect.size[0], draw.rect.size[1],
            dimensions[0], dimensions[1]]);
        draw.operation.append_args(&mut args);
        if args.overflow { return None; }
        let used = args.words * 4;
        let offset = parameters.len() as u64;
        let size = (used as u64).div_ceil(alignment) * alignment;
        let end = offset.checked_add(size)?;
        if end > max_arguments || end > usize::MAX as u64 { return None; }
        ranges.push(ArgumentRange { offset, size });
        parameters.extend_from_slice(&record[..used]);
        parameters.resize(end as usize, 0);
    }
    Some(NativePlan { parameters, ranges })
}

fn texture(device: &wgpu::Device, size: [u32; 2], render: bool) -> wgpu::Texture {
    let mut usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
    if render { usage |= wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC; }
    crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::Texture, 1);
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("CS2 native RGBA texture"),
        size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
        mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm, usage,
        view_formats: &[wgpu::TextureFormat::Rgba8UnormSrgb],
    })
}

/// Hardware coverage is admitted for the common integral screen-coordinate
/// family. Out-of-viewport clipping, nonpositive W and subpixel edge rules
/// retain the integer-compatible fragment evaluator.
fn hardware_triangles(vertices: &[[[f32; 6]; 3]], size: [u32; 2]) -> bool {
    vertices.iter().flatten().all(|vertex| {
        vertex.iter().all(|value| value.is_finite())
            && vertex[0].fract() == 0.0 && vertex[1].fract() == 0.0
            && vertex[0] >= 0.0 && vertex[1] >= 0.0
            && vertex[0] <= size[0] as f32 && vertex[1] <= size[1] as f32
            && (1.0e-6..=1.0e6).contains(&vertex[3]) && vertex[3].recip().is_finite()
            && (vertex[4] / vertex[3]).is_finite() && (vertex[5] / vertex[3]).is_finite()
    })
}

fn positive_triangle(vertices: &[[f32; 6]; 3]) -> bool {
    let [a, b, c] = vertices;
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]) > 0.0
}

impl NativeRaster {
    pub(super) fn new(device: &wgpu::Device, queue: &wgpu::Queue, failed: Arc<AtomicBool>) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("CS2 ordered native texture raster"),
            source: wgpu::ShaderSource::Wgsl(SHADER_SOURCE.into()),
        });
        let pipeline = |entry: &str| device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("CS2 native ordered RenderPass"), layout: None,
            vertex: wgpu::VertexState { module: &shader, entry_point: Some("vertex"),
                buffers: &[], compilation_options: Default::default() },
            primitive: Default::default(), depth_stencil: None, multisample: Default::default(),
            fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some(entry),
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
                compilation_options: Default::default() }),
            multiview: None, cache: None,
        });
        let seed = pipeline("seed");
        let draw = pipeline("fragment");
        let spans = pipeline("span_fragment_stage");
        let pose = pipeline("pose_fragment_stage");
        let triangles = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("CS2 native perspective triangle list"), layout: None,
            vertex: wgpu::VertexState { module: &shader, entry_point: Some("triangle_vertex_stage"),
                buffers: &[wgpu::VertexBufferLayout { array_stride: 24, step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x2, offset: 0, shader_location: 0 },
                        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32, offset: 12, shader_location: 1 },
                        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x2, offset: 16, shader_location: 2 },
                    ] }], compilation_options: Default::default() },
            primitive: Default::default(), depth_stencil: None, multisample: Default::default(),
            fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some("triangle_fragment_stage"),
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())], compilation_options: Default::default() }),
            multiview: None, cache: None,
        });
        let scene = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("CS2 native scene triangles without tile bins"), layout: None,
            vertex: wgpu::VertexState { module: &shader, entry_point: Some("scene_vertex_stage"),
                buffers: &[wgpu::VertexBufferLayout { array_stride: 44, step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x2, offset: 0, shader_location: 0 },
                        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32, offset: 8, shader_location: 1 },
                        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x2, offset: 12, shader_location: 2 },
                        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 20, shader_location: 3 },
                        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x2, offset: 36, shader_location: 4 },
                    ] }], compilation_options: Default::default() },
            primitive: Default::default(), depth_stencil: None, multisample: Default::default(),
            fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some("scene_fragment_stage"),
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())], compilation_options: Default::default() }),
            multiview: None, cache: None,
        });
        let pack = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("CS2 native texture packed frame bridge"), layout: None,
            module: &shader, entry_point: Some("pack_frame"),
            compilation_options: Default::default(), cache: None,
        });
        let arguments = super::buffer(device, NATIVE_ARGS_ALIGNMENT, super::UPLOAD);
        let vertices = super::buffer(device, 24 * 3, wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST);
        let pose_parameters = super::buffer(device, (MAX_SCENE_EMOTE_POSES * POSE_PARAMETER_BYTES) as u64,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST);
        let scene_parameters = super::buffer(device, 32,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST);
        let scene_vertices = super::buffer(device, 44 * 3, wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST);
        let linear = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("CS2 native affine bilinear sampler"),
            mag_filter: wgpu::FilterMode::Linear, min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let hardware_geometry = !std::env::var_os("CS2_GPU_EXACT_RASTER").is_some_and(|value| value == "1");
        let accelerated_sampling = hardware_geometry
            && !std::env::var_os("CS2_GPU_NATIVE_LINEAR").is_some_and(|value| value == "0");
        let empty = texture(device, [1; 2], false).create_view(&Default::default());
        Self { commands: NativeCommands::new(device, queue, failed), seed, draw, triangles, scene, spans, pose, pack, linear, accelerated_sampling,
            hardware_geometry, vertices, scene_vertices, scene_parameters, pose_parameters,
            arguments, targets: LeasePool::default(), empty,
            sources: VecDeque::new(), source_bytes: 0, source_layers: SourceLayers::default(),
            source_budget: SOURCE_BYTES, target_budget: None,
            span_bindings: HashMap::new(), ordered_bindings: HashMap::new() }
    }

    pub(super) fn trim(&mut self) {
        #[cfg(target_os = "android")]
        self.commands.trim_uploads();
        #[cfg(not(target_os = "android"))]
        self.commands.flush();
        self.sources.clear();
        self.source_bytes = 0;
        self.source_layers.pages.clear();
        self.span_bindings.clear();
        self.ordered_bindings.clear();
        self.targets.clear();
    }

    #[cfg(target_os = "android")]
    pub(super) fn set_cache_budget(&mut self, source_bytes: usize, target_bytes: usize, severe: bool) {
        let source_budget = source_bytes.min(SOURCE_BYTES);
        let target_budget = (target_bytes as u64).min(TARGET_BYTES);
        if severe || source_budget < self.source_budget
            || target_budget < self.target_budget.unwrap_or(TARGET_BYTES)
        {
            self.trim();
        }
        self.source_budget = source_budget;
        self.target_budget = Some(target_budget);
    }

    pub(super) fn hardware_geometry_enabled(&self) -> bool { self.hardware_geometry }

    fn ordered_binding(&mut self, device: &wgpu::Device, source: &wgpu::TextureView,
        mask: &wgpu::TextureView, previous: &wgpu::TextureView, range: ArgumentRange, triangles: bool) -> wgpu::BindGroup {
        let key = OrderedBindingKey { arguments: self.arguments.clone(), source: source.clone(),
            previous: previous.clone(), mask: mask.clone(), range, triangles };
        if let Some(binding) = self.ordered_bindings.get(&key) { return binding.clone(); }
        let mut entries = vec![
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(source) },
            wgpu::BindGroupEntry { binding: 2, resource: range.binding(&self.arguments) },
            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(previous) },
        ];
        let pipeline = if triangles { &self.triangles } else { &self.draw };
        if !triangles {
            entries.push(wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(mask) });
            entries.push(wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::Sampler(&self.linear) });
        }
        let binding = crate::gpu_raster::profiled_bind_group(device, &wgpu::BindGroupDescriptor {
            label: Some("CS2 cached ordered texture inputs"), layout: &pipeline.get_bind_group_layout(0), entries: &entries,
        });
        // Transient/oversized frames must not bypass the source memory budget
        // by remaining owned through cached TextureViews and BindGroups.
        let cached = |view: &wgpu::TextureView| *view == self.empty
            || self.sources.iter().any(|source| source.resource.layer.view == *view);
        if cached(source) && cached(mask) && self.targets.slots.iter().any(|target| target.view == *previous) {
            if self.ordered_bindings.len() >= 128 { self.ordered_bindings.clear(); }
            self.ordered_bindings.insert(key, binding.clone());
        }
        binding
    }

    /// Hardware coverage and interpolation replace CPU tile bins. Disjoint
    /// triangles share a pass; overlapping triangles preserve ordered integer
    /// destination blending through immutable input textures.
    pub(super) fn encode_scene(&mut self, device: &wgpu::Device, _queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder, size: [u32; 2], packed: &wgpu::Buffer,
        destination: Option<&NativeFrame>, scene: &super::scene_triangles::HardwareScene,
        source: Option<&RgbaFrame>, blend: cs2_renderer::BlendMode, flip_v: bool) -> NativeFrame {
        if self.scene_vertices.size() < scene.vertices.len() as u64 {
            self.scene_vertices = super::buffer(device, scene.vertices.len() as u64,
                wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST);
        }
        self.commands.upload(encoder, &self.scene_vertices, &scene.vertices);
        let parameters: Vec<_> = [size[0], size[1], super::blend_code(blend), u32::from(flip_v),
            u32::from(source.is_some()), u32::from(scene.half_centers), 0, 0]
            .into_iter().flat_map(u32::to_le_bytes).collect();
        self.commands.upload(encoder, &self.scene_parameters, &parameters);
        let (source, _, _source_lease) = self.source(device, encoder, source);
        let targets = [self.target(device, size), self.target(device, size)];
        if let Some(previous) = destination {
            repair(encoder, previous.texture(), &targets[0].texture, RasterRect { origin: [0; 2], size });
        } else {
            let mut parameters = [0; NATIVE_ARGS_ALIGNMENT as usize];
            parameters[4..8].copy_from_slice(&size[1].to_le_bytes());
            parameters[8..12].copy_from_slice(&size[0].to_le_bytes());
            self.commands.upload(encoder, &self.arguments, &parameters);
            let seed = crate::gpu_raster::profiled_bind_group(&device, &wgpu::BindGroupDescriptor {
                label: Some("CS2 native scene seed"), layout: &self.seed.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: packed.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &self.arguments, offset: 0, size: std::num::NonZeroU64::new(NATIVE_ARGS_ALIGNMENT),
                    }) },
                ],
            });
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::Seed, 1);
            render(encoder, &self.seed, &seed, &targets[0].view, RasterRect { origin: [0; 2], size });
        }
        let mut sequence = DirtyTargets::new(size);
        let mut first = 0;
        while first < scene.draws.len() {
            let mut end = first + 1;
            let mut region = scene.draws[first].1;
            while end < scene.draws.len() && scene.draws[first..end].iter()
                .all(|(_, rect)| !rect.overlaps(scene.draws[end].1))
            {
                region = region.union(scene.draws[end].1);
                end += 1;
            }
            let (read, output, dirty) = sequence.advance(region);
            repair(encoder, &targets[read].texture, &targets[output].texture, dirty);
            let binding = crate::gpu_raster::profiled_bind_group(&device, &wgpu::BindGroupDescriptor {
                label: Some("CS2 hardware scene inputs"), layout: &self.scene.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&source) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&targets[read].view) },
                    wgpu::BindGroupEntry { binding: 9, resource: self.scene_parameters.as_entire_binding() },
                ],
            });
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::RenderPass, 1);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("CS2 hardware ordered scene triangle run"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &targets[output].view, depth_slice: None, resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                })], ..Default::default()
            });
            pass.set_pipeline(&self.scene);
            pass.set_bind_group(0, &binding, &[]);
            pass.set_vertex_buffer(0, self.scene_vertices.slice(..));
            for (vertices, rect) in &scene.draws[first..end] {
                pass.set_scissor_rect(rect.origin[0], rect.origin[1], rect.size[0], rect.size[1]);
                pass.draw(vertices.clone(), 0..1);
            }
            drop(pass);
            first = end;
        }
        NativeFrame { texture: targets[sequence.current].clone(), pack: self.pack.clone(),
            source_leases: _source_lease.into_iter().collect(), sampled_target: None }
    }

    fn target(&mut self, device: &wgpu::Device, size: [u32; 2]) -> Arc<NativeTexture> {
        if self.targets.slots.iter().any(|target| target.size != size) {
            self.ordered_bindings.clear();
        }
        let bytes = u64::from(size[0]) * u64::from(size[1]) * 4;
        // Eight slots cover two encoding targets plus the canvases and
        // presenter leases at high resolution. The byte waterline reduces
        // spare retention, never below this concurrent working set.
        let limit = match self.target_budget {
            Some(budget) => (budget / bytes.max(1)).clamp(2, TARGET_SLOTS as u64) as usize,
            None => (TARGET_BYTES / bytes.max(1)).clamp(8, TARGET_SLOTS as u64) as usize,
        };
        self.targets.acquire(limit, |target| target.size == size, || {
            let image = texture(device, size, true);
            let view = image.create_view(&Default::default());
            let srgb = image.create_view(&wgpu::TextureViewDescriptor {
                format: Some(wgpu::TextureFormat::Rgba8UnormSrgb), ..Default::default()
            });
            NativeTexture { size, texture: image, view, srgb }
        })
    }

    fn evict_source_bindings(&mut self, view: &wgpu::TextureView) {
        self.span_bindings.retain(|key, _| &key.source != view);
        self.ordered_bindings.retain(|key, _| &key.source != view && &key.mask != view);
    }

    fn source(&mut self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder,
        frame: Option<&RgbaFrame>) -> (wgpu::TextureView, bool, Option<Arc<SourceLayer>>) {
        let Some(frame) = frame else { return (self.empty.clone(), false, None); };
        let size = [frame.width(), frame.height()];
        let full = cs2_renderer::Rect { x: 0, y: 0, width: size[0], height: size[1] };
        let upload = CachedTexture::plan(&self.sources, frame, |entry| Arc::strong_count(&entry.resource.layer) == 1);
        if let SourceUpload::Resident(index) = upload
            && let Some(entry) = CachedTexture::resident(&mut self.sources, index, frame)
        {
            let opaque = entry.resource.opaque && frame.metadata().alpha_flag == 0;
            let layer = &entry.resource.layer;
            return (layer.view.clone(), opaque, Some(layer.clone()));
        }
        let (layer, region) = if let SourceUpload::InPlace(index, region) = upload
            && let Some(entry) = self.sources.remove(index)
        {
            self.source_bytes -= entry.bytes;
            (entry.resource.layer, region)
        } else if let SourceUpload::CopyPatch(index, region) = upload
            && let Some(previous) = self.sources.get(index)
        {
            let layer = self.source_layers.acquire(device, size, self.source_budget);
            let old = &previous.resource.layer;
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TextureCopyBytes,
                u64::from(size[0]) * u64::from(size[1]) * 4);
            encoder.copy_texture_to_texture(wgpu::TexelCopyTextureInfo {
                origin: wgpu::Origin3d { x: 0, y: 0, z: old.layer }, ..old.texture.as_image_copy()
            }, wgpu::TexelCopyTextureInfo {
                origin: wgpu::Origin3d { x: 0, y: 0, z: layer.layer }, ..layer.texture.as_image_copy()
            }, wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 });
            (layer, region)
        } else {
            (self.source_layers.acquire(device, size, self.source_budget), full)
        };
        // Encode the patch after the old-to-new copy. queue.write_texture
        // would execute before this pending encoder and lose the new pixels.
        self.commands.upload_texture(encoder, &layer, frame, region);
        let view = layer.view.clone();
        let bytes = frame.pixels().len();
        // Reuse the renderer's immutable opacity metadata/cache; never scan
        // the full image again on every native dispatcher entry.
        let opaque = !frame.has_alpha();
        if bytes <= self.source_budget {
            // A pinned slot can be sampled again later in this group (A/B/A).
            // Keep its immutable version discoverable within the normal LRU.
            while self.source_bytes + bytes > self.source_budget || self.sources.len() >= SOURCE_ENTRIES {
                let Some(previous) = self.sources.pop_front() else { break; };
                self.source_bytes -= previous.bytes;
                self.evict_source_bindings(&previous.resource.layer.view);
            }
            self.source_bytes += bytes;
            let source = Source { opaque, layer: layer.clone() };
            let entry = CachedTexture::new(&mut self.sources, self.source_budget, frame, source);
            self.sources.push_back(entry);
        }
        (view, opaque, Some(layer))
    }

    /// Seed from an immutable native destination when available, otherwise
    /// from packed storage. Native groups publish textures without packing.
    /// A None result records no GPU commands or uploads and preserves inputs.
    pub(super) fn seed_packed(&mut self, device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder, size: [u32; 2], packed: &wgpu::Buffer) -> NativeFrame {
        let output = self.target(device, size);
        let mut parameters = [0; NATIVE_ARGS_ALIGNMENT as usize];
        parameters[4..8].copy_from_slice(&size[1].to_le_bytes());
        parameters[8..12].copy_from_slice(&size[0].to_le_bytes());
        self.commands.upload(encoder, &self.arguments, &parameters);
        let binding = crate::gpu_raster::profiled_bind_group(device, &wgpu::BindGroupDescriptor {
            label: Some("CS2 same-device packed source bridge"), layout: &self.seed.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: packed.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &self.arguments, offset: 0, size: std::num::NonZeroU64::new(NATIVE_ARGS_ALIGNMENT),
                }) },
            ],
        });
        crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::Seed, 1);
        render(encoder, &self.seed, &binding, &output.view, RasterRect { origin: [0; 2], size });
        NativeFrame { texture: output, pack: self.pack.clone(), source_leases: Vec::new(), sampled_target: None }
    }

    pub(super) fn try_encode_with_source(&mut self, device: &wgpu::Device, limits: &wgpu::Limits,
        encoder: &mut wgpu::CommandEncoder, size: [u32; 2], packed: &wgpu::Buffer,
        destination: Option<&NativeFrame>, draws: &[RasterJob<'_>], source: Option<&NativeFrame>,
        plan: NativePlan) -> Option<NativeFrame> {
        let NativePlan { mut parameters, ranges: argument_ranges } = plan;
        // Argument offsets remain absolute in the validated parameter buffer.
        let skipped = super::leading_full_copies(size, draws).saturating_sub(1);
        let draws = &draws[skipped..];
        let argument_ranges = &argument_ranges[skipped..];
        let output_bytes = u64::from(size[0]) * u64::from(size[1]) * 4;
        if output_bytes > packed.size() || output_bytes > u64::from(limits.max_storage_buffer_binding_size)
            || size.into_iter().any(|axis| axis.div_ceil(8) > limits.max_compute_workgroups_per_dimension)
        { return None; }
        let mut vertex_bytes = Vec::new();
        let mut ranges = Vec::with_capacity(draws.len());
        for (index, draw) in draws.iter().enumerate() {
            // output_rect.y is otherwise unused by the texture backend.
            let start = argument_ranges[index].offset as usize;
            parameters[start + 4..start + 8].copy_from_slice(&size[1].to_le_bytes());
            if self.accelerated_sampling && matches!(draw.operation, Draw::ListAffine { .. }) {
                parameters[start + ACCELERATED_SAMPLING_OFFSET] = 1;
            }
            let range = if self.hardware_geometry
                && let Draw::PlaneTriangles { vertices, source_origin, .. } = draw.operation
                && hardware_triangles(vertices, size)
                && draw.source.is_none_or(|source| source_origin[0] <= source.width()
                    && source_origin[1] <= source.height())
            {
                let start = vertex_bytes.len() as u32 / 24;
                for triangle in vertices.iter().filter(|triangle| positive_triangle(triangle)) {
                    for word in triangle.iter().flatten() { vertex_bytes.extend_from_slice(&word.to_le_bytes()); }
                }
                Some(start..vertex_bytes.len() as u32 / 24)
            } else { None };
            ranges.push(range);
        }
        if vertex_bytes.len() as u64 > limits.max_buffer_size { return None; }
        if !vertex_bytes.is_empty() {
            if self.vertices.size() < vertex_bytes.len() as u64 {
                self.vertices = super::buffer(device, vertex_bytes.len() as u64,
                    wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST);
            }
            self.commands.upload(encoder, &self.vertices, &vertex_bytes);
        }
        if self.arguments.size() < parameters.len() as u64 {
            self.span_bindings.clear();
            self.ordered_bindings.clear();
            self.arguments = super::buffer(device, parameters.len() as u64, super::UPLOAD);
        }
        self.commands.upload(encoder, &self.arguments, &parameters);
        let targets = [self.target(device, size), self.target(device, size)];
        let arguments = self.arguments.clone();
        let params = |index: usize| argument_ranges[index].binding(&arguments);
        let mut initial = None;
        // A first full Copy writes every pixel, including alpha, before any
        // destination-dependent operation. Preserve no replaced canvas data.
        if !starts_with_full_copy(size, draws) {
            if let Some(previous) = destination.filter(|frame| frame.size() == size) {
                repair(encoder, previous.texture(), &targets[0].texture, RasterRect { origin: [0; 2], size });
                initial = Some(previous);
            } else {
                let seed = crate::gpu_raster::profiled_bind_group(&device, &wgpu::BindGroupDescriptor {
                    label: Some("CS2 native seed"), layout: &self.seed.get_bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: packed.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 2, resource: params(0) },
                    ],
                });
                crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::Seed, 1);
                render(encoder, &self.seed, &seed, &targets[0].view, RasterRect { origin: [0; 2], size });
            }
        }
        let mut sequence = DirtyTargets::new(size);
        // Resolve sources before opening render passes. Their immutable views
        // remain alive through all encoded bindings, even if the LRU evicts.
        let inputs: Vec<_> = draws.iter().map(|draw| {
            let (source, opaque, source_lease) = source.map_or_else(|| self.source(device, encoder, draw.source),
                |frame| (frame.view().clone(), false, None));
            let (mask, _, mask_lease) = match draw.operation {
                Draw::Wipe { mask, .. } => self.source(device, encoder, Some(mask)),
                _ => (self.empty.clone(), false, None),
            };
            (source, mask, overwrites_destination(&draw.operation, opaque), source_lease, mask_lease)
        }).collect();
        let mut sampled_target = None;
        let mut index = 0;
        while index < draws.len() {
            let draw = &draws[index];
            let (source, mask, overwrite, _, _) = &inputs[index];
            if *overwrite {
                let end = index + overwrite_run_length(inputs[index..].iter().map(|(_, _, overwrite, _, _)| *overwrite));
                let mut bindings = Vec::with_capacity(end - index);
                for next in index..end {
                    let key = SpanBindingKey { arguments: arguments.clone(),
                        source: inputs[next].0.clone(), range: argument_ranges[next] };
                    let binding = if let Some(binding) = self.span_bindings.get(&key) {
                        binding.clone()
                    } else {
                        let binding = crate::gpu_raster::profiled_bind_group(&device, &wgpu::BindGroupDescriptor {
                            label: Some("CS2 native fixed-output span inputs"), layout: &self.spans.get_bind_group_layout(0),
                            entries: &[
                                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&inputs[next].0) },
                                wgpu::BindGroupEntry { binding: 2, resource: params(next) },
                            ],
                        });
                        // Only retain sources still admitted by the texture
                        // LRU; oversized/transient sources must not bypass it.
                        if self.sources.iter().any(|source| source.resource.layer.view == inputs[next].0) {
                            if self.span_bindings.len() >= 64 { self.span_bindings.clear(); }
                            self.span_bindings.insert(key, binding.clone());
                        }
                        binding
                    };
                    bindings.push((binding, draws[next].rect));
                    sequence.overwrite(draws[next].rect);
                }
                render_spans(encoder, &self.spans, &targets[sequence.current].view, &bindings);
                index = end;
                continue;
            }
            if let (Some(range), Draw::PlaneTriangles { vertices, .. }) = (&ranges[index], draw.operation) {
                // Disjoint triangles read the same immutable destination and
                // share a pass. Split only where bounds overlap, preserving
                // every integer destination-dependent blend in draw order.
                let rectangles: Vec<_> = vertices.iter().filter(|triangle| positive_triangle(triangle))
                    .map(|triangle| triangle_bounds(triangle, draw.rect)).collect();
                let mut first = 0;
                while first < rectangles.len() {
                    let end = first + disjoint_run_length(rectangles[first..].iter().copied());
                    let region = rectangles[first + 1..end].iter().copied().fold(rectangles[first], RasterRect::union);
                    if region.size.contains(&0) { first = end; continue; }
                    let (current, next, dirty) = sequence.advance(region);
                    repair(encoder, &targets[current].texture, &targets[next].texture, dirty);
                    let binding = self.ordered_binding(device, source, mask, &targets[current].view, argument_ranges[index], true);
                    render_triangles(encoder, &self.triangles, &binding, &targets[next].view,
                        region, &self.vertices, range.start + first as u32 * 3..range.start + end as u32 * 3);
                    first = end;
                }
                index += 1;
                continue;
            }
            let candidates = (index..draws.len()).take_while(|&next| !inputs[next].2 && ranges[next].is_none())
                .map(|next| draws[next].rect);
            let end = index + disjoint_run_length(candidates);
            let region = draws[index + 1..end].iter().map(|draw| draw.rect).fold(draw.rect, RasterRect::union);
            let (background, next) = if let Some(previous) = initial.filter(|_| index == 0) {
                // Target 0 is already seeded. Sample the immutable input for
                // this first run. Target 1 has never been initialized, so
                // leave the full repair pending for the first actual swap.
                sampled_target = Some(previous.texture.clone());
                (previous.view(), sequence.current)
            } else {
                let (current, next, dirty) = sequence.advance(region);
                repair(encoder, &targets[current].texture, &targets[next].texture, dirty);
                (&targets[current].view, next)
            };
            let bindings: Vec<_> = (index..end).map(|next| {
                (self.ordered_binding(device, &inputs[next].0, &inputs[next].1,
                    background, argument_ranges[next], false), draws[next].rect)
            }).collect();
            render_spans(encoder, &self.draw, &targets[next].view, &bindings);
            index = end;
        }
        let source_leases = inputs.into_iter().flat_map(|(_, _, _, source, mask)| source.into_iter().chain(mask)).collect();
        Some(NativeFrame { texture: Arc::clone(&targets[sequence.current]), pack: self.pack.clone(),
            source_leases, sampled_target })
    }

    /// Composite a device E-mote pose into the same immutable canvas texture
    /// family. Special blend modes retain the packed shader's integer rules.
    pub(super) fn try_blend_device(&mut self, device: &wgpu::Device, _queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder, size: [u32; 2], packed: &wgpu::Buffer,
        destination: Option<&NativeFrame>, source: &wgpu::Buffer, source_size: [u32; 2],
        origin: [i32; 2], blend: u32) -> Option<NativeFrame> {
        self.try_blend_poses(device, encoder, size, packed, destination,
            &[NativePose { buffer: source, size: source_size, origin, blend }])
    }

    pub(super) fn supports_pose_group(&self) -> bool {
        pose_output() == PoseOutput::Fullscreen
    }

    pub(super) fn try_blend_poses(&mut self, device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder, size: [u32; 2], packed: &wgpu::Buffer,
        destination: Option<&NativeFrame>, poses: &[NativePose<'_>],
    ) -> Option<NativeFrame> {
        let first = poses.first()?;
        let limits = device.limits();
        let bytes = u64::from(size[0]).checked_mul(u64::from(size[1]))?.checked_mul(4)?;
        let storage_limit = u64::from(limits.max_storage_buffer_binding_size);
        let method = pose_output();
        if size.contains(&0) || poses.len() > MAX_SCENE_EMOTE_POSES
            || poses.len() > 1 && method != PoseOutput::Fullscreen
            || size.into_iter().any(|axis| axis > limits.max_texture_dimension_2d
                || axis.div_ceil(8) > limits.max_compute_workgroups_per_dimension)
            || bytes > storage_limit || destination.is_none() && bytes > packed.size()
        { return None; }
        let mut parameters = [0; MAX_SCENE_EMOTE_POSES * POSE_PARAMETER_BYTES];
        for (pose, parameter) in poses.iter().zip(parameters.chunks_exact_mut(POSE_PARAMETER_BYTES)) {
            let source_bytes = u64::from(pose.size[0]).checked_mul(u64::from(pose.size[1]))?.checked_mul(4)?;
            if source_bytes == 0 || source_bytes > pose.buffer.size() || pose.buffer.size() > storage_limit
                || pose.blend > 9 { return None; }
            let words = [pose.size[0], pose.size[1], pose.origin[0] as u32, pose.origin[1] as u32,
                pose.blend, 1];
            for (word, field) in words.into_iter().zip(parameter.chunks_exact_mut(4)) {
                field.copy_from_slice(&word.to_le_bytes());
            }
        }
        let region = pose_region(size, first.size, first.origin, first.blend)?;
        let previous = if let Some(previous) = destination.filter(|frame| frame.size() == size) {
            previous.clone()
        } else {
            self.seed_packed(device, encoder, size, packed)
        };
        let output = self.target(device, size);
        self.commands.upload(encoder, &self.pose_parameters, &parameters);
        let pose_buffer = |index: usize| poses.get(index).unwrap_or(first).buffer.as_entire_binding();
        let binding = crate::gpu_raster::profiled_bind_group(&device, &wgpu::BindGroupDescriptor {
            label: Some("CS2 native E-mote final texture composition"), layout: &self.pose.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(previous.view()) },
                wgpu::BindGroupEntry { binding: 7, resource: pose_buffer(0) },
                wgpu::BindGroupEntry { binding: 8, resource: self.pose_parameters.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 10, resource: pose_buffer(1) },
                wgpu::BindGroupEntry { binding: 11, resource: pose_buffer(2) },
                wgpu::BindGroupEntry { binding: 12, resource: pose_buffer(3) },
            ],
        });
        if method == PoseOutput::Fullscreen {
            render_attachment(encoder, &self.pose, &binding, &output.view, RasterRect { origin: [0; 2], size },
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
        } else {
            preserve_pose_background(encoder, previous.texture(), &output.texture, size, region, method);
            render(encoder, &self.pose, &binding, &output.view, region);
        }
        Some(NativeFrame { texture: output, pack: self.pack.clone(), source_leases: Vec::new(), sampled_target: None })
    }
}

fn outside_pose(size: [u32; 2], region: RasterRect) -> impl Iterator<Item = RasterRect> {
    let [left, top] = region.origin;
    let right = left + region.size[0];
    let bottom = top + region.size[1];
    [
        RasterRect { origin: [0, 0], size: [size[0], top] },
        RasterRect { origin: [0, bottom], size: [size[0], size[1] - bottom] },
        RasterRect { origin: [0, top], size: [left, region.size[1]] },
        RasterRect { origin: [right, top], size: [size[0] - right, region.size[1]] },
    ].into_iter().filter(|rect| !rect.size.contains(&0))
}

fn preserve_pose_background(encoder: &mut wgpu::CommandEncoder, previous: &wgpu::Texture,
    output: &wgpu::Texture, size: [u32; 2], region: RasterRect, method: PoseOutput) {
    let trim = method == PoseOutput::StripCopy;
    if trim {
        for rect in outside_pose(size, region) {
            repair(encoder, previous, output, rect);
        }
    } else {
        repair(encoder, previous, output, RasterRect { origin: [0; 2], size });
    }
    if crate::perf_detail::gpu_profiling_active() {
        let copied = |[width, height]: [u32; 2]| u64::from(width) * u64::from(height) * 4;
        let bytes = copied(size) - if trim { copied(region.size) } else { 0 };
        crate::perf_detail::visual_note("emote_canvas_copy", format!("bytes={bytes} width={} height={} pose_width={} pose_height={}",
            size[0], size[1], region.size[0], region.size[1]));
    }
}

fn repair(encoder: &mut wgpu::CommandEncoder, previous: &wgpu::Texture,
    next: &wgpu::Texture, rect: RasterRect) {
    crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TextureCopyBytes,
        u64::from(rect.size[0]) * u64::from(rect.size[1]) * 4);
    let origin = wgpu::Origin3d { x: rect.origin[0], y: rect.origin[1], z: 0 };
    encoder.copy_texture_to_texture(
        wgpu::TexelCopyTextureInfo { origin, ..previous.as_image_copy() },
        wgpu::TexelCopyTextureInfo { origin, ..next.as_image_copy() },
        wgpu::Extent3d { width: rect.size[0], height: rect.size[1], depth_or_array_layers: 1 });
}

fn render_spans(encoder: &mut wgpu::CommandEncoder, pipeline: &wgpu::RenderPipeline,
    target: &wgpu::TextureView, draws: &[(wgpu::BindGroup, RasterRect)]) {
    crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::RenderPass, 1);
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("CS2 native ordered opaque span run"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target, depth_slice: None, resolve_target: None,
            ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
        })], ..Default::default()
    });
    pass.set_pipeline(pipeline);
    for (binding, rect) in draws {
        pass.set_bind_group(0, binding, &[]);
        pass.set_scissor_rect(rect.origin[0], rect.origin[1], rect.size[0], rect.size[1]);
        pass.draw(0..3, 0..1);
    }
}

fn render_triangles(encoder: &mut wgpu::CommandEncoder, pipeline: &wgpu::RenderPipeline,
    binding: &wgpu::BindGroup, target: &wgpu::TextureView, rect: RasterRect,
    vertices: &wgpu::Buffer, range: std::ops::Range<u32>) {
    crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::RenderPass, 1);
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("CS2 hardware perspective triangles"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target, depth_slice: None, resolve_target: None,
            ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
        })], ..Default::default()
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, binding, &[]);
    pass.set_scissor_rect(rect.origin[0], rect.origin[1], rect.size[0], rect.size[1]);
    pass.set_vertex_buffer(0, vertices.slice(..));
    pass.draw(range, 0..1);
}

fn render(encoder: &mut wgpu::CommandEncoder, pipeline: &wgpu::RenderPipeline,
    binding: &wgpu::BindGroup, target: &wgpu::TextureView, rect: RasterRect) {
    render_attachment(encoder, pipeline, binding, target, rect, wgpu::LoadOp::Load);
}

fn render_attachment(encoder: &mut wgpu::CommandEncoder, pipeline: &wgpu::RenderPipeline,
    binding: &wgpu::BindGroup, target: &wgpu::TextureView, rect: RasterRect, load: wgpu::LoadOp<wgpu::Color>) {
    crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::RenderPass, 1);
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("CS2 native ordered canvas"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target, depth_slice: None, resolve_target: None,
            ops: wgpu::Operations { load, store: wgpu::StoreOp::Store },
        })], ..Default::default()
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, binding, &[]);
    pass.set_scissor_rect(rect.origin[0], rect.origin[1], rect.size[0], rect.size[1]);
    pass.draw(0..3, 0..1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use cs2_renderer::{BlendMode, CanvasReadback};

    #[test]
    fn full_copy_reset_requires_the_first_operation_to_cover_the_whole_canvas() -> anyhow::Result<()> {
        let size = [8, 6];
        let copy = RasterJob { rect: RasterRect { origin: [0; 2], size }, source: None,
            atlas: None, operation: Draw::Copy { source_origin: [3, 2] } };
        assert!(starts_with_full_copy(size, &[copy]));
        let partial = RasterJob { rect: RasterRect { origin: [0; 2], size: [7, 6] }, ..copy };
        let shifted = RasterJob { rect: RasterRect { origin: [1, 0], size }, ..copy };
        let blend = RasterJob { operation: Draw::PlaneSpan { source_origin: [0; 2], opacity: 255,
            blend: BlendMode::SourceOver }, ..copy };
        assert!(!starts_with_full_copy(size, &[partial]));
        assert!(!starts_with_full_copy(size, &[shifted]));
        assert!(!starts_with_full_copy(size, &[blend]));
        assert!(!starts_with_full_copy(size, &[partial, copy]));
        assert!(!starts_with_full_copy(size, &[]));
        let opaque = RgbaFrame::from_rgba8(8, 6, vec![255; 8 * 6 * 4])?;
        let translucent = opaque.replace_region_rgba(cs2_renderer::Rect::new(7, 5, 1, 1), &[255, 255, 255, 254])?;
        let span = RasterJob { source: Some(&opaque), ..blend };
        assert!(starts_with_full_copy(size, &[span]));
        assert!(!starts_with_full_copy(size, &[RasterJob { source: Some(&translucent), ..span }]));
        let shifted_span = RasterJob { operation: Draw::ImageSpan { source_origin: [1, 0], opacity: 255 }, ..span };
        assert!(!starts_with_full_copy(size, &[shifted_span]));
        Ok(())
    }

    #[test]
    fn source_layer_slots_respect_dimensions_and_all_published_leases() {
        let sprite = Arc::new(());
        let old_frame = sprite.clone();
        let pages = [([8, 8], vec![Arc::downgrade(&sprite), Weak::new()]),
            ([16, 8], vec![Weak::new()])];
        let find = |size| free_source_layer(pages.iter().map(|(size, slots)| (*size, slots.as_slice())), size);
        assert_eq!(find([8, 8]), Some((0, 1)));
        assert_eq!(find([16, 8]), Some((1, 0)));
        assert_eq!(find([8, 16]), None);
        drop(sprite);
        assert_eq!(find([8, 8]), Some((0, 1)), "the old published lease still protects layer zero");
        drop(old_frame);
        assert_eq!(find([8, 8]), Some((0, 0)), "release makes exactly that layer reusable");
    }

    #[test]
    fn native_batch_submits_before_releasing_sources_and_stops_at_session_boundaries() {
        let owner = Arc::new(super::super::RasterSessionState::default());
        let other = Arc::new(super::super::RasterSessionState::default());
        let layer = Arc::new(());
        let mut pending = PendingCommands { encoder: Some(17), owner: Some(owner.clone()), mesh: None,
            source_leases: vec![layer.clone()], sampled_targets: Vec::new(), groups: 3 };
        assert!(!pending.boundary(&owner));
        assert!(pending.boundary(&other));
        pending.groups = 128;
        assert!(pending.boundary(&owner));
        let mut submits = 0;
        pending.submit_with(|encoder| {
            assert_eq!(encoder, 17);
            assert_eq!(Arc::strong_count(&layer), 2, "GPU submission still owns every source lease");
            submits += 1;
        });
        assert_eq!(submits, 1);
        assert_eq!(Arc::strong_count(&layer), 1);
        assert!(pending.owner.is_none());
        assert_eq!(pending.groups, 0);
        pending.submit_with(|_| submits += 1);
        assert_eq!(submits, 1, "a repeated CPU/present barrier submits no empty batch");
    }

    #[test]
    fn native_shader_validates_without_a_device() {
        let source = SHADER_SOURCE;
        let module = naga::front::wgsl::parse_str(source).unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty())
            .validate(&module).unwrap();
        let entries: Vec<_> = module.entry_points.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(entries, ["vertex", "seed", "span_fragment_stage", "triangle_vertex_stage",
            "triangle_fragment_stage", "scene_vertex_stage", "scene_fragment_stage", "pose_fragment_stage", "fragment", "pack_frame"]);
    }

    #[test]
    fn native_preflight_rejects_mixed_atlas_or_excessive_arguments_as_one_group() {
        let frame = RgbaFrame::from_rgba8(3, 2, vec![255; 24]).unwrap();
        let ordinary = RasterJob { rect: RasterRect { origin: [1, 1], size: [3, 2] },
            source: Some(&frame), atlas: None,
            operation: Draw::PlaneSpan { source_origin: [0; 2], opacity: 255, blend: BlendMode::SourceOver } };
        let compact = plan([7, 5], &[ordinary], 64, NATIVE_ARGS_ALIGNMENT).unwrap();
        assert_eq!(compact.parameters.len() as u64, NATIVE_ARGS_ALIGNMENT);
        assert!(plan([7, 5], &[ordinary, RasterJob { atlas: Some(None), ..ordinary }], 64, MAX_RASTER_RECORD_BYTES * 2).is_none());
        assert!(plan([7, 5], &[ordinary, ordinary], 64, NATIVE_ARGS_ALIGNMENT).is_none());
        let taps = vec![([0, 0], 255); 30];
        let extended = RasterJob { operation: Draw::EffectSpans { taps: &taps }, ..ordinary };
        let mixed = plan([7, 5], &[ordinary, extended, ordinary], 64, MAX_RASTER_RECORD_BYTES).unwrap();
        assert_eq!(mixed.ranges[1].offset, NATIVE_ARGS_ALIGNMENT);
        assert_eq!(mixed.ranges[1].size, NATIVE_ARGS_ALIGNMENT * 2);
        assert_eq!(mixed.ranges[2].offset, NATIVE_ARGS_ALIGNMENT * 3);
        let taps = vec![([0, 0], 255); 1024];
        assert!(plan([7, 5], &[RasterJob { operation: Draw::EffectSpans { taps: &taps }, ..ordinary }], 64, MAX_RASTER_RECORD_BYTES).is_none());
        assert!(plan([2, 2], &[ordinary], 64, MAX_RASTER_RECORD_BYTES).is_none());
        assert!(plan([7, 5], &[RasterJob { rect: RasterRect { origin: [u32::MAX, 0], size: [2, 1] }, ..ordinary }], 64, MAX_RASTER_RECORD_BYTES).is_none());
    }

    #[test]
    fn native_dirty_texture_repairs_preserve_ordered_overlapping_and_disjoint_draws() {
        let size = [17u32, 11u32];
        let count = (size[0] * size[1]) as usize;
        let seed: Vec<u32> = (0..count as u32).map(|pixel| pixel.wrapping_mul(0x01020307)).collect();
        let mut expected = seed.clone();
        let mut textures = [seed, vec![0xdeadbeef; count]];
        let mut sequence = DirtyTargets::new(size);
        for ordinal in 0..100u32 {
            let origin = [(ordinal * 7) % size[0], (ordinal * 3) % size[1]];
            let rect = RasterRect { origin, size: [1 + ordinal % (size[0] - origin[0]),
                1 + (ordinal * 5) % (size[1] - origin[1])] };
            let indices = |region: RasterRect| (region.origin[1]..region.origin[1] + region.size[1])
                .flat_map(move |y| (region.origin[0]..region.origin[0] + region.size[0])
                    .map(move |x| (y * size[0] + x) as usize));
            if ordinal % 4 == 0 {
                for pixel in indices(rect) {
                    expected[pixel] = ordinal + pixel as u32;
                    textures[sequence.current][pixel] = expected[pixel];
                }
                sequence.overwrite(rect);
                assert_eq!(textures[sequence.current], expected);
                continue;
            }
            let (read, write, repair) = sequence.advance(rect);
            for pixel in indices(repair) { textures[write][pixel] = textures[read][pixel]; }
            for pixel in indices(rect) {
                // Reads previous destination data, making stale/incorrect
                // ping-pong regions observable even when rectangles overlap.
                let compose = |value: u32| value.rotate_left(ordinal % 31).wrapping_add(ordinal + pixel as u32);
                expected[pixel] = compose(expected[pixel]);
                textures[write][pixel] = compose(textures[read][pixel]);
            }
            assert_eq!(textures[sequence.current], expected, "draw {ordinal}");
        }
    }

    #[test]
    fn opaque_runs_keep_draw_order_and_repair_before_following_destination_reads() {
        use cs2_renderer::{Color, blend_into};
        let size = [17, 11];
        let initial: Vec<[u8; 4]> = (0..size[0] * size[1])
            .map(|pixel| [pixel as u8, (pixel * 7) as u8, 41, (pixel * 3) as u8]).collect();
        let mut reference = initial.clone();
        let mut targets = [initial, vec![[0xde, 0xad, 0xbe, 0xef]; (size[0] * size[1]) as usize]];
        let mut sequence = DirtyTargets::new(size);
        let jobs: Vec<_> = (0..96u32).map(|ordinal| {
            let origin = [(ordinal * 7) % size[0], (ordinal * 3) % size[1]];
            let rect = RasterRect { origin, size: [1 + ordinal % (size[0] - origin[0]),
                1 + (ordinal * 5) % (size[1] - origin[1])] };
            let (operation, mode, opaque) = match ordinal % 8 {
                0 | 1 => (Draw::Copy { source_origin: [0; 2] }, None, false),
                2 | 3 => (Draw::PlaneSpan { source_origin: [0; 2], opacity: 255, blend: BlendMode::SourceOver },
                    Some(BlendMode::SourceOver), true),
                4 => (Draw::ImageSpan { source_origin: [0; 2], opacity: 255 }, Some(BlendMode::SourceOver), true),
                5 => (Draw::ImageSpan { source_origin: [0; 2], opacity: 254 }, Some(BlendMode::SourceOver), true),
                6 => (Draw::PlaneSpan { source_origin: [0; 2], opacity: 255, blend: BlendMode::Multiply },
                    Some(BlendMode::Multiply), true),
                _ => (Draw::ImageSpan { source_origin: [0; 2], opacity: 255 }, Some(BlendMode::SourceOver), false),
            };
            let alpha = if opaque { 255 } else { (ordinal * 31) as u8 };
            let alpha = match operation {
                Draw::ImageSpan { opacity, .. } | Draw::PlaneSpan { opacity, .. } =>
                    ((u32::from(alpha) * u32::from(opacity) + 127) / 255) as u8,
                _ => alpha,
            };
            let source = Color::rgba((ordinal * 3) as u8, (ordinal * 5) as u8, (ordinal * 11) as u8, alpha);
            (rect, operation, mode, opaque, source)
        }).collect();
        let indices = |rect: RasterRect| (rect.origin[1]..rect.origin[1] + rect.size[1])
            .flat_map(move |y| (rect.origin[0]..rect.origin[0] + rect.size[0])
                .map(move |x| (y * size[0] + x) as usize));
        let write = |target: &mut [u8; 4], mode, source: Color| {
            if let Some(mode) = mode { blend_into(target, source, mode); }
            else { *target = [source.r, source.g, source.b, source.a]; }
        };
        for &(rect, _, mode, _, source) in &jobs {
            for pixel in indices(rect) { write(&mut reference[pixel], mode, source); }
        }
        let mut index = 0;
        let mut passes = 0;
        while index < jobs.len() {
            let run = overwrite_run_length(jobs[index..].iter()
                .map(|(_, operation, _, opaque, _)| overwrites_destination(operation, *opaque)));
            if run != 0 {
                for &(rect, _, mode, _, source) in &jobs[index..index + run] {
                    for pixel in indices(rect) { write(&mut targets[sequence.current][pixel], mode, source); }
                    sequence.overwrite(rect);
                }
                index += run;
            } else {
                let (rect, _, mode, _, source) = jobs[index];
                let (read, output, dirty) = sequence.advance(rect);
                for pixel in indices(dirty) { targets[output][pixel] = targets[read][pixel]; }
                for pixel in indices(rect) {
                    targets[output][pixel] = targets[read][pixel];
                    write(&mut targets[output][pixel], mode, source);
                }
                index += 1;
            }
            passes += 1;
        }
        assert_eq!(targets[sequence.current], reference);
        assert_eq!(passes, 48, "five consecutive overwrites share one pass in every eight draws");
    }

    #[test]
    fn pose_clipping_and_single_copy_match_full_frame_reference_for_every_blend() {
        use cs2_renderer::{Color, blend_into};
        let modes = [BlendMode::SourceOver, BlendMode::AddSource, BlendMode::AddDestination,
            BlendMode::Multiply, BlendMode::InvertDestination, BlendMode::AddMultiply,
            BlendMode::ListAlphaFromRed, BlendMode::ListAlphaFromGreen,
            BlendMode::ListAlphaFromBlue, BlendMode::ListAlphaFromAlpha];
        let size = [13, 9];
        let source_size = [6, 4];
        let initial: Vec<[u8; 4]> = (0..size[0] * size[1])
            .map(|pixel| [pixel as u8, (pixel * 3) as u8, 217, (pixel * 11) as u8]).collect();
        let source: Vec<_> = (0..source_size[0] * source_size[1])
            .map(|pixel| Color::rgba((pixel * 17) as u8, (pixel * 29) as u8, 251,
                [0, 1, 127, 254, 255][pixel as usize % 5])).collect();
        for (blend, mode) in modes.into_iter().enumerate() {
            for origin in [[-100, -100], [-6, 0], [-5, -3], [-1, 2], [0, 0], [8, 7], [13, 9],
                [i32::MIN, 0], [i32::MAX, i32::MAX]] {
                let sample = |point: [u32; 2]| {
                    let relative: [i64; 2] = std::array::from_fn(|axis| i64::from(point[axis]) - i64::from(origin[axis]));
                    if (0..2).all(|axis| (0..i64::from(source_size[axis])).contains(&relative[axis])) {
                        source[(relative[1] as u32 * source_size[0] + relative[0] as u32) as usize]
                    } else { Color::rgba(0, 0, 0, 0) }
                };
                // Old path: two seed copies followed by a full-frame shader.
                let intermediate = initial.clone();
                let mut reference = intermediate.clone();
                for y in 0..size[1] { for x in 0..size[0] {
                    blend_into(&mut reference[(y * size[0] + x) as usize], sample([x, y]), mode);
                }}
                // Every drawn pixel is overwritten, so only the exterior
                // needs bytes from the original immutable source.
                let mut output = vec![[0xde; 4]; initial.len()];
                if let Some(rect) = pose_region(size, source_size, origin, blend as u32) {
                    for outside in outside_pose(size, rect) {
                        for y in outside.origin[1]..outside.origin[1] + outside.size[1] {
                            let start = (y * size[0] + outside.origin[0]) as usize;
                            let end = start + outside.size[0] as usize;
                            output[start..end].copy_from_slice(&initial[start..end]);
                        }
                    }
                    for y in rect.origin[1]..rect.origin[1] + rect.size[1] {
                        for x in rect.origin[0]..rect.origin[0] + rect.size[0] {
                            let index = (y * size[0] + x) as usize;
                            output[index] = initial[index];
                            blend_into(&mut output[index], sample([x, y]), mode);
                        }
                    }
                    if blend != 0 { assert!(rect == RasterRect { origin: [0; 2], size }); }
                } else {
                    output.copy_from_slice(&initial);
                }
                assert_eq!(output, reference, "blend {blend}, origin {origin:?}");
            }
        }
    }

    #[test]
    fn native_texture_leases_preserve_published_frames_and_bound_retained_pool() {
        use std::cell::Cell;
        struct Texture { size: u32, pixel: Cell<u32> }
        let mut pool = LeasePool::<Texture>::default();
        let mut published = Vec::new();
        for frame in 0..40 {
            let size = if frame < 20 { 7 } else { 11 };
            let target = pool.acquire(TARGET_SLOTS, |texture| texture.size == size,
                || Texture { size, pixel: Cell::new(0) });
            target.pixel.set(frame);
            for (snapshot, value) in &published {
                let snapshot: &Arc<Texture> = snapshot;
                assert_eq!(snapshot.pixel.get(), *value, "published frame was reused");
                assert!(!Arc::ptr_eq(snapshot, &target));
            }
            published.push((target, frame));
            if frame % 3 == 0 && published.len() > 3 { published.remove(0); }
            assert!(pool.slots.len() <= TARGET_SLOTS);
        }
        pool.clear();
        for (snapshot, value) in published { assert_eq!(snapshot.pixel.get(), value); }
    }

    #[test]
    fn eight_live_frame_leases_reuse_targets_after_warmup() {
        use std::{cell::Cell, collections::VecDeque};
        let simulate = |limit| {
            let allocations = Cell::new(0);
            let mut pool = LeasePool::default();
            let mut frames = VecDeque::new();
            for frame in 0..200 {
                if frames.len() == 8 { frames.pop_front(); }
                frames.push_back(pool.acquire(limit, |_: &u32| true, || {
                    allocations.set(allocations.get() + 1);
                    frame
                }));
            }
            (allocations.get(), pool.slots.len())
        };
        assert_eq!(simulate(4), (104, 4));
        assert_eq!(simulate(TARGET_SLOTS), (8, 8));
    }

    #[test]
    fn disjoint_blended_runs_split_at_the_first_dependency() {
        let rect = |x, y| RasterRect { origin: [x, y], size: [4, 4] };
        assert_eq!(disjoint_run_length([rect(0, 0), rect(4, 0), rect(0, 4), rect(2, 2)]), 3);
        assert_eq!(disjoint_run_length([rect(0, 0), rect(2, 2), rect(8, 8)]), 1);
        assert_eq!(disjoint_run_length([]), 0);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn retired_scene_generation_rejects_pending_native_work_and_pack() -> anyhow::Result<()> {
        use super::super::Raster;

        let mut raster = Raster::new()?;
        let commands = raster.native.commands.clone();
        let size = [1, 1];
        raster.native_frame = commands.record(|encoder| {
            Some(raster.native.seed_packed(&raster.device, encoder, size, &raster.target))
        });
        assert!(raster.native_frame.is_some());
        let frame = raster.publish_device_frame(size, false);

        let rejected = commands.record(|encoder| {
            let output = raster.native.seed_packed(&raster.device, encoder, size, &raster.target);
            raster.failed.store(true, Ordering::Relaxed);
            Some(output)
        });
        assert!(rejected.is_none());
        assert!(!commands.flush());
        assert!(commands.record(|_| panic!("retired generation must not encode")).is_none());
        assert!(frame.packed_buffer().is_err());
        assert!(frame.packed.peek().is_none());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn adjacent_native_poses_match_ordered_software_blends_without_copies() -> anyhow::Result<()> {
        use super::super::{Canvas, Raster, TARGET, blend_code, buffer};
        use cs2_renderer::{Color, blend_into};

        let mut raster = Raster::new()?;
        let size = [13, 9];
        let bytes = u64::from(size[0] * size[1] * 4);
        let initial = [41, 101, 161, 121];
        raster.ensure_target_size(bytes);
        raster.queue.write_buffer(&raster.target, 0, &initial.repeat((size[0] * size[1]) as usize));
        let commands = raster.native.commands.clone();
        let seed = commands.record(|encoder| Some(raster.native.seed_packed(&raster.device, encoder, size, &raster.target))).unwrap();

        let pose_size = [6, 4];
        let positions = [[-1, 2], [3, 3], [1, -2], [4, 1]];
        let modes = [BlendMode::SourceOver, BlendMode::ListAlphaFromAlpha,
            BlendMode::AddSource, BlendMode::SourceOver];
        let colors = [Color::rgba(211, 37, 129, 191), Color::rgba(23, 73, 251, 157),
            Color::rgba(31, 177, 15, 127), Color::rgba(57, 203, 99, 85)];
        let buffers: [_; MAX_SCENE_EMOTE_POSES] = std::array::from_fn(|index| {
            let Color { r, g, b, a } = colors[index];
            let pixels = [r, g, b, a].repeat((pose_size[0] * pose_size[1]) as usize);
            let allocation = Arc::new(buffer(&raster.device, pixels.len() as u64, TARGET));
            raster.queue.write_buffer(&allocation, 0, &pixels);
            allocation
        });
        let poses: [_; MAX_SCENE_EMOTE_POSES] = std::array::from_fn(|index| NativePose {
            buffer: &buffers[index], size: pose_size, origin: positions[index], blend: blend_code(modes[index]),
        });
        let (output, details) = crate::perf_detail::HostPerfDetails::capture(false, || {
            commands.record_with_buffers(&buffers, |encoder| raster.native.try_blend_poses(&raster.device,
                encoder, size, &raster.target, Some(&seed), &poses))
        });
        let rows = details.rows(0, 0, 0);
        assert!(rows.contains("render_passes=1 ") && rows.contains("texture_copy_bytes=0 "), "{rows}");
        raster.native_frame = output;
        let mut canvas = Canvas::new(size[0], size[1])?;
        canvas.set_deferred_device_pixels(raster.publish_device_frame(size, false));

        let mut expected = Vec::new();
        for y in 0..size[1] as i32 {
            for x in 0..size[0] as i32 {
                let mut output = initial;
                for (index, [px, py]) in positions.into_iter().enumerate() {
                    let inside = (0..pose_size[0] as i32).contains(&(x - px)) && (0..pose_size[1] as i32).contains(&(y - py));
                    let source = if inside { colors[index] } else { Color::rgba(0, 0, 0, 0) };
                    blend_into(&mut output, source, modes[index]);
                }
                expected.extend(output);
            }
        }
        assert_eq!(canvas.try_pixels()?, expected);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn native_dirty_upload_keeps_pending_and_published_revisions() -> anyhow::Result<()> {
        use super::super::{Canvas, Raster, RasterOutput, device_frame};
        let _deferred = super::super::DeferredSceneReadback::begin();
        let _format = super::super::PackedSceneScope::begin(false);
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let size = [128, 64];
        let rect = RasterRect { origin: [0; 2], size };
        let initial = RgbaFrame::from_rgba8(size[0], size[1], [51, 101, 151, 255].repeat(128 * 64))?;
        let patch = cs2_renderer::Rect { x: 7, y: 9, width: 8, height: 4 };
        let second = initial.replace_region_rgba(patch, &[201, 111, 21, 255].repeat(8 * 4))?;
        let third = second.replace_region_rgba(patch, &[11, 211, 31, 255].repeat(8 * 4))?;
        let mut published: Vec<(Canvas, &RgbaFrame)> = Vec::new();
        for (index, source) in [&initial, &second, &third].into_iter().enumerate() {
            let mut canvas = match published.last() {
                Some((previous, _)) => previous.clone(),
                None => Canvas::new(size[0], size[1])?,
            };
            let (drawn, detail) = crate::perf_detail::HostPerfDetails::capture(false, || {
                raster.draw_jobs(&mut canvas, &[rect], &[RasterJob { rect,
                    source: Some(source), atlas: None, operation: Draw::Copy { source_origin: [0; 2] },
                }], RasterOutput::Canvas, false)
            });
            assert!(drawn?);
            let rows = detail.rows(0, index as u64, 0);
            assert!(rows.contains(&format!("texture_upload_bytes={}",
                if index == 0 { 128 * 64 * 4 } else { 8 * 4 * 4 })), "{rows}");
            assert!(rows.contains("seeds=0 ") && rows.contains("render_passes=1 "),
                "full Copy must skip the old-canvas seed and draw in one pass: {rows}");
            let upload = if index == 0 { 128 * 64 * 4 } else { 256 * 4 };
            assert!(rows.contains(&format!("belt_bytes={} ", NATIVE_ARGS_ALIGNMENT + upload)),
                "only draw arguments and source pixels may upload; no old canvas seed: {rows}");
            assert!(rows.contains(&format!("texture_copy_bytes={} ", if index == 1 { 128 * 64 * 4 } else { 0 })),
                "only the pending source patch may copy, never the replaced destination: {rows}");
            assert!(!rows.contains("gpu_output"), "complete replacement must stay on device: {rows}");
            published.push((canvas, source));
            if index == 1 {
                // This boundary exercises in-place cache revision replacement
                // after the preceding copy-on-write pending-encoder case.
                raster.native.commands.flush();
            }
        }
        for (canvas, source) in published {
            let frame = device_frame(&canvas).expect("native output remains resident");
            let mut pixels = vec![0; source.pixels().len()];
            assert!(frame.read_rgba(&mut pixels));
            assert_eq!(pixels, source.pixels());
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn native_blends_sample_previous_once_then_repair_uninitialized_scratch() -> anyhow::Result<()> {
        use super::super::{Canvas, Raster, RasterOutput, device_frame};
        use cs2_renderer::{Color, blend_into};
        let _deferred = super::super::DeferredSceneReadback::begin();
        let _format = super::super::PackedSceneScope::begin(false);
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let size = [24, 16];
        let bounds = RasterRect { origin: [0; 2], size };
        let mut expected = [41, 101, 161, 121].repeat(24 * 16);
        let seed = RgbaFrame::from_rgba8(size[0], size[1], expected.clone())?;
        let mut canvas = Canvas::new(size[0], size[1])?;
        assert!(raster.draw_jobs(&mut canvas, &[bounds], &[RasterJob {
            rect: bounds, source: Some(&seed), atlas: None, operation: Draw::Copy { source_origin: [0; 2] }
        }], RasterOutput::Canvas, false)?);
        let published = canvas.clone();
        let source = RgbaFrame::from_rgba8(4, 4, [211, 37, 129, 191].repeat(16))?;
        for count in [1, 2, 1, 1, 1, 2] {
            let jobs: Vec<_> = [[1, 1], [3, 2]].into_iter().take(count).map(|origin|
                RasterJob { rect: RasterRect { origin, size: [4, 4] }, source: Some(&source), atlas: None,
                    operation: Draw::PlaneSpan { source_origin: [0; 2], opacity: 255, blend: BlendMode::SourceOver } }
            ).collect();
            for job in &jobs {
                for y in job.rect.origin[1]..job.rect.origin[1] + 4 {
                    for x in job.rect.origin[0]..job.rect.origin[0] + 4 {
                        blend_into((&mut expected[((y * size[0] + x) * 4) as usize..][..4]).try_into()?,
                            Color::rgba(211, 37, 129, 191), BlendMode::SourceOver);
                    }
                }
            }
            let (drawn, details) = crate::perf_detail::HostPerfDetails::capture(false, ||
                raster.draw_jobs(&mut canvas, &[bounds], &jobs, RasterOutput::Canvas, false));
            assert!(drawn?);
            let rows = details.rows(0, 0, 0);
            assert!(rows.contains(&format!("texture_copy_bytes={} ", count * expected.len())), "{rows}");
        }
        let mut actual = vec![0; expected.len()];
        assert!(device_frame(&canvas).expect("native blend").read_rgba(&mut actual));
        assert_eq!(actual, expected);
        assert!(device_frame(&published).expect("immutable seed").read_rgba(&mut actual));
        assert_eq!(actual, seed.pixels());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn disjoint_native_blends_share_one_pass_with_exact_pixels() -> anyhow::Result<()> {
        use super::super::{Canvas, Raster, RasterOutput, device_frame};
        let _deferred = super::super::DeferredSceneReadback::begin();
        use cs2_renderer::{Color, blend_into};
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let source = RgbaFrame::from_rgba8(4, 4, [211, 37, 129, 191].repeat(16))?;
        let size = [24, 16];
        let full = RasterRect { origin: [0; 2], size };
        for blend in [BlendMode::SourceOver, BlendMode::AddSource, BlendMode::AddDestination,
            BlendMode::Multiply, BlendMode::InvertDestination, BlendMode::AddMultiply,
            BlendMode::ListAlphaFromRed, BlendMode::ListAlphaFromGreen,
            BlendMode::ListAlphaFromBlue, BlendMode::ListAlphaFromAlpha] {
            let mut canvas = Canvas::from_rgba8(size[0], size[1], [41, 101, 161, 121].repeat(24 * 16))?;
            let mut expected = canvas.pixels().to_vec();
            let jobs: Vec<_> = [[1, 1], [9, 1], [1, 9], [9, 9]].into_iter().map(|origin| {
                RasterJob { rect: RasterRect { origin, size: [4, 4] }, source: Some(&source), atlas: None,
                    operation: Draw::PlaneSpan { source_origin: [0; 2], opacity: 173, blend } }
            }).collect();
            for job in &jobs { for y in job.rect.origin[1]..job.rect.origin[1] + 4 {
                for x in job.rect.origin[0]..job.rect.origin[0] + 4 {
                    blend_into((&mut expected[((y * size[0] + x) * 4) as usize..][..4]).try_into()?,
                        Color::rgba(211, 37, 129, (191u32 * 173 / 255) as u8), blend);
                }
            }}
            let (drawn, detail) = crate::perf_detail::HostPerfDetails::capture(false, ||
                raster.draw_jobs(&mut canvas, &[full], &jobs, RasterOutput::Canvas, false));
            assert!(drawn?);
            let rows = detail.rows(0, 0, 0);
            assert!(rows.contains("render_passes=2 "), "one seed and one blended pass: {rows}");
            let mut actual = vec![0; expected.len()];
            assert!(device_frame(&canvas).expect("native output").read_rgba(&mut actual));
            assert_eq!(actual, expected);
        }
        Ok(())
    }

    #[test]
    fn native_triangle_preflight_retains_unsafe_coverage_and_w_in_compatibility_shader() {
        let triangle = [[0., 0., 0., 1., 0., 0.], [8., 0., 0., 0.5, 4., 0.], [0., 8., 0., 2., 0., 16.]];
        assert!(hardware_triangles(&[triangle], [8, 8]));
        assert!(positive_triangle(&triangle));
        let mut unsafe_triangle = triangle;
        unsafe_triangle[0][0] = 0.25;
        assert!(!hardware_triangles(&[unsafe_triangle], [8, 8]));
        unsafe_triangle = triangle;
        unsafe_triangle[0][3] = 0.;
        assert!(!hardware_triangles(&[unsafe_triangle], [8, 8]));
        assert!(!hardware_triangles(&[triangle], [4, 4]));
        let mut backface = triangle;
        backface.swap(1, 2);
        assert!(!positive_triangle(&backface));
    }
}
