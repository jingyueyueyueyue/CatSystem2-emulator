//! Windows swapchain presentation on the scene renderer's existing device.
use super::{Canvas, RASTER, device_frame};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

#[derive(Clone)]
pub(crate) struct WindowsPresentationDevice {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    failed: Arc<AtomicBool>,
}

impl WindowsPresentationDevice {
    pub(crate) fn matches(&self, other: &Self) -> bool { Arc::ptr_eq(&self.failed, &other.failed) }
    pub(crate) fn current(canvas: &Canvas) -> Option<Self> {
        if let Some(frame) = device_frame(canvas) {
            return Some(Self { instance: frame.instance.clone(), adapter: frame.adapter.clone(),
                device: frame.device.clone(), queue: frame.queue.clone(), failed: frame.failed.clone() });
        }
        RASTER.with_borrow(|slot| slot.as_ref().map(|raster| Self {
            instance: raster.instance.clone(), adapter: raster.adapter.clone(), device: raster.device.clone(),
            queue: raster.queue.clone(), failed: raster.failed.clone(),
        }))
    }
}

pub(crate) struct WindowsSurface {
    raster: WindowsPresentationDevice,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    unpack: wgpu::ComputePipeline,
    texture: Option<(wgpu::Texture, wgpu::BindGroup, [u32; 2])>,
    sampler: wgpu::Sampler,
    revision: Option<u64>,
    native_bindings: VecDeque<(wgpu::TextureView, wgpu::BindGroup)>,
    native_size: Option<[u32; 2]>,
}

impl WindowsSurface {
    pub(crate) fn matches(&self, raster: &WindowsPresentationDevice) -> bool {
        Arc::ptr_eq(&self.raster.failed, &raster.failed)
    }

    pub(crate) fn new(target: wgpu::SurfaceTarget<'static>, size: [u32; 2], raster: &WindowsPresentationDevice) -> Result<Self> {
        let surface = raster.instance.create_surface(target).context("create shared-device Windows surface")?;
        let mut config = surface.get_default_config(&raster.adapter, size[0].max(1), size[1].max(1))
            .context("scene adapter cannot present to the Windows surface")?;
        let modes = surface.get_capabilities(&raster.adapter).present_modes;
        config.present_mode = match std::env::var("CS2_WINDOW_PRESENT_MODE").as_deref() {
            Ok("no-vsync") => wgpu::PresentMode::AutoNoVsync,
            Ok("fifo") => wgpu::PresentMode::Fifo,
            _ if modes.contains(&wgpu::PresentMode::Mailbox) => wgpu::PresentMode::Mailbox,
            _ => wgpu::PresentMode::Fifo,
        };
        config.desired_maximum_frame_latency = 2;
        let device = &raster.device;
        let validation = super::lock_validation_scope();
        device.push_error_scope(wgpu::ErrorFilter::Validation);
        configure_surface(&surface, device, &config);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("CS2 shared-device Windows presentation"),
            source: wgpu::ShaderSource::Wgsl(include_str!("gpu_windows_present.wgsl").into()),
        });
        let unpack = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("CS2 packed scene to sampled texture"), layout: None, module: &module,
            entry_point: Some("unpack"), compilation_options: Default::default(), cache: None,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("CS2 shared-device swapchain"), layout: None,
            vertex: wgpu::VertexState { module: &module, entry_point: Some("vertex"),
                buffers: &[], compilation_options: Default::default() },
            primitive: Default::default(), depth_stencil: None, multisample: Default::default(),
            fragment: Some(wgpu::FragmentState { module: &module, entry_point: Some("fragment"),
                targets: &[Some(config.format.into())], compilation_options: Default::default() }),
            multiview: None, cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("CS2 presentation linear sampler"),
            min_filter: wgpu::FilterMode::Linear, mag_filter: wgpu::FilterMode::Linear, ..Default::default()
        });
        if let Some(error) = pollster::block_on(device.pop_error_scope()) {
            bail!("configure shared-device Windows presentation: {error}");
        }
        drop(validation);
        Ok(Self { raster: WindowsPresentationDevice {
            instance: raster.instance.clone(), adapter: raster.adapter.clone(), device: device.clone(),
            queue: raster.queue.clone(), failed: raster.failed.clone(),
        }, surface, config, pipeline, unpack, texture: None, sampler, revision: None,
            native_bindings: VecDeque::new(), native_size: None })
    }

    pub(crate) fn draw(&mut self, canvas: &Canvas, surface_size: [u32; 2]) -> Result<bool> {
        if surface_size.contains(&0) || self.raster.failed.load(Ordering::Relaxed) { return Ok(false); }
        let size = [canvas.width(), canvas.height()];
        if size.contains(&0) { return Ok(false); }
        let device = &self.raster.device;
        let queue = &self.raster.queue;
        if surface_size != [self.config.width, self.config.height] {
            [self.config.width, self.config.height] = surface_size;
            configure_surface(&self.surface, device, &self.config);
        }
        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Timeout) => return Ok(false),
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                configure_surface(&self.surface, device, &self.config);
                return Ok(false);
            }
            Err(error) => return Err(error).context("acquire shared-device window frame"),
        };
        let device_pixels = device_frame(canvas).filter(|pixels| Arc::ptr_eq(&pixels.failed, &self.raster.failed));
        if let Some(pixels) = device_pixels { pixels.native_commands.flush(); }
        let native = device_pixels.and_then(|pixels| pixels.native.as_ref()).filter(|native| native.size() == size);
        if native.is_some() && self.native_size != Some(size) {
            self.native_bindings.clear();
            self.native_size = Some(size);
        }
        let native_binding = native.map(|native| {
            if let Some(entry) = self.native_bindings.iter().position(|(view, _)| view == native.view_srgb())
                .and_then(|index| self.native_bindings.remove(index)) {
                let binding = entry.1.clone();
                self.native_bindings.push_back(entry);
                return binding;
            }
            let binding = crate::gpu_raster::profiled_bind_group(&device, &wgpu::BindGroupDescriptor {
                label: Some("CS2 immutable scene texture presentation"), layout: &self.pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(native.view_srgb()) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                ],
            });
            if self.native_bindings.len() >= 16 { self.native_bindings.pop_front(); }
            self.native_bindings.push_back((native.view_srgb().clone(), binding.clone()));
            binding
        });
        if native.is_none() && self.texture.as_ref().is_none_or(|(_, _, old)| *old != size) {
            if size.into_iter().any(|n| n > device.limits().max_texture_dimension_2d) {
                bail!("logical frame exceeds shared-device texture limits");
            }
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::Texture, 1);
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("CS2 shared-device sampled frame"),
                size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
                mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[wgpu::TextureFormat::Rgba8UnormSrgb],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor {
                format: Some(wgpu::TextureFormat::Rgba8UnormSrgb), ..Default::default()
            });
            let binding = crate::gpu_raster::profiled_bind_group(&device, &wgpu::BindGroupDescriptor {
                label: Some("CS2 sampled presentation"), layout: &self.pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                ],
            });
            self.texture = Some((texture, binding, size));
            self.revision = None;
        }
        let mut encoder = crate::gpu_raster::profiled_command_encoder(&device, &Default::default());
        if native.is_none() && self.revision != Some(canvas.content_revision()) {
            let (texture, _, _) = self.texture.as_ref().unwrap();
            if let Some(pixels) = device_pixels {
                let packed = pixels.packed_buffer()?;
                let view = texture.create_view(&Default::default());
                let binding = crate::gpu_raster::profiled_bind_group(&device, &wgpu::BindGroupDescriptor {
                    label: Some("CS2 scene device buffer to texture"), layout: &self.unpack.get_bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry { binding: 2, resource: packed.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&view) },
                    ],
                });
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&self.unpack);
                pass.set_bind_group(0, &binding, &[]);
                pass.dispatch_workgroups(size[0].div_ceil(8), size[1].div_ceil(8), 1);
            } else {
                crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TextureUploadBytes,
                    u64::from(size[0]) * u64::from(size[1]) * 4);
                queue.write_texture(texture.as_image_copy(), canvas.try_pixels()?, wgpu::TexelCopyBufferLayout {
                    offset: 0, bytes_per_row: Some(size[0] * 4), rows_per_image: Some(size[1]),
                }, texture.size());
            }
        }
        let view = frame.texture.create_view(&Default::default());
        {
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::RenderPass, 1);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view, depth_slice: None, resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })], ..Default::default()
            });
            let viewport = cs2_renderer::Viewport::new(surface_size[0], surface_size[1], size[0], size[1],
                cs2_renderer::ViewportMode::Fit)?;
            let [x, y, width, height] = viewport.destination();
            pass.set_viewport(x as f32, y as f32, width as f32, height as f32, 0., 1.);
            pass.set_pipeline(&self.pipeline);
            let binding = native_binding.as_ref().unwrap_or_else(|| &self.texture.as_ref().unwrap().1);
            pass.set_bind_group(0, binding, &[]);
            pass.draw(0..3, 0..1);
        }
        super::submit_gpu_commands(queue, Some(encoder.finish()));
        self.revision = native.is_none().then(|| canvas.content_revision());
        frame.present();
        Ok(true)
    }
}

fn configure_surface(surface: &wgpu::Surface<'_>, device: &wgpu::Device, config: &wgpu::SurfaceConfiguration) {
    // Swapchain reconfiguration waits for idle; exclude concurrent submits.
    let _configuration = super::SURFACE_CONFIGURATION.write().unwrap_or_else(|error| error.into_inner());
    surface.configure(device, config);
}

#[cfg(test)]
mod tests {
    #[test]
    fn shared_device_presentation_shader_validates_without_a_gpu() {
        let module = naga::front::wgsl::parse_str(include_str!("gpu_windows_present.wgsl")).unwrap();
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
            .validate(&module).unwrap();
    }

    #[test]
    fn android_buffer_and_native_texture_shaders_validate_without_a_gpu() {
        let source = include_str!("gpu_raster_present.wgsl");
        let module = naga::front::wgsl::parse_str(source)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
            .validate(&module).unwrap();
        let names: Vec<_> = module.entry_points.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["vertex", "fragment", "fragment_native"]);
    }
}
