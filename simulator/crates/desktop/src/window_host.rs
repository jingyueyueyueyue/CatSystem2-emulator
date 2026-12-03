//! Windows event loop, input translation, pickers and presentation adapters.
//! Platform-specific entry points keep the crate's public API through reexports.
use super::*;

#[cfg(windows)]
fn open_window_player(path: &Path) -> Result<HeadlessPlayer> {
    let mut player = HeadlessPlayer::open_window_session(path)
        .with_context(|| format!("open game directory `{}`", path.display()))?;
    player.enable_host_window_requests();
    player.initialize_general_window_host(1)?;
    // Both Windows presenters consume one logical input tick at 60 Hz.
    player.set_host_input_update_rate(60);
    player.set_host_iteration_work_budget(Some(std::time::Duration::from_millis(4)));
    player.enable_host_async_images();
    player.enable_host_emote_pose_jobs();
    player.configure_host_scene_render_jobs()?;
    player.load_startup()?;
    Ok(player)
}

#[cfg(any(windows, test))]
#[derive(Default)]
pub(super) struct WindowDiagnostics {
    checked_events: usize,
}

#[cfg(any(windows, test))]
impl WindowDiagnostics {
    pub(super) fn check_and_limit(&mut self, player: &mut HeadlessPlayer) -> Result<()> {
        const NOT_IMPLEMENTED: &[u8] = b"is not implemented";
        let new_events = &player.events()[self.checked_events..];
        let failure = new_events
            .iter()
            .rev()
            .find(|event| {
                event.kind == "vm-error"
                    || event.kind == "native-call"
                        && event.detail.as_bytes().windows(NOT_IMPLEMENTED.len())
                            .any(|text| text.eq_ignore_ascii_case(NOT_IMPLEMENTED))
            })
            .map(|event| anyhow::anyhow!(
                "runtime reported a failure at frame {}: {} {}",
                event.frame, event.kind, event.detail
            ));
        player.limit_host_diagnostics(10_000, 1_000);
        self.checked_events = player.events().len();
        failure.map_or(Ok(()), Err)
    }
}

#[cfg(windows)]
fn advance_window_frame(
    player: &mut HeadlessPlayer,
    window: &winit::window::Window,
    diagnostics: &mut WindowDiagnostics,
) -> Result<bool> {
    input_history_native::publish(player, window)?;
    let completed = player.advance_host_frame_with_retries(10_000)?;
    diagnostics.check_and_limit(player)?;
    Ok(completed)
}

#[cfg(windows)]
fn update_window_title(window: &winit::window::Window, player: &HeadlessPlayer, last: &mut String) {
    if settings_menu_windows::general_camouflaged(window) {
        last.clear();
    } else if let Some(title) = player.resolved_language_title() {
        if last.as_str() != title {
            window.set_title(title);
            last.clear();
            last.push_str(title);
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Default)]
struct WindowInputState {
    cursor_position: Option<[f64; 2]>,
    ime_enabled: bool,
    ime_preedit: String,
}

#[cfg(windows)]
fn apply_window_pointer_request(
    player: &mut HeadlessPlayer,
    window: &winit::window::Window,
    input: &mut WindowInputState,
    event_loop: &winit::event_loop::ActiveEventLoop,
) -> Result<()> {
    if let Some(image) = player.take_host_cursor_image() {
        if let Some(image) = image {
            let cursor = winit::window::CustomCursor::from_rgba(
                image.rgba, image.width, image.height, image.hotspot[0], image.hotspot[1],
            )?;
            window.set_cursor(event_loop.create_custom_cursor(cursor));
        } else {
            window.set_cursor(winit::window::CursorIcon::Default);
        }
    }
    if let Some(visible) = player.take_host_cursor_visibility_request() {
        window.set_cursor_visible(visible);
    }
    let Some([x, y]) = player.take_host_pointer_request() else { return Ok(()); };
    let size = window.inner_size();
    let [width, height] = player.logical_size();
    let viewport = cs2_renderer::Viewport::new(
        size.width, size.height, width, height, cs2_renderer::ViewportMode::Fit,
    ).map_err(|error| anyhow::anyhow!(error))?;
    let [left, top, _, _] = viewport.destination();
    let [scale_x, scale_y] = viewport.scale();
    let physical = [left + f64::from(x) * scale_x, top + f64::from(y) * scale_y];
    window.set_cursor_position(winit::dpi::PhysicalPosition::new(physical[0], physical[1]))
        .context("apply game pointer position to the window")?;
    input.cursor_position = Some(physical);
    Ok(())
}

#[cfg(windows)]
fn apply_window_control_requests(
    player: &mut HeadlessPlayer, window: &winit::window::Window, fullscreen: &mut bool,
) -> Result<()> {
    if let Some(request) = player.take_host_text_entry() {
        let result = settings_menu_windows::hwnd(window)
            .and_then(|owner| fes_window_windows::show(owner, &request));
        player.finish_host_text_entry(request.id, result);
    }
    settings_menu_windows::apply_general_policy(player, window)?;
    settings_menu_windows::consume_menu_commands(player, window)?;
    while let Some(request) = player.take_host_window_request() {
        match request {
            HostWindowRequest::ToggleFullscreen => {
                *fullscreen = !*fullscreen;
                window.set_fullscreen(if *fullscreen {
                    Some(winit::window::Fullscreen::Borderless(None))
                } else { None });
                player.complete_host_window_request(Some(u32::from(!*fullscreen)))?;
            }
            HostWindowRequest::Minimize => {
                window.set_minimized(true);
                player.complete_host_window_request(None)?;
            }
            HostWindowRequest::Settings => settings_menu_windows::show_settings(player, window)?,
            HostWindowRequest::Menu => settings_menu_windows::install_menu(player, window)?,
            HostWindowRequest::MenuConfirmation => settings_menu_windows::confirm_menu(player, window)?,
            HostWindowRequest::SystemVolume => settings_menu_windows::open_system_volume(player, window)?,
            HostWindowRequest::MenuInfo => settings_menu_windows::show_fes_menu_info(player, window)?,
        }
    }
    Ok(())
}

#[cfg(windows)]
fn handle_window_input(
    input: &mut WindowInputState,
    player: &mut HeadlessPlayer,
    event: &winit::event::WindowEvent,
    window_width: u32,
    window_height: u32,
) -> Result<bool> {
    use winit::event::{ElementState, Ime, MouseScrollDelta, WindowEvent};
    use cs2_runtime::message_object::MessageTextInputEvent;

    match event {
        WindowEvent::CloseRequested => {
            player.apply_host_input(InputEvent::QuitRequested)?;
            return Ok(true);
        }
        WindowEvent::Focused(focused) => {
            if !focused {
                input.ime_preedit.clear();
                input.cursor_position = None;
            }
            player.apply_host_text_input(MessageTextInputEvent::Focus(*focused))?;
        }
        WindowEvent::CursorLeft { .. } => {
            input.cursor_position = None;
        }
        WindowEvent::CursorMoved { position, .. } => {
            input.cursor_position = Some([position.x, position.y]);
            let [logical_width, logical_height] = player.logical_size();
            if let Some(point) =
                map_window_surface_point([position.x, position.y], window_width, window_height,
                    logical_width, logical_height)
            {
                player.apply_host_input(InputEvent::MouseMove {
                    x: point.x,
                    y: point.y,
                })?;
            }
        }
        WindowEvent::MouseInput { state, button, .. } => {
            let Some(button_code) = mouse_button_code(*button) else {
                return Ok(false);
            };
            let key = InputKey::MouseButton(button_code);
            if *state == ElementState::Pressed
                && input.cursor_position.and_then(|position| {
                    let [width, height] = player.logical_size();
                    map_window_surface_point(position, window_width, window_height, width, height)
                }).is_none()
            {
                return Ok(false);
            }
            player.apply_host_input(match state {
                ElementState::Pressed => InputEvent::KeyDown(key),
                ElementState::Released => InputEvent::KeyUp(key),
            })?;
        }
        WindowEvent::MouseWheel { delta, .. } => {
            let delta = match delta {
                MouseScrollDelta::LineDelta(_, y) => (*y * 120.0).round() as i32,
                MouseScrollDelta::PixelDelta(position) => position.y.round() as i32,
            };
            if delta != 0 {
                player
                    .apply_host_input(InputEvent::KeyDown(InputKey::MouseWheel(delta)))?;
            }
        }
        WindowEvent::Ime(Ime::Enabled) => {
            input.ime_enabled = true;
            player.apply_host_text_input(MessageTextInputEvent::ImeEnabled(true))?;
        }
        WindowEvent::Ime(Ime::Disabled) => {
            input.ime_enabled = false;
            input.ime_preedit.clear();
            player.apply_host_text_input(MessageTextInputEvent::ImeEnabled(false))?;
        }
        WindowEvent::Ime(Ime::Preedit(text, cursor)) => {
            input.ime_preedit = text.clone();
            let selection = cursor.map(|(start, end)| -> Result<[u32; 2]> {
                let start = text.get(..start).context("IME start splits its UTF-8 source")?
                    .encode_utf16().count();
                let end = text.get(..end).context("IME end splits its UTF-8 source")?
                    .encode_utf16().count();
                Ok([u32::try_from(start)?, u32::try_from(end)?])
            }).transpose()?;
            player.apply_host_text_input(MessageTextInputEvent::Preedit {
                text: text.clone(), selection,
            })?;
        }
        WindowEvent::Ime(Ime::Commit(text)) => {
            input.ime_preedit.clear();
            if !text.is_empty() {
                player.apply_host_text_input(MessageTextInputEvent::Commit(text.clone()))?;
            }
        }
        WindowEvent::KeyboardInput { event, .. } => {
            if event.state == ElementState::Pressed && !input.ime_enabled
                && let Some(text) = event.text.as_ref()
            {
                let committed = text.chars().filter(|character| !character.is_control()).collect::<String>();
                if !committed.is_empty() {
                    player.apply_host_text_input(MessageTextInputEvent::HardwareText(committed))?;
                }
            }
            let Some(key_code) = window_key_code(&event.logical_key) else {
                return Ok(false);
            };
            player.apply_host_text_key(key_code, event.state == ElementState::Pressed)?;
        }
        _ => {}
    }
    Ok(false)
}

#[cfg(windows)]
fn is_fullscreen_toggle(event: &winit::event::WindowEvent) -> bool {
    use winit::event::{ElementState, WindowEvent};
    use winit::keyboard::{Key, NamedKey};

    matches!(
        event,
        WindowEvent::KeyboardInput { event, .. }
            if event.state == ElementState::Pressed
                && !event.repeat
                && matches!(&event.logical_key, Key::Named(NamedKey::F11))
    )
}

#[cfg(windows)]
fn mouse_button_code(button: winit::event::MouseButton) -> Option<u8> {
    match button {
        winit::event::MouseButton::Left => Some(0),
        winit::event::MouseButton::Right => Some(1),
        winit::event::MouseButton::Middle => Some(2),
        winit::event::MouseButton::Back => Some(3),
        winit::event::MouseButton::Forward => Some(4),
        winit::event::MouseButton::Other(value) => u8::try_from(value).ok(),
    }
}

#[cfg(windows)]
fn window_key_code(key: &winit::keyboard::Key) -> Option<u32> {
    use winit::keyboard::{Key, NamedKey};

    match key {
        Key::Character(text) => text
            .chars()
            .next()
            .map(|character| character.to_ascii_uppercase() as u32),
        Key::Named(key) => match key {
            NamedKey::Backspace => Some(0x08),
            NamedKey::Tab => Some(0x09),
            NamedKey::Enter => Some(0x0d),
            NamedKey::Shift => Some(0x10),
            NamedKey::Control => Some(0x11),
            NamedKey::Alt => Some(0x12),
            NamedKey::Pause => Some(0x13),
            NamedKey::CapsLock => Some(0x14),
            NamedKey::Escape => Some(0x1b),
            NamedKey::Space => Some(0x20),
            NamedKey::PageUp => Some(0x21),
            NamedKey::PageDown => Some(0x22),
            NamedKey::End => Some(0x23),
            NamedKey::Home => Some(0x24),
            NamedKey::ArrowLeft => Some(0x25),
            NamedKey::ArrowUp => Some(0x26),
            NamedKey::ArrowRight => Some(0x27),
            NamedKey::ArrowDown => Some(0x28),
            NamedKey::Insert => Some(0x2d),
            NamedKey::Delete => Some(0x2e),
            NamedKey::F1 => Some(0x70),
            NamedKey::F2 => Some(0x71),
            NamedKey::F3 => Some(0x72),
            NamedKey::F4 => Some(0x73),
            NamedKey::F5 => Some(0x74),
            NamedKey::F6 => Some(0x75),
            NamedKey::F7 => Some(0x76),
            NamedKey::F8 => Some(0x77),
            NamedKey::F9 => Some(0x78),
            NamedKey::F10 => Some(0x79),
            NamedKey::F11 => Some(0x7a),
            NamedKey::F12 => Some(0x7b),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(windows)]
fn arrow_event_code(key: &winit::keyboard::Key) -> Option<u32> {
    use winit::keyboard::{Key, NamedKey};
    match key {
        Key::Named(NamedKey::ArrowUp) => Some(11),
        Key::Named(NamedKey::ArrowDown) => Some(12),
        Key::Named(NamedKey::ArrowLeft) => Some(13),
        Key::Named(NamedKey::ArrowRight) => Some(14),
        _ => None,
    }
}

#[cfg(windows)]
fn arrow_release_event_code(key: &winit::keyboard::Key) -> Option<u32> {
    arrow_event_code(key).map(|event| event + 4)
}

#[cfg(all(windows, feature = "gpu"))]
pub(super) struct WindowGpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pub(super) config: wgpu::SurfaceConfiguration,
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    pipeline: wgpu::RenderPipeline,
    frame_size: [u32; 2],
    uploaded_revision: Option<u64>,
}

#[cfg(all(windows, feature = "gpu"))]
impl WindowGpu {
    pub(super) fn new(window: std::sync::Arc<winit::window::Window>, frame_size: [u32; 2]) -> Result<Self> {
        let [width, height] = frame_size;
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let surface = instance
            .create_surface(Arc::clone(&window))
            .context("create wgpu surface")?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .map_err(|error| anyhow::anyhow!("request wgpu adapter: {error}"))?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("cs2-device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
        }))
        .context("request wgpu device")?;
        let mut config = surface
            .get_default_config(&adapter, window.inner_size().width.max(1), window.inner_size().height.max(1))
            .context("surface has no supported configuration")?;
        let supported = surface.get_capabilities(&adapter).present_modes;
        config.present_mode = match std::env::var("CS2_WINDOW_PRESENT_MODE").as_deref() {
            Ok("no-vsync") => wgpu::PresentMode::AutoNoVsync,
            Ok("fifo") => wgpu::PresentMode::Fifo,
            _ if supported.contains(&wgpu::PresentMode::Mailbox) => wgpu::PresentMode::Mailbox,
            _ => wgpu::PresentMode::Fifo,
        };
        config.desired_maximum_frame_latency = 2;
        surface.configure(&device, &config);

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cs2-frame-texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let texture_view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("cs2-frame-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cs2-frame-layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cs2-frame-bind-group"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&texture_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("cs2-frame-shader"),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(
                r#"
@group(0) @binding(0) var frame_texture: texture_2d<f32>;
@group(0) @binding(1) var frame_sampler: sampler;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
    );
    var uvs = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(1.0, 0.0),
    );
    var output: VertexOutput;
    output.position = vec4<f32>(positions[index], 0.0, 1.0);
    output.uv = uvs[index];
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return textureSample(frame_texture, frame_sampler, input.uv);
}
"#,
            )),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cs2-frame-pipeline-layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cs2-frame-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });
        Ok(Self {
            surface,
            device,
            queue,
            config,
            texture,
            bind_group,
            pipeline,
            frame_size,
            uploaded_revision: None,
        })
    }

    pub(super) fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    pub(super) fn draw(&mut self, rgba: &[u8], revision: u64) -> Result<bool> {
        let [width, height] = self.frame_size;
        if rgba.len() != width as usize * height as usize * 4 {
            bail!("GPU frame pixel count does not match logical canvas dimensions")
        }
        if self.uploaded_revision != Some(revision) {
            self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * width),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            );
            self.uploaded_revision = Some(revision);
        }
        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                self.surface
                    .get_current_texture()
                    .context("reacquire window frame after surface reconfiguration")?
            }
            Err(wgpu::SurfaceError::Timeout) => return Ok(false),
            Err(error) => return Err(anyhow::anyhow!("acquire window frame: {error}")),
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("cs2-frame-encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("cs2-frame-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            let viewport = cs2_renderer::Viewport::new(
                self.config.width, self.config.height, width, height,
                cs2_renderer::ViewportMode::Fit,
            ).map_err(|error| anyhow::anyhow!(error))?;
            let [left, top, view_width, view_height] = viewport.destination();
            pass.set_viewport(left as f32, top as f32, view_width as f32, view_height as f32, 0.0, 1.0);
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..6, 0..1);
        }
        self.queue.submit(Some(encoder.finish()));
        frame.present();
        Ok(true)
    }
}

#[cfg(all(windows, feature = "gpu"))]
pub fn run_windowed(path: impl AsRef<Path>) -> Result<()> {
    use std::time::Instant;
    use winit::application::ApplicationHandler;
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, ControlFlow};
    use winit::window::{Window, WindowAttributes};

    struct WindowApp {
        player: Option<HeadlessPlayer>,
        path: PathBuf,
        presenter: Option<window_media::WindowPresenter>,
        window: Option<Arc<Window>>,
        input: WindowInputState,
        pacer: window_media::WindowPacer,
        diagnostics: WindowDiagnostics,
        applied_title: String,
        fullscreen: bool,
        error: Option<String>,
    }

    impl ApplicationHandler for WindowApp {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            if self.window.is_some() {
                return;
            }
            let player = match open_window_player(&self.path) {
                Ok(player) => player,
                Err(error) => {
                    self.error = Some(format!("{error:#}"));
                    event_loop.exit();
                    return;
                }
            };
            let [width, height] = player.logical_size();
            let title = match player.language_window_title() {
                Ok(title) => title.unwrap_or_else(|| "CatSystem2 Simulator".into()),
                Err(error) => {
                    self.error = Some(format!("resolve window title: {error:#}"));
                    event_loop.exit();
                    return;
                }
            };
            let attributes = WindowAttributes::default()
                .with_title(title)
                .with_inner_size(winit::dpi::LogicalSize::new(f64::from(width), f64::from(height)));
            let window = match event_loop.create_window(attributes) {
                Ok(window) => std::sync::Arc::new(window),
                Err(error) => {
                    self.error = Some(format!("create window: {error}"));
                    event_loop.exit();
                    return;
                }
            };
            let mut renderer = window_renderer::WindowRenderer::new(window.clone());
            let presenter = match window_media::WindowPresenter::start(move |frame| renderer.draw(frame)) {
                Ok(presenter) => presenter,
                Err(error) => {
                    self.error = Some(format!("{error:#}"));
                    event_loop.exit();
                    return;
                }
            };
            window.set_ime_allowed(true);
            self.player = Some(player);
            self.presenter = Some(presenter);
            self.window = Some(window);
        }

        fn window_event(
            &mut self,
            event_loop: &ActiveEventLoop,
            _window_id: winit::window::WindowId,
            event: WindowEvent,
        ) {
            let Some(window) = self.window.as_ref() else {
                return;
            };
            let size = window.inner_size();
            if self.input.ime_enabled {
                if let WindowEvent::CursorMoved { position, .. } = &event {
                    window.set_ime_cursor_area(*position, winit::dpi::PhysicalSize::new(1u32, 24u32));
                }
            }
            if is_fullscreen_toggle(&event) {
                self.fullscreen = !self.fullscreen;
                window.set_fullscreen(if self.fullscreen {
                    Some(winit::window::Fullscreen::Borderless(None))
                } else {
                    None
                });
                if let Some(player) = self.player.as_mut() {
                    player.set_host_windowed_mode(u32::from(!self.fullscreen));
                }
                return;
            }
            if let Some(player) = self.player.as_mut() {
                match handle_window_input(&mut self.input, player, &event, size.width, size.height) {
                    Ok(true) => { event_loop.exit(); return; }
                    Err(error) => {
                        self.error = Some(format!("window input: {error:#}"));
                        event_loop.exit();
                        return;
                    }
                    Ok(false) => {}
                }
            }
            match event {
                WindowEvent::CloseRequested => event_loop.exit(),
                WindowEvent::Focused(_) => {
                    self.pacer.reset(Instant::now());
                    window.request_redraw();
                }
                WindowEvent::Resized(_) => {
                    if let Some(presenter) = &self.presenter { presenter.discard_pending(); }
                    window.request_redraw();
                }
                WindowEvent::RedrawRequested => {
                    if size.width == 0 || size.height == 0 { return; }
                    if Instant::now() < self.pacer.next { return; }
                    if let Some(player) = self.player.as_mut() {
                        let completed = match advance_window_frame(player, window, &mut self.diagnostics) {
                            Ok(true) => { self.pacer.completed(Instant::now()); true }
                            Ok(false) => { self.pacer.retry(Instant::now(),
                                player.frame_in_progress(), player.host_frame_retry_delay_ms()); false }
                            Err(error) => {
                                self.error = Some(format!("{error:#}"));
                                event_loop.exit();
                                return;
                            }
                        };
                        if player.quit_requested() {
                            event_loop.exit();
                            return;
                        }
                        let presentation = (|| -> Result<()> {
                            apply_window_control_requests(player, window, &mut self.fullscreen)?;
                            apply_window_pointer_request(player, window, &mut self.input, event_loop)?;
                            if let Some(presenter) = &self.presenter && completed && !player.fast_forward_preview_skipped() {
                                presenter.publish(window_media::prepare(player))?;
                            }
                            Ok(())
                        })();
                        if let Err(error) = presentation {
                            self.error = Some(format!("present frame: {error:#}"));
                            event_loop.exit();
                            return;
                        }
                        update_window_title(window, player, &mut self.applied_title);
                    }
                }
                _ => {}
            }
        }

        fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
            if let Some(presenter) = &self.presenter && let Err(error) = presenter.check() {
                self.error = Some(format!("present frame: {error:#}"));
                event_loop.exit();
                return;
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.pacer.next));
            if let Some(window) = self.window.as_ref() {
                if Instant::now() >= self.pacer.next {
                    let size = window.inner_size();
                    if size.width == 0 || size.height == 0 {
                        self.pacer.suspend(Instant::now());
                    } else { window.request_redraw(); }
                }
            }
        }
    }

    let event_loop = input_history_native::event_loop()?;
    let mut app = WindowApp {
        player: None,
        path: path.as_ref().to_path_buf(),
        window: None,
        presenter: None,
        input: WindowInputState::default(),
        pacer: window_media::WindowPacer::default(),
        diagnostics: WindowDiagnostics::default(),
        applied_title: String::new(),
        fullscreen: false,
        error: None,
    };
    event_loop
        .run_app(&mut app)
        .context("run Windows event loop")?;
    if let Some(error) = app.error {
        bail!("{error}");
    }
    if let Some(player) = app.player.as_mut()
        && let Err(error) = player.persist_host_configuration()
    {
        eprintln!("save configuration on window close: {error:#}");
    }
    Ok(())
}

#[cfg(all(windows, not(feature = "gpu")))]
pub fn run_windowed(path: impl AsRef<Path>) -> Result<()> {
    use std::time::Instant;
    use winit::application::ApplicationHandler;
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, ControlFlow};
    use winit::window::{Window, WindowAttributes};

    struct WindowApp {
        player: Option<HeadlessPlayer>,
        path: PathBuf,
        presenter: Option<window_media::WindowPresenter>,
        window: Option<Arc<Window>>,
        input: WindowInputState,
        pacer: window_media::WindowPacer,
        diagnostics: WindowDiagnostics,
        applied_title: String,
        fullscreen: bool,
        error: Option<String>,
    }

    impl ApplicationHandler for WindowApp {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            if self.window.is_some() {
                return;
            }
            let player = match open_window_player(&self.path) {
                Ok(player) => player,
                Err(error) => {
                    self.error = Some(format!("{error:#}"));
                    event_loop.exit();
                    return;
                }
            };
            let [width, height] = player.logical_size();
            let title = match player.language_window_title() {
                Ok(title) => title.unwrap_or_else(|| "CatSystem2 Simulator".into()),
                Err(error) => {
                    self.error = Some(format!("resolve window title: {error:#}"));
                    event_loop.exit();
                    return;
                }
            };
            let attributes = WindowAttributes::default()
                .with_title(title)
                .with_inner_size(winit::dpi::LogicalSize::new(f64::from(width), f64::from(height)));
            match event_loop.create_window(attributes) {
                Ok(window) => {
                    let window = Arc::new(window);
                    let mut renderer = window_renderer::WindowRenderer::new(window.clone());
                    let presenter = match window_media::WindowPresenter::start(move |frame| renderer.draw(frame)) {
                        Ok(presenter) => presenter,
                        Err(error) => {
                            self.error = Some(format!("{error:#}"));
                            event_loop.exit();
                            return;
                        }
                    };
                    window.set_ime_allowed(true);
                    self.presenter = Some(presenter);
                    self.window = Some(window);
                    self.player = Some(player);
                }
                Err(error) => {
                    self.error = Some(format!("create window: {error}"));
                    event_loop.exit();
                }
            }
        }

        fn window_event(
            &mut self,
            event_loop: &ActiveEventLoop,
            _window_id: winit::window::WindowId,
            event: WindowEvent,
        ) {
            let Some(window) = self.window.as_ref() else {
                return;
            };
            let size = window.inner_size();
            if self.input.ime_enabled {
                if let WindowEvent::CursorMoved { position, .. } = &event {
                    window.set_ime_cursor_area(*position, winit::dpi::PhysicalSize::new(1u32, 24u32));
                }
            }
            if is_fullscreen_toggle(&event) {
                self.fullscreen = !self.fullscreen;
                window.set_fullscreen(if self.fullscreen {
                    Some(winit::window::Fullscreen::Borderless(None))
                } else {
                    None
                });
                if let Some(player) = self.player.as_mut() {
                    player.set_host_windowed_mode(u32::from(!self.fullscreen));
                }
                return;
            }
            if let Some(player) = self.player.as_mut() {
                match handle_window_input(&mut self.input, player, &event, size.width, size.height) {
                    Ok(true) => { event_loop.exit(); return; }
                    Err(error) => {
                        self.error = Some(format!("window input: {error:#}"));
                        event_loop.exit();
                        return;
                    }
                    Ok(false) => {}
                }
            }
            match event {
                WindowEvent::CloseRequested => event_loop.exit(),
                WindowEvent::Focused(_) => {
                    self.pacer.reset(Instant::now());
                    window.request_redraw();
                }
                WindowEvent::Resized(_) => {
                    if let Some(presenter) = &self.presenter { presenter.discard_pending(); }
                    window.request_redraw();
                }
                WindowEvent::RedrawRequested => {
                    if size.width == 0 || size.height == 0 { return; }
                    if Instant::now() < self.pacer.next { return; }
                    if let Some(player) = self.player.as_mut() {
                        let completed = match advance_window_frame(player, window, &mut self.diagnostics) {
                            Ok(true) => { self.pacer.completed(Instant::now()); true }
                            Ok(false) => { self.pacer.retry(Instant::now(),
                                player.frame_in_progress(), player.host_frame_retry_delay_ms()); false }
                            Err(error) => {
                                self.error = Some(format!("{error:#}"));
                                event_loop.exit();
                                return;
                            }
                        };
                        if player.quit_requested() {
                            event_loop.exit();
                            return;
                        }
                        let presentation = (|| -> Result<()> {
                            apply_window_control_requests(player, window, &mut self.fullscreen)?;
                            apply_window_pointer_request(player, window, &mut self.input, event_loop)?;
                            if let Some(presenter) = &self.presenter && completed && !player.fast_forward_preview_skipped() {
                                presenter.publish(window_media::prepare(player))?;
                            }
                            Ok(())
                        })();
                        if let Err(error) = presentation {
                            self.error = Some(format!("present frame: {error:#}"));
                            event_loop.exit();
                            return;
                        }
                        update_window_title(window, player, &mut self.applied_title);
                    }
                }
                _ => {}
            }
        }

        fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
            if let Some(presenter) = &self.presenter && let Err(error) = presenter.check() {
                self.error = Some(format!("present frame: {error:#}"));
                event_loop.exit();
                return;
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.pacer.next));
            if let Some(window) = self.window.as_ref() {
                if Instant::now() >= self.pacer.next {
                    let size = window.inner_size();
                    if size.width == 0 || size.height == 0 {
                        self.pacer.suspend(Instant::now());
                    } else { window.request_redraw(); }
                }
            }
        }
    }

    let event_loop = input_history_native::event_loop()?;
    let mut app = WindowApp {
        player: None,
        path: path.as_ref().to_path_buf(),
        window: None,
        presenter: None,
        input: WindowInputState::default(),
        pacer: window_media::WindowPacer::default(),
        diagnostics: WindowDiagnostics::default(),
        applied_title: String::new(),
        fullscreen: false,
        error: None,
    };
    event_loop
        .run_app(&mut app)
        .context("run Windows event loop")?;
    if let Some(error) = app.error {
        bail!("{error}");
    }
    if let Some(player) = app.player.as_mut()
        && let Err(error) = player.persist_host_configuration()
    {
        eprintln!("save configuration on window close: {error:#}");
    }
    Ok(())
}

fn map_window_point(position: [f64; 2], width: u32, height: u32) -> Option<Point> {
    map_window_surface_point(position, width, height, 800, 600)
}

fn map_window_surface_point(
    position: [f64; 2], width: u32, height: u32, logical_width: u32, logical_height: u32,
) -> Option<Point> {
    cs2_renderer::Viewport::new(width, height, logical_width, logical_height,
        cs2_renderer::ViewportMode::Fit).ok()?.map_point(position)
}

pub(super) fn pointer_message(
    event: u32,
    position: Option<[f64; 2]>,
    width: u32,
    height: u32,
) -> Option<[u32; 4]> {
    pointer_message_for_surface(event, position, width, height, [800, 600])
}

fn pointer_message_for_surface(
    event: u32,
    position: Option<[f64; 2]>,
    width: u32,
    height: u32,
    logical_size: [u32; 2],
) -> Option<[u32; 4]> {
    let point = map_window_surface_point(position?, width, height, logical_size[0], logical_size[1])?;
    Some([event, point.x as u32, point.y as u32, 0])
}

#[cfg(all(windows, not(feature = "gpu")))]
pub(super) fn blit_rgba_to_window(
    window: &winit::window::Window, rgba: &[u8], logical_size: [u32; 2], revision: u64,
    converted: &mut window_pixels::BgraFrame,
) -> Result<bool> {
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, ReleaseDC, SRCCOPY,
        StretchDIBits, PatBlt, BLACKNESS,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let size = window.inner_size();
    let [width, height] = logical_size;
    if size.width == 0 || size.height == 0 || width == 0 || height == 0 {
        return Ok(false);
    }
    if rgba.len() != width as usize * height as usize * 4 {
        bail!("frame pixel count does not match logical canvas dimensions")
    }
    let handle = window.window_handle().context("get HWND")?.as_raw();
    let RawWindowHandle::Win32(handle) = handle else {
        bail!("winit did not provide a Win32 HWND")
    };
    let hwnd = handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
    let bgra = converted.prepare(rgba, logical_size, revision).map_err(anyhow::Error::msg)?;
    let bitmap = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: bgra.len() as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [unsafe { std::mem::zeroed() }],
    };
    let viewport = cs2_renderer::Viewport::new(size.width, size.height, width, height,
        cs2_renderer::ViewportMode::Fit).map_err(|error| anyhow::anyhow!(error))?;
    let [left, top, view_width, view_height] = viewport.destination();
    let hdc = unsafe { GetDC(hwnd) };
    if hdc == 0 {
        bail!("GetDC failed")
    }
    let result = unsafe {
        PatBlt(hdc, 0, 0, size.width as i32, size.height as i32, BLACKNESS);
        StretchDIBits(
            hdc,
            left.round() as i32,
            top.round() as i32,
            view_width.round() as i32,
            view_height.round() as i32,
            0,
            0,
            width as i32,
            height as i32,
            bgra.as_ptr().cast(),
            &bitmap,
            DIB_RGB_COLORS,
            SRCCOPY,
        )
    };
    unsafe { ReleaseDC(hwnd, hdc) };
    if result == 0 || result == -1 {
        bail!("StretchDIBits failed")
    }
    Ok(true)
}

#[cfg(windows)]
pub fn select_game_directory() -> Result<Option<PathBuf>> {
    use std::ffi::c_void;
    use std::ptr::null_mut;

    #[repr(C)]
    struct BrowseInfoW {
        hwnd_owner: *mut c_void,
        pidl_root: *mut c_void,
        psz_display_name: *mut u16,
        lpsz_title: *const u16,
        ul_flags: u32,
        lpfn: Option<unsafe extern "system" fn(*mut c_void, u32, isize, isize) -> i32>,
        lparam: isize,
        i_image: i32,
    }

    unsafe extern "system" {
        fn SHBrowseForFolderW(info: *const BrowseInfoW) -> *mut c_void;
        fn SHGetPathFromIDListW(item: *const c_void, path: *mut u16) -> i32;
        fn CoTaskMemFree(value: *const c_void);
    }

    let title: Vec<u16> = "Select a CatSystem2 game directory\0"
        .encode_utf16()
        .collect();
    let mut display_name = [0_u16; 260];
    let info = BrowseInfoW {
        hwnd_owner: null_mut(),
        pidl_root: null_mut(),
        psz_display_name: display_name.as_mut_ptr(),
        lpsz_title: title.as_ptr(),
        ul_flags: 1 | 64,
        lpfn: None,
        lparam: 0,
        i_image: 0,
    };
    let item = unsafe { SHBrowseForFolderW(&info) };
    if item.is_null() {
        return Ok(None);
    }

    let mut path = [0_u16; 32768];
    let success = unsafe { SHGetPathFromIDListW(item.cast(), path.as_mut_ptr()) != 0 };
    unsafe { CoTaskMemFree(item.cast()) };
    if !success {
        bail!("Windows folder picker returned a path that could not be decoded");
    }
    let length = path
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(path.len());
    if length == 0 {
        return Ok(None);
    }
    let path = String::from_utf16(&path[..length]).context("decode Windows folder picker path")?;
    Ok(Some(PathBuf::from(path)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DesktopWindowState {
    pub width: u32,
    pub height: u32,
    pub focused: bool,
    pub fullscreen: bool,
    pub close_requested: bool,
}

pub trait WindowHost {
    fn state(&self) -> DesktopWindowState;
    fn set_title(&mut self, title: &str) -> Result<()>;
    fn set_fullscreen(&mut self, fullscreen: bool) -> Result<()>;
    fn request_redraw(&self) -> Result<()>;
}

#[cfg(windows)]
pub struct WinitWindowHost {
    window: Arc<winit::window::Window>,
    state: DesktopWindowState,
}

#[cfg(windows)]
impl WinitWindowHost {
    pub fn new(window: Arc<winit::window::Window>) -> Self {
        let size = window.inner_size();
        Self {
            window,
            state: DesktopWindowState {
                width: size.width,
                height: size.height,
                focused: true,
                fullscreen: false,
                close_requested: false,
            },
        }
    }

    pub fn window(&self) -> &winit::window::Window {
        &self.window
    }

    pub fn apply_event(&mut self, event: &winit::event::WindowEvent) {
        use winit::event::WindowEvent;
        match event {
            WindowEvent::CloseRequested => self.state.close_requested = true,
            WindowEvent::Focused(focused) => self.state.focused = *focused,
            WindowEvent::Resized(size) => {
                self.state.width = size.width;
                self.state.height = size.height;
            }
            _ => {}
        }
    }
}

#[cfg(windows)]
impl WindowHost for WinitWindowHost {
    fn state(&self) -> DesktopWindowState {
        self.state
    }

    fn set_title(&mut self, title: &str) -> Result<()> {
        self.window.set_title(title);
        Ok(())
    }

    fn set_fullscreen(&mut self, fullscreen: bool) -> Result<()> {
        self.window.set_fullscreen(if fullscreen {
            Some(winit::window::Fullscreen::Borderless(None))
        } else {
            None
        });
        self.state.fullscreen = fullscreen;
        Ok(())
    }

    fn request_redraw(&self) -> Result<()> {
        self.window.request_redraw();
        Ok(())
    }
}

#[cfg(windows)]
pub fn select_media_file(initial_dir: Option<&Path>) -> Result<Option<PathBuf>> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;

    #[repr(C)]
    struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: *mut c_void,
        h_instance: *mut c_void,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: *mut c_void,
        lp_template_name: *const u16,
        pv_reserved: *mut c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }

    #[link(name = "comdlg32")]
    unsafe extern "system" {
        fn GetOpenFileNameW(file_name: *mut OpenFileNameW) -> i32;
    }

    let filter: Vec<u16> =
        "CatSystem2 media\0*.wav;*.ogg;*.mpg;*.mpeg;*.m1v;*.mpv;*.webm\0All files\0*.*\0\0"
            .encode_utf16()
            .collect();
    let title: Vec<u16> = "Select CatSystem2 media\0".encode_utf16().collect();
    let initial = initial_dir
        .map(|path| {
            path.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut selected = vec![0_u16; 32_768];
    let mut dialog = OpenFileNameW {
        l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
        hwnd_owner: null_mut(),
        h_instance: null_mut(),
        lpstr_filter: filter.as_ptr(),
        lpstr_custom_filter: null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: selected.as_mut_ptr(),
        n_max_file: selected.len() as u32,
        lpstr_file_title: null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: if initial.is_empty() {
            std::ptr::null()
        } else {
            initial.as_ptr()
        },
        lpstr_title: title.as_ptr(),
        flags: 0x0000_1000 | 0x0000_0800,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: std::ptr::null(),
        l_cust_data: 0,
        lpfn_hook: null_mut(),
        lp_template_name: std::ptr::null(),
        pv_reserved: null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        return Ok(None);
    }
    let length = selected
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(selected.len());
    if length == 0 {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(
        String::from_utf16(&selected[..length]).context("decode media file path")?,
    )))
}

#[cfg(not(windows))]
pub fn select_game_directory() -> Result<Option<PathBuf>> {
    bail!("the Windows folder picker is only available on Windows")
}

#[cfg(not(windows))]
pub fn select_media_file(_initial_dir: Option<&Path>) -> Result<Option<PathBuf>> {
    bail!("the Windows media file picker is only available on Windows")
}

#[cfg(not(windows))]
pub fn run_windowed(_path: impl AsRef<Path>) -> Result<()> {
    bail!("windowed desktop host is only available on Windows")
}
