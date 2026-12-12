//! Immutable frame descriptions cross this boundary; VM, audio, resource and
//! task owners remain on the logic thread. At most one queued, one in-flight
//! and one completed frame are retained. Replaced queued previews are skipped.
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use cs2_renderer::{Canvas, RgbaFrame, ScenePlane};

use super::{HeadlessPlayer, SceneNode, data_services::DataServices, emote_native, fes_text, message_backend, particle_native,
    particle_render, particle_vm, plane_native, scene_compositor, scene_snapshot::{LegacyLayers, SceneSnapshot}};

struct SceneDraw { depth: f32, command: SceneCommand }

enum SceneCommand {
    Planes(Vec<ScenePlane>),
    Text(fes_text::FesTextProjection),
    Message(message_backend::MessagePlaneSnapshot),
    Particle { snapshot: Arc<particle_vm::ParticleRenderSnapshot>, texture: Option<RgbaFrame>,
        projection: particle_vm::ParticleProjection },
    Emote(emote_native::SceneEmoteFrame),
    Css(super::css_model_render::CssModelDraw),
    Model(super::campanella_canvas::ModelDrawSnapshot),
    JavaScript(super::javascript_native::JavaScriptPlaneDraw),
    Effekseer(super::effekseer_native::EffekseerDraw),
    Kx(super::message_platform::kx_native::KxGeometryDraw),
    Movie(super::movie_plane_render::MoviePlaneDraw),
}

/// Every draw input owns its immutable pixels/geometry and resolved view.
/// Resource pointers are leases, never lookups into a subsequently changed VM.
struct SceneFrameSnapshot {
    frame: u64,
    size: [u32; 2],
    prefix: Option<Vec<scene_compositor::SceneImage>>,
    static_prefix: bool,
    legacy: LegacyLayers,
    commands: Vec<SceneDraw>,
    effects: Option<super::native_tasks::render_tasks::RenderTaskStore>,
    exclusive: Option<super::movie_plane_render::ExclusiveMovieDraw>,
}

fn covered_actor_run(commands: &[SceneDraw], canvas: &Canvas, range: std::ops::Range<f32>) -> usize {
    let count = commands.iter().take_while(|draw|
        range.contains(&draw.depth) && matches!(&draw.command, SceneCommand::Emote(_))).count();
    let Some(cover) = commands.get(count).filter(|draw| range.contains(&draw.depth)) else { return 0; };
    let SceneCommand::Planes(planes) = &cover.command else { return 0; };
    let dimensions = [canvas.width(), canvas.height()];
    let Some(rectangle) = planes.first().and_then(|plane| plane_native::opaque_scene_plane_rect(plane, dimensions))
        else { return 0; };
    if commands[..count].iter().all(|draw| {
        matches!(&draw.command, SceneCommand::Emote(frame) if frame.covered_by(canvas, rectangle))
    }) {
        count
    } else {
        0
    }
}

impl SceneFrameSnapshot {
    fn supports(services: &DataServices, node: &SceneNode) -> bool {
        // Unsupported drawable kinds retain the existing explicit error path.
        matches!(node.kind, 0 | 1 | 2 | 6 | 8 | 11..=13 | 15 | 16 | 32..=34 | 40..=49 | 54 | 55 | 61..=63)
            || services.css_models.owners.contains_key(&node.id)
            || services.css_models.utate_models.contains_key(&node.id)
            || services.particle_external.canvases.contains_key(&node.id)
            || services.tasks.javascript.owns_plane(node.id)
            || services.messages.kx.objects.contains_key(&node.id)
            || services.tasks.render.has_owner(node.id)
    }

    fn capture(player: &mut HeadlessPlayer) -> Result<Option<Self>> {
        // The recovered effect callback only repaints 0 <= Z < 1,000,000.
        // Do not advance draw-driven simulations outside that callback range.
        let range = if player.data_services.tasks.render.has_composition() { 0.0..1_000_000.0 }
            else { f32::NEG_INFINITY..f32::INFINITY };
        let prefix_cached = player.image_frame.is_some() || !player.cst_images.is_empty();
        let Some(scene) = SceneSnapshot::capture_supported(player, prefix_cached, Self::supports)?
            else { return Ok(None); };
        if scene.drawables(&range).filter(|drawable| drawable.kind == 54)
            .any(|drawable| !player.data_services.emote.can_capture_scene_task(drawable.id))
        { return Ok(None); }
        let stale_movies = player.movie_host.capture_movie_plane_frame(&player.scene_nodes)?;
        for handle in stale_movies {
            player.movie_playbacks.remove(&handle);
            player.movie_resources.remove(&handle);
        }
        let size = [player.canvas.width(), player.canvas.height()];
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        {
            let actors: Vec<_> = scene.drawables(&range).filter(|drawable| drawable.kind == 54)
                .map(|drawable| &player.scene_nodes[&drawable.id]).collect();
            if !actors.is_empty() {
                player.data_services.emote.prepare_scene_tasks(actors, size)?;
            }
        }
        let mut graphics = player.scene_compositor.take_graphics_snapshot(&player.graphics_canvas);
        let mut commands = Vec::new();
        let effects = player.data_services.tasks.render.has_composition()
            .then(|| player.data_services.tasks.render.clone());
        if effects.is_some() && (player.image_frame.is_some()
            || player.cst.is_some() || !player.cst_images.is_empty())
        { anyhow::bail!("render effect needs the legacy scene's actual drawable depth bindings"); }
        let (drawables, text, legacy) = scene.into_parts();
        let mut text = text.into_iter().filter(|layer| range.contains(&(layer.priority as f32))).peekable();
        for drawable in drawables.into_iter().filter(|drawable| range.contains(&drawable.depth)) {
            while let Some(layer) = text.next_if(|layer| (layer.priority as f32) < drawable.depth) {
                commands.push(SceneDraw { depth: layer.priority as f32, command: SceneCommand::Text(layer) });
            }
            let id = drawable.id;
            if let Some(particle) = player.particles.get(&id).filter(|particle| particle.external_draw == 0) {
                if particle.runner.as_ref().is_none_or(|runner| runner.ordinary_draw_registered())
                    && let Some(snapshot) = &particle.rendered
                {
                    commands.push(SceneDraw { depth: drawable.depth, command: SceneCommand::Particle { snapshot: snapshot.clone(), texture: particle.texture.clone(),
                        projection: particle_native::projection_in(particle.coordinate_group,
                            &player.movie_host.planes.projection, &player.movie_host.planes.cameras) } });
                }
                continue;
            }
            if let Some(draw) = player.data_services.css_models.capture_draw(id, size,
                &player.scan.resources, player.script_encoding)?
            {
                commands.push(SceneDraw { depth: drawable.depth, command: SceneCommand::Css(draw) });
                continue;
            }
            if let Some(draw) = player.data_services.particle_external.capture_draw(id, size, &player.particles)? {
                commands.push(SceneDraw { depth: drawable.depth, command: SceneCommand::Model(draw) });
                continue;
            }
            if player.kx_geometry(id).is_some() {
                let source = scene_compositor::graphics_source(&mut player.graphics_canvas, &mut graphics)?;
                if let Some(draw) = player.capture_kx_geometry(id, source)? {
                    commands.push(SceneDraw { depth: drawable.depth, command: SceneCommand::Kx(draw) });
                    continue;
                }
            }
            let node = &player.scene_nodes[&id];
            if drawable.kind == 54 {
                if let Some(frame) = player.data_services.emote.capture_scene_frame(node, size)? {
                    commands.push(SceneDraw { depth: drawable.depth, command: SceneCommand::Emote(frame) });
                }
                continue;
            }
            if let Some(draw) = player.data_services.effekseer.capture_scene_task(node, size)? {
                commands.push(SceneDraw { depth: drawable.depth, command: SceneCommand::Effekseer(draw) });
                continue;
            }
            if let Some(draw) = player.data_services.tasks.javascript.capture_plane(node) {
                commands.push(SceneDraw { depth: drawable.depth, command: SceneCommand::JavaScript(draw) });
                continue;
            }
            if let Some(draw) = player.movie_host.capture_movie_plane(node, &player.scene_nodes)? {
                commands.push(SceneDraw { depth: drawable.depth, command: SceneCommand::Movie(draw) });
                continue;
            }
            if drawable.kind != 2 { continue; }
            let canvas_source = if player.data_services.planes.state(id)
                .is_some_and(|state| state.shape == plane_native::PlaneShape::Canvas)
            { Some(scene_compositor::graphics_source(&mut player.graphics_canvas, &mut graphics)?) }
            else { None };
            if let Some(plane) = plane_native::capture_scene_plane(node, &player.data_services.planes,
                canvas_source, &player.movie_host.planes.cameras, &player.movie_host.planes.projection)?
            {
                if let Some(SceneDraw { depth, command: SceneCommand::Planes(planes) }) = commands.last_mut()
                    && *depth == drawable.depth
                {
                    planes.push(plane);
                } else {
                    commands.push(SceneDraw { depth: drawable.depth, command: SceneCommand::Planes(vec![plane]) });
                }
            }
        }
        player.scene_compositor.graphics_frame = graphics;
        for layer in text { commands.push(SceneDraw { depth: layer.priority as f32, command: SceneCommand::Text(layer) }); }
        for message in player.capture_message_objects_range(range.start, range.end)? {
            commands.push(SceneDraw { depth: message.node.position[2], command: SceneCommand::Message(message) });
        }
        let static_prefix = prefix_cached && player.scene_nodes.is_empty()
            && (player.cst.is_none() || player.font.is_empty()) && commands.is_empty();
        let exclusive = player.movie_host.capture_exclusive_movie(size)?;
        Ok(Some(Self { frame: player.state.clock.frame, size,
            prefix: prefix_cached.then(|| player.scene_image_prefix()), static_prefix, legacy, commands, effects, exclusive }))
    }

    fn acknowledge(&self, player: &mut HeadlessPlayer, emote_submitted: &[usize]) -> Result<()> {
        for (index, draw) in self.commands.iter().enumerate() {
            match &draw.command {
                SceneCommand::Text(layer) => {
                    player.data_services.fes_text.note_rebellions_novel_composed(layer, self.frame);
                }
                SceneCommand::Emote(frame) => {
                    player.data_services.emote.acknowledge_scene_frame(frame, emote_submitted[index])?;
                }
                _ => {},
            }
        }
        Ok(())
    }
}

struct Completed {
    snapshot: SceneFrameSnapshot,
    canvas: Canvas,
    revision: Option<u64>,
    emote_submitted: Vec<usize>,
    effects: Option<super::native_tasks::render_tasks::RenderTaskStore>,
    movies: Vec<super::movie_plane::MoviePresentation>,
    exclusive: Option<super::movie_plane_render::ExclusiveMovieDrawResult>,
    profile: Option<super::perf_detail::SceneRenderSample>,
    worker_profile: Option<super::HostPerfDetails>,
}

#[derive(Default)]
struct Renderer {
    canvas: Option<Canvas>,
    compositor: scene_compositor::SceneCompositor,
}

impl Renderer {
    fn draw(&mut self, mut snapshot: SceneFrameSnapshot) -> Result<Completed> {
        let _timing = super::measure_host_phase(super::HostPhase::Compose);
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let _format = super::gpu_raster::PackedSceneScope::begin(snapshot.commands.iter().any(|draw|
            matches!(&draw.command, SceneCommand::Css(_) | SceneCommand::Model(_) | SceneCommand::Effekseer(_))));
        if self.canvas.as_ref().is_none_or(|canvas|
            [canvas.width(), canvas.height()] != snapshot.size)
        {
            self.canvas = Some(Canvas::new(snapshot.size[0], snapshot.size[1])?);
            self.compositor = Default::default();
        }
        let canvas = self.canvas.as_mut().unwrap();
        let previous = self.compositor.revision.take();
        let use_device = snapshot.commands.iter().any(|draw| matches!(draw.command, SceneCommand::Emote(_)));
        let inherited_prefix = snapshot.prefix.is_some();
        if let Some(prefix) = snapshot.prefix.take() {
            use scene_compositor::PrefixStorage;
            let storage = if !use_device { PrefixStorage::SharedCpu }
                else if snapshot.legacy.is_empty() { PrefixStorage::Device }
                else { PrefixStorage::SharedCpu };
            let unchanged = self.compositor.compose_prefix(canvas, prefix, snapshot.static_prefix, storage)?;
            if snapshot.static_prefix { self.compositor.record_static(previous, unchanged); }
        } else {
            self.compositor.clear_prefix();
            self.compositor.clear_scene(canvas);
        }
        let mut emote_submitted = if use_device { vec![0usize; snapshot.commands.len()] } else { Vec::new() };
        let mut movies = Vec::new();
        let cache_legacy = snapshot.effects.is_none();
        let mut draw_range = |canvas: &mut Canvas, lower: f32, upper: f32| -> Result<()> {
            if cache_legacy {
                self.compositor.compose_legacy_prefix(canvas, &snapshot.legacy, inherited_prefix, use_device)?;
            } else {
                snapshot.legacy.draw(canvas)?;
            }
            let mut draws = snapshot.commands.iter().enumerate();
            while let Some((index, draw)) = draws.next() {
                if !(lower <= draw.depth && draw.depth < upper) { continue; }
                if cache_legacy && matches!(&draw.command, SceneCommand::Emote(_)) {
                    // An immediately following opaque overwrite proves the
                    // skipped actors cannot affect later scene consumers.
                    let covered = covered_actor_run(&snapshot.commands[index..], canvas, lower..upper);
                    if covered != 0 {
                        if covered > 1 { let _ = draws.nth(covered - 2); }
                        continue;
                    }
                }
                #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                if let SceneCommand::Emote(frame) = &draw.command {
                    let mut frames = [frame; super::gpu_raster::MAX_SCENE_EMOTE_POSES];
                    let mut length = 1;
                    for (entry, next) in frames[1..].iter_mut().zip(&snapshot.commands[index + 1..]) {
                        let SceneCommand::Emote(frame) = &next.command else { break };
                        if !(lower <= next.depth && next.depth < upper) { break; }
                        *entry = frame;
                        length += 1;
                    }
                    if let Some((count, areas)) = emote_native::SceneEmoteFrame::draw_group(canvas, &frames[..length])? {
                        let _ = draws.nth(count - 2);
                        for (submitted, area) in emote_submitted[index..index + count].iter_mut().zip(areas) {
                            *submitted = submitted.saturating_add(area);
                        }
                        continue;
                    }
                }
                match &draw.command {
                    SceneCommand::Planes(planes) => plane_native::draw_scene_planes(canvas, planes)?,
                    SceneCommand::Text(text) => text.draw(canvas)?,
                    SceneCommand::Message(message) => message.draw(canvas)?,
                    SceneCommand::Particle { snapshot, texture, projection } =>
                        particle_render::draw_range_with_projection(canvas, snapshot, texture.as_ref(), projection, lower, upper)?,
                    SceneCommand::Emote(frame) => emote_submitted[index] = emote_submitted[index].saturating_add(frame.draw(canvas)?),
                    SceneCommand::Css(draw) => draw.draw(canvas)?,
                    SceneCommand::Model(draw) => draw.draw(canvas)?,
                    SceneCommand::JavaScript(draw) => draw.draw(canvas)?,
                    SceneCommand::Kx(draw) => draw.draw(canvas)?,
                    SceneCommand::Movie(draw) => {
                        if let Some(receipt) = draw.draw(canvas)? { movies.push(receipt); }
                    }
                    SceneCommand::Effekseer(draw) => draw.draw(canvas)?,
                }
            }
            Ok(())
        };
        let mut effects = snapshot.effects.take();
        if let Some(effects) = &mut effects {
            effects.compose(canvas, &mut draw_range)?;
        } else {
            draw_range(canvas, f32::NEG_INFINITY, f32::INFINITY)?;
        }
        let exclusive = snapshot.exclusive.as_ref().map(|draw| draw.draw(canvas)).transpose()?;
        if exclusive.is_some() { movies.clear(); self.compositor.revision = None; }
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        super::gpu_raster::flush_native_scene_commands();
        Ok(Completed { snapshot, canvas: canvas.share_snapshot(), revision: self.compositor.revision,
            emote_submitted, effects, movies, exclusive, profile: None, worker_profile: None })
    }
}

struct Request { generation: u64, sequence: u64, snapshot: SceneFrameSnapshot,
    queued: Option<std::time::Instant> }
#[derive(Default)]
struct State {
    generation: u64,
    pending: Option<Request>,
    completed: Option<(u64, Result<Completed>)>,
    trim_requested: bool,
    stopped: bool,
    busy: bool,
    active_sequence: Option<u64>,
    replaced_previews: u64,
    #[cfg(test)] gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
}
#[derive(Default)]
struct Mailbox { state: Mutex<State>, wake: Condvar, has_completion: AtomicBool }

impl Mailbox {
    fn complete(&self, state: &mut State, sequence: u64, result: Result<Completed>) -> Option<(u64, Result<Completed>)> {
        let replaced = state.completed.replace((sequence, result));
        self.has_completion.store(true, Ordering::Release);
        replaced
    }
}

pub(super) struct SceneRenderJobs {
    mailbox: Arc<Mailbox>,
    worker: Option<JoinHandle<()>>,
    sequence: u64,
    feedback_pending: bool,
    preview_deadline: Option<std::time::Instant>,
}

/// A back-buffer-dependent native resolves exactly the last descriptor queued
/// before its host invocation. Resolving retains a canvas lease without taking
/// completion receipts away from the logic owner.
pub(super) struct SceneFeedback {
    mailbox: Arc<Mailbox>,
    generation: u64,
    sequence: u64,
}

struct FeedbackReadback { feedback: SceneFeedback, fallback: Canvas, resolved: OnceLock<Canvas> }

impl FeedbackReadback {
    fn canvas(&self) -> Result<&Canvas> {
        if self.resolved.get().is_none() {
            let canvas = self.feedback.resolve()?.unwrap_or_else(|| self.fallback.clone());
            let _ = self.resolved.set(canvas);
        }
        Ok(self.resolved.get().unwrap())
    }
}

/// A GPU consumer resolves the immutable scene lease, rather than asking the
/// CPU readback proxy for bytes. Capture itself remains entirely nonblocking.
pub(super) fn resolve_feedback_canvas(canvas: &Canvas) -> Result<Option<&Canvas>> {
    canvas.device_pixels().and_then(|pixels| pixels.as_any().downcast_ref::<FeedbackReadback>())
        .map(FeedbackReadback::canvas).transpose()
}

impl std::fmt::Debug for FeedbackReadback {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SceneFeedbackReadback").field("generation", &self.feedback.generation)
            .field("sequence", &self.feedback.sequence).finish_non_exhaustive()
    }
}

impl cs2_renderer::CanvasReadback for FeedbackReadback {
    fn read_rgba(&self, output: &mut [u8]) -> bool {
        let canvas = match self.canvas() { Ok(canvas) => canvas, Err(_) => return false };
        let Ok(pixels) = canvas.try_pixels() else { return false; };
        if pixels.len() != output.len() { return false; }
        output.copy_from_slice(pixels);
        true
    }
    fn as_any(&self) -> &dyn std::any::Any { self }
}

impl SceneFeedback {
    pub(super) fn resolve(&self) -> Result<Option<Canvas>> {
        if self.sequence == 0 { return Ok(None); }
        let mut state = self.mailbox.state.lock().unwrap_or_else(|poison| poison.into_inner());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if state.generation != self.generation || state.stopped { return Ok(None); }
            if let Some((sequence, completed)) = &state.completed
                && *sequence >= self.sequence
            {
                return match completed {
                    Ok(completed) => Ok(Some(completed.canvas.clone())),
                    Err(error) => Err(anyhow::anyhow!("exact scene feedback render failed: {error:#}")),
                };
            }
            let outstanding = state.active_sequence.is_some_and(|sequence| sequence <= self.sequence)
                || state.pending.as_ref().is_some_and(|request| request.sequence <= self.sequence);
            if !outstanding {
                // The logic owner already installed the completion before this
                // native. Its ordinary back-buffer reference is authoritative.
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() { anyhow::bail!("exact scene feedback barrier timed out"); }
            state = self.mailbox.wake.wait_timeout(state, remaining)
                .unwrap_or_else(|poison| poison.into_inner()).0;
        }
    }
}

impl SceneRenderJobs {
    #[cfg(test)]
    pub(super) fn test_generation(&self) -> u64 {
        self.mailbox.state.lock().unwrap().generation
    }
    fn new() -> Result<Self> {
        let mailbox = Arc::new(Mailbox::default());
        let shared = mailbox.clone();
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let raster = super::gpu_raster::capture_context();
        let worker = std::thread::Builder::new().name("cs2-scene-render".into()).spawn(move || {
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            super::gpu_raster::install_context(raster);
            let mut renderer = Renderer::default();
            loop {
                let request = {
                    let mut state = shared.state.lock().unwrap_or_else(|poison| poison.into_inner());
                    while state.pending.is_none() && !state.stopped && !state.trim_requested {
                        state = shared.wake.wait(state).unwrap_or_else(|poison| poison.into_inner());
                    }
                    if state.stopped { break; }
                    if std::mem::take(&mut state.trim_requested) {
                        drop(state);
                        renderer = Renderer::default();
                        continue;
                    }
                    state.busy = true;
                    let request = state.pending.take().unwrap();
                    state.active_sequence = Some(request.sequence);
                    request
                };
                #[cfg(test)] {
                    let gate = shared.state.lock().unwrap().gate.take();
                    if let Some((started, release)) = gate { let _ = started.send(()); let _ = release.recv(); }
                }
                #[cfg(all(windows, feature = "gpu-raster"))]
                let _readback = super::gpu_raster::DeferredSceneReadback::begin();
                let source_frame = request.snapshot.frame;
                let commands = request.snapshot.commands.len();
                let started = request.queued.map(|_| std::time::Instant::now());
                let (mut result, worker_profile) = if request.queued.is_some() {
                    let (result, details) = super::HostPerfDetails::capture(false, || renderer.draw(request.snapshot));
                    (result, Some(details))
                } else { (renderer.draw(request.snapshot), None) };
                let mut state = shared.state.lock().unwrap_or_else(|poison| poison.into_inner());
                state.busy = false;
                state.active_sequence = None;
                let retired = if !state.stopped && state.generation == request.generation {
                    if let (Ok(completed), Some(queued), Some(started)) = (&mut result, request.queued, started) {
                        completed.profile = Some(super::perf_detail::SceneRenderSample {
                            frame: source_frame, sequence: request.sequence,
                            queue_age: started.saturating_duration_since(queued), encode_cpu: started.elapsed(),
                            commands, replaced_previews: state.replaced_previews,
                        });
                        completed.worker_profile = worker_profile;
                    }
                    shared.complete(&mut state, request.sequence, result)
                } else { None };
                drop(state);
                shared.wake.notify_all();
                drop(retired);
            }
        }).context("start scene renderer")?;
        Ok(Self { mailbox, worker: Some(worker), sequence: 0, feedback_pending: false, preview_deadline: None })
    }

    fn submit(&mut self, snapshot: SceneFrameSnapshot) {
        self.feedback_pending = snapshot.effects.is_some();
        self.sequence = self.sequence.wrapping_add(1);
        let mut state = self.mailbox.state.lock().unwrap_or_else(|poison| poison.into_inner());
        let generation = state.generation;
        let retired = state.pending.replace(Request { generation, sequence: self.sequence, snapshot,
            queued: super::perf_detail::enabled().then(std::time::Instant::now) });
        if retired.is_some() { state.replaced_previews = state.replaced_previews.saturating_add(1); }
        drop(state);
        self.mailbox.wake.notify_one();
        drop(retired);
    }

    pub(super) fn trim_reusable_frames(&self) {
        let mut state = self.mailbox.state.lock().unwrap_or_else(|poison| poison.into_inner());
        state.trim_requested = true;
        drop(state);
        self.mailbox.wake.notify_all();
    }

    pub(super) fn feedback(&self) -> SceneFeedback {
        let state = self.mailbox.state.lock().unwrap_or_else(|poison| poison.into_inner());
        SceneFeedback { mailbox: self.mailbox.clone(), generation: state.generation, sequence: self.sequence }
    }

    fn has_feedback(&self) -> bool {
        let state = self.mailbox.state.lock().unwrap_or_else(|poison| poison.into_inner());
        state.pending.is_some() || state.busy || state.completed.is_some()
    }

    fn take_completed(&mut self) -> Option<Result<Completed>> {
        if !self.mailbox.has_completion.load(Ordering::Acquire) { return None; }
        let mut state = self.mailbox.state.lock().unwrap_or_else(|poison| poison.into_inner());
        self.mailbox.has_completion.store(false, Ordering::Release);
        state.completed.take().map(|(_, result)| result)
    }

    fn invalidate(&mut self) {
        self.feedback_pending = false;
        self.preview_deadline = None;
        let mut state = self.mailbox.state.lock().unwrap_or_else(|poison| poison.into_inner());
        state.generation = state.generation.wrapping_add(1);
        let retired = (state.pending.take(), state.completed.take());
        self.mailbox.has_completion.store(false, Ordering::Release);
        drop(state);
        self.mailbox.wake.notify_all();
        drop(retired);
    }

    fn flush(&mut self) -> Result<Option<Result<Completed>>> {
        let mut state = self.mailbox.state.lock().unwrap_or_else(|poison| poison.into_inner());
        if state.pending.is_none() && !state.busy && state.completed.is_none() {
            return Ok(None);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while state.pending.is_some() || state.busy {
            if self.worker.as_ref().is_none_or(JoinHandle::is_finished) {
                anyhow::bail!("scene renderer exited before its exact-frame barrier");
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() { anyhow::bail!("scene renderer exact-frame barrier timed out"); }
            state = self.mailbox.wake.wait_timeout(state, remaining)
                .unwrap_or_else(|poison| poison.into_inner()).0;
        }
        self.mailbox.has_completion.store(false, Ordering::Release);
        Ok(state.completed.take().map(|(_, result)| result))
    }
}

impl Drop for SceneRenderJobs {
    fn drop(&mut self) {
        let retired = {
            let mut state = self.mailbox.state.lock().unwrap_or_else(|poison| poison.into_inner());
            state.stopped = true;
            (state.pending.take(), state.completed.take())
        };
        self.mailbox.wake.notify_all();
        drop(retired);
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

impl HeadlessPlayer {
    /// Keep GPU preparation, scene composition and presentation publication in
    /// frame order by default. A worker remains available for explicit host
    /// experiments without putting an extra frame of latency in every game.
    pub fn configure_host_scene_render_jobs(&mut self) -> Result<()> {
        if std::env::var("CS2_ASYNC_RENDER_THREAD").is_ok_and(|value|
            matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on"))
        { self.enable_host_scene_render_jobs()?; }
        Ok(())
    }

    /// Lazily resolves the previous logical frame only for natives that read
    /// its actual pixels. Ordinary dispatch and frame metadata stay nonblocking.
    pub(super) fn scene_feedback_canvas(&mut self) -> Canvas {
        let fallback = self.canvas.share_snapshot();
        let Some(jobs) = self.scene_render_jobs.as_ref().filter(|jobs| jobs.has_feedback())
            else { return fallback; };
        let mut canvas = fallback.clone();
        canvas.set_deferred_device_pixels(Arc::new(FeedbackReadback { feedback: jobs.feedback(), fallback, resolved: OnceLock::new() }));
        canvas
    }

    /// Interactive hosts opt into bounded asynchronous preview composition.
    /// Offline replay and exact capture keep their synchronous execution path.
    pub fn enable_host_scene_render_jobs(&mut self) -> Result<()> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let _gpu_session = super::gpu_raster::enter_context(&self.gpu_context);
        if std::env::var("CS2_ASYNC_RENDER_THREAD").is_ok_and(|value|
            matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off"))
        { return Ok(()); }
        if self.scene_render_jobs.is_none() { self.scene_render_jobs = Some(SceneRenderJobs::new()?); }
        Ok(())
    }

    fn install_completed_scene(&mut self, completed: Result<Completed>) -> Result<bool> {
        match completed {
            Ok(completed) => {
                if let Some(effects) = completed.effects { self.data_services.tasks.render = effects; }
                if let Some(jobs) = &mut self.scene_render_jobs { jobs.feedback_pending = false; }
                self.movie_host.planes.presentations.clear();
                for receipt in completed.movies { self.movie_host.record_movie_presentation(receipt); }
                if let Some(exclusive) = completed.exclusive { self.movie_host.commit_exclusive_movie_draw(exclusive); }
                completed.snapshot.acknowledge(self, &completed.emote_submitted)?;
                if let Some(sample) = completed.profile { super::perf_detail::scene_render(sample); }
                if let Some(sample) = completed.worker_profile {
                    super::perf_detail::scene_worker(completed.snapshot.frame, sample);
                }
                self.canvas = completed.canvas;
                self.scene_compositor.stateless_frame = None;
                self.scene_compositor.revision = completed.revision;
                Ok(true)
            }
            Err(error) => {
                if matches!(error.downcast_ref::<cs2_renderer::RendererError>(),
                    Some(cs2_renderer::RendererError::DeviceReadbackFailed))
                    || matches!(error.downcast_ref::<cs2_runtime::emote::EmoteError>(),
                        Some(cs2_runtime::emote::EmoteError::CanvasReadback | cs2_runtime::emote::EmoteError::DeviceReadback))
                {
                    super::perf_detail::emote_fallback("async_scene_readback_failed");
                    return Ok(false);
                }
                Err(error).context("compose immutable scene on render worker")
            }
        }
    }

    /// Stateful render callbacks feed the following VM frame. Resolve only
    /// these transactions before borrowing mutable host services again.
    pub(super) fn flush_scene_effect_feedback(&mut self) -> Result<()> {
        if self.scene_render_jobs.as_ref().is_some_and(|jobs| jobs.feedback_pending) {
            self.flush_host_scene_render_jobs()?;
            if let Some(jobs) = &mut self.scene_render_jobs { jobs.feedback_pending = false; }
        }
        Ok(())
    }

    pub fn poll_host_scene_render_jobs(&mut self) -> Result<bool> {
        let Some(completed) = self.scene_render_jobs.as_mut()
            .filter(|jobs| jobs.preview_deadline.is_none())
            .and_then(SceneRenderJobs::take_completed)
        else { return Ok(false); };
        self.install_completed_scene(completed)
    }

    pub(super) fn scene_preview_pending(&self) -> bool {
        self.scene_render_jobs.as_ref().is_some_and(|jobs| jobs.preview_deadline.is_some())
    }

    /// Loading/restoring a scene invalidates any prior preview generation.
    pub(super) fn invalidate_host_scene_render_jobs(&mut self) {
        self.scene_compositor.stateless_frame = None;
        self.scene_compositor.revision = None;
        if let Some(jobs) = &mut self.scene_render_jobs { jobs.invalidate(); }
    }

    /// Exact feedback/capture operations may request the most recent queued
    /// logical frame. Ordinary interactive ticks use the nonblocking poll.
    pub(super) fn flush_host_scene_render_jobs(&mut self) -> Result<bool> {
        let Some(mut jobs) = self.scene_render_jobs.take() else { return Ok(false); };
        let result = jobs.flush();
        jobs.preview_deadline = None;
        self.scene_render_jobs = Some(jobs);
        let Some(completed) = result? else { return Ok(false); };
        self.install_completed_scene(completed)
    }

    pub(super) fn render_scene_async(&mut self) -> Result<Option<bool>> {
        let Some(mut jobs) = self.scene_render_jobs.take() else { return Ok(None); };
        let result = (|| {
            if let Some(deadline) = jobs.preview_deadline {
                if let Some(completed) = jobs.take_completed() {
                    jobs.preview_deadline = None;
                    return self.install_completed_scene(completed).map(Some);
                }
                if std::time::Instant::now() >= deadline
                    || jobs.worker.as_ref().is_none_or(JoinHandle::is_finished)
                {
                    anyhow::bail!("scene renderer did not complete the pending preview");
                }
                return Ok(Some(false));
            }
            // A prior descriptor must retire before logic captures GPU-backed
            // poses or feedback for the next one. This also covers a descriptor
            // invalidated by a scene restore while it was already in flight.
            if let Some(frame) = jobs.flush()? { self.install_completed_scene(frame)?; }
            jobs.feedback_pending = false;
            let Some(snapshot) = SceneFrameSnapshot::capture(self)? else {
                // An in-flight old descriptor owns separate output resources;
                // invalidating its generation prevents a later stale publish.
                jobs.invalidate();
                return Ok(None);
            };
            let asynchronous = self.host_work_budget.is_some()
                && self.data_services.frame_capture.enabled == 0
                && snapshot.effects.is_none() && snapshot.exclusive.is_none()
                && self.movie_playbacks.is_empty() && !self.data_services.fast_forward;
            jobs.submit(snapshot);
            if asynchronous {
                #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                self.data_services.emote.finish_scene_pose_jobs();
                jobs.preview_deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
                return Ok(Some(false));
            }
            // `true` means this logical frame has a completed canvas. The host
            // must never publish an older canvas and advance its 60 Hz pacer
            // merely because a request was accepted by the worker.
            let completed = if let Some(frame) = jobs.flush()? {
                self.install_completed_scene(frame)?
            } else { false };
            jobs.feedback_pending = false;
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            self.data_services.emote.finish_scene_pose_jobs();
            Ok(Some(completed))
        })();
        self.scene_render_jobs = Some(jobs);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cs2_renderer::Color;

    struct Scratch(std::path::PathBuf);
    impl Scratch {
        fn new() -> Result<Self> {
            let path = std::env::temp_dir().join(format!("cs2-scene-jobs-{}-{}", std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
            std::fs::create_dir(&path)?;
            Ok(Self(path))
        }
    }
    impl Drop for Scratch { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    fn background(player: &mut HeadlessPlayer, value: u8) -> Result<SceneFrameSnapshot> {
        player.image_frame = Some(RgbaFrame::from_rgba8(player.canvas.width(), player.canvas.height(),
            [value, 5, 9, 255].repeat((player.canvas.width() * player.canvas.height()) as usize))?);
        Ok(SceneFrameSnapshot::capture(player)?.unwrap())
    }

    #[test]
    fn scene_descriptor_retains_pixels_while_logic_resources_change() -> Result<()> {
        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(2, 1)?;
        let snapshot = background(&mut player, 71)?;
        player.image_frame = None;
        player.shared_values.push(123);
        let completed = Renderer::default().draw(snapshot)?;
        assert!(completed.snapshot.prefix.is_none());
        assert_eq!(completed.canvas.pixels(), [71, 5, 9, 255, 71, 5, 9, 255]);
        assert_eq!(player.shared_values[0], 123);
        Ok(())
    }

    #[test]
    fn queued_movie_descriptor_preserves_receipts_until_its_canvas_is_installed() -> Result<()> {
        use crate::movie::{MovieFrame, MovieFramePresenter};
        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(1, 1)?;
        player.movie_host = crate::MpegMovieHost::new(|_| unreachable!());
        let surface = player.movie_host.frame_surface();
        player.movie_host.show_on_window();
        let frame = |value| Arc::new(MovieFrame { width: 1, height: 1, presentation_time: f64::from(value),
            rgba: Arc::from([value, 0, 0, 255]) });
        surface.present(42, frame(1))?;
        let first = Renderer::default().draw(SceneFrameSnapshot::capture(&mut player)?.unwrap())?;
        player.install_completed_scene(Ok(first))?;
        let first_receipt = player.movie_host.scene_movie_presentations()[0].clone();
        assert_eq!(player.canvas.pixel(0, 0)?, Color::rgba(1, 0, 0, 255));
        assert!(player.has_unsubmitted_movie_frame()?);

        surface.present(42, frame(2))?;
        let next = SceneFrameSnapshot::capture(&mut player)?.unwrap();
        let mut jobs = SceneRenderJobs::new()?;
        jobs.submit(next);
        let retained = &player.movie_host.scene_movie_presentations()[0];
        assert_eq!((retained.sequence, retained.time), (first_receipt.sequence, first_receipt.time));
        assert_eq!(player.canvas.pixel(0, 0)?, Color::rgba(1, 0, 0, 255));
        player.acknowledge_movie_frame()?;
        assert!(!player.has_unsubmitted_movie_frame()?);

        let next = jobs.flush()?.unwrap()?;
        player.install_completed_scene(Ok(next))?;
        let installed = &player.movie_host.scene_movie_presentations()[0];
        assert!(installed.sequence > first_receipt.sequence);
        assert_eq!(installed.time, 2.);
        assert_eq!(player.canvas.pixel(0, 0)?, Color::rgba(2, 0, 0, 255));
        assert!(player.has_unsubmitted_movie_frame()?);
        player.acknowledge_movie_frame()?;
        assert!(!player.has_unsubmitted_movie_frame()?);

        player.movie_host.begin_movie_plane_frame(&player.scene_nodes)?;
        assert!(player.movie_host.scene_movie_presentations().is_empty(),
            "synchronous composition must start a fresh receipt set");
        Ok(())
    }

    #[test]
    fn worker_canvas_captures_share_static_pixels_and_preserve_older_revisions() -> Result<()> {
        fn source(snapshot: &SceneFrameSnapshot) -> Result<&RgbaFrame> {
            snapshot.commands.iter().find_map(|draw| match &draw.command {
                SceneCommand::Planes(planes) => planes.iter().find_map(ScenePlane::source),
                _ => None,
            }).context("missing captured canvas plane")
        }

        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(8, 4)?;
        player.graphics_canvas = Canvas::new(8, 4)?;
        player.graphics_canvas.clear(Color::rgb(120, 20, 30));
        let mut node = SceneNode::new(90, 2, 0, "canvas".into());
        player.data_services.planes.initialize_list_plane(&mut node, [8, 4]);
        player.data_services.planes.set_list_plane_visible(&mut node, true);
        player.scene_nodes.insert(90, node);

        let first = SceneFrameSnapshot::capture(&mut player)?.context("first capture")?;
        let repeated = SceneFrameSnapshot::capture(&mut player)?.context("static capture")?;
        let original = source(&first)?.pixel_identity();
        assert!(original.matches(source(&repeated)?));
        player.graphics_canvas.set_pixel(3, 1, Color::rgb(7, 83, 211))?;
        let changed = SceneFrameSnapshot::capture(&mut player)?.context("changed capture")?;
        let stable = SceneFrameSnapshot::capture(&mut player)?.context("second static capture")?;
        assert!(!original.matches(source(&changed)?));
        assert!(source(&changed)?.pixel_identity().matches(source(&stable)?));
        assert_eq!(&source(&first)?.pixels()[44..48], &[120, 20, 30, 255]);
        assert_eq!(&source(&changed)?.pixels()[44..48], &[7, 83, 211, 255]);

        let mut jobs = SceneRenderJobs::new()?;
        jobs.submit(first);
        let old = jobs.flush()?.context("first worker result")??;
        jobs.submit(changed);
        let new = jobs.flush()?.context("changed worker result")??;
        assert_eq!(old.emote_submitted.capacity(), 0);
        assert_eq!(old.canvas.pixel(3, 1)?, Color::rgb(120, 20, 30));
        assert_eq!(new.canvas.pixel(3, 1)?, Color::rgb(7, 83, 211));
        Ok(())
    }

    #[test]
    fn captured_planes_match_synchronous_composition_after_live_geometry_changes() -> Result<()> {
        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(8, 4)?;
        player.graphics_canvas = Canvas::new(8, 4)?;
        player.graphics_canvas.clear(Color::rgb(120, 20, 30));
        let mut lower = super::super::SceneNode::new(90, 2, 0, "canvas".into());
        player.data_services.planes.initialize_list_plane(&mut lower, [4, 4]);
        player.data_services.planes.set_list_plane_visible(&mut lower, true);
        player.scene_nodes.insert(90, lower);
        let mut upper = super::super::SceneNode::new(91, 2, 0, "rectangle".into());
        upper.position[0] = 4.; upper.size = [4., 4.]; upper.color = 0xff00_00ff;
        upper.visible = true; upper.initialized = true;
        player.scene_nodes.insert(91, upper);
        let snapshot = SceneFrameSnapshot::capture(&mut player)?.unwrap();
        player.compose_scene()?;
        let expected = player.canvas.pixels().to_vec();
        player.graphics_canvas.clear(Color::rgb(0, 255, 0));
        player.scene_nodes.get_mut(&91).unwrap().color = 0xffff_ff00;
        player.scene_nodes.get_mut(&91).unwrap().position[0] = 1.;
        let completed = Renderer::default().draw(snapshot)?;
        assert_eq!(completed.canvas.pixels(), expected);
        Ok(())
    }

    #[test]
    fn stateful_composition_on_worker_matches_sync_and_commits_before_next_host_borrow() -> Result<()> {
        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(4, 2)?;
        let mut node = super::super::SceneNode::new(91, 2, 0, "rectangle".into());
        node.position[2] = 100.; node.size = [4., 2.]; node.color = 0xff10_2030;
        node.visible = true; node.initialized = true;
        player.scene_nodes.insert(91, node);
        player.data_services.tasks.render.register(92, 38, Some(&player.canvas), None)?;
        assert!(player.data_services.tasks.render.has_composition());
        let snapshot = SceneFrameSnapshot::capture(&mut player)?.unwrap();
        assert!(snapshot.effects.is_some());
        player.compose_scene()?;
        let expected = player.canvas.try_pixels()?.to_vec();
        let completed = Renderer::default().draw(snapshot)?;
        assert_eq!(completed.canvas.try_pixels()?, expected);
        assert!(completed.effects.is_some());
        player.enable_host_scene_render_jobs()?;
        assert_eq!(player.render_scene_async()?, Some(true));
        assert!(!player.scene_render_jobs.as_ref().unwrap().feedback_pending);
        player.with_host(|host| {
            assert!(host.data_services.tasks.render.has_owner(92));
            Ok(())
        })?;
        assert!(!player.scene_render_jobs.as_ref().unwrap().feedback_pending);
        assert_eq!(player.canvas.try_pixels()?, expected);
        Ok(())
    }

    #[test]
    fn capture_operations_use_worker_then_wait_for_the_exact_output() -> Result<()> {
        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(2, 1)?;
        player.image_frame = Some(RgbaFrame::from_rgba8(2, 1, [14, 25, 36, 255].repeat(2))?);
        player.data_services.frame_capture.enabled = 1;
        player.enable_host_scene_render_jobs()?;
        assert_eq!(player.render_scene_async()?, Some(true));
        assert_eq!(player.canvas.try_pixels()?, [14, 25, 36, 255].repeat(2));
        assert!(!player.scene_render_jobs.as_ref().unwrap().has_feedback());
        Ok(())
    }

    #[test]
    fn interactive_worker_publishes_the_current_frame_without_replacing_previews() -> Result<()> {
        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(2, 1)?;
        player.enable_host_scene_render_jobs()?;
        for value in 1..=8 {
            player.state.clock.frame = u64::from(value);
            player.image_frame = Some(RgbaFrame::from_rgba8(2, 1, [value, 5, 9, 255].repeat(2))?);
            assert_eq!(player.render_scene_async()?, Some(true));
            assert_eq!(player.canvas.try_pixels()?, [value, 5, 9, 255].repeat(2),
                "the frame completion must refer to the current logical image");
            let jobs = player.scene_render_jobs.as_ref().unwrap();
            let state = jobs.mailbox.state.lock().unwrap();
            assert!(!state.busy && state.pending.is_none() && state.completed.is_none());
            assert_eq!(state.replaced_previews, 0);
        }
        Ok(())
    }

    #[test]
    fn renderer_does_not_block_logic_and_replaces_queued_previews() -> Result<()> {
        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(2, 1)?;
        let mut jobs = SceneRenderJobs::new()?;
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        jobs.mailbox.state.lock().unwrap().gate = Some((started_tx, release_rx));
        jobs.submit(background(&mut player, 1)?);
        started_rx.recv_timeout(std::time::Duration::from_secs(5))?;
        // The render worker is held, while the same logic owner can continue
        // mutating live state and replace its pending immutable descriptor.
        player.shared_values.push(456);
        jobs.submit(background(&mut player, 2)?);
        jobs.submit(background(&mut player, 3)?);
        jobs.trim_reusable_frames();
        let feedback = jobs.feedback();
        let fallback = Canvas::new(2, 1)?;
        let mut feedback_canvas = fallback.clone();
        feedback_canvas.set_deferred_device_pixels(Arc::new(FeedbackReadback { feedback, fallback, resolved: OnceLock::new() }));
        assert_eq!(player.shared_values[0], 456);
        assert_eq!(jobs.mailbox.state.lock().unwrap().pending.as_ref().unwrap().sequence, 3);
        release_tx.send(())?;
        assert_eq!(feedback_canvas.try_pixels()?[0], 3);
        // Feedback reads retain the receipt for later main-thread adoption.
        assert_eq!(jobs.take_completed().unwrap()?.canvas.pixels()[0], 3);
        jobs.trim_reusable_frames();
        jobs.submit(background(&mut player, 4)?);
        assert_eq!(jobs.flush()?.unwrap()?.canvas.try_pixels()?[0], 4);
        Ok(())
    }

    #[test]
    fn exact_feedback_reports_render_errors_and_invalidated_views_use_their_fallback() -> Result<()> {
        let mut jobs = SceneRenderJobs::new()?;
        jobs.sequence = 1;
        jobs.mailbox.state.lock().unwrap().completed = Some((1, Err(anyhow::anyhow!("synthetic render failure"))));
        let mut canvas = Canvas::new(1, 1)?;
        let fallback = canvas.share_snapshot();
        canvas.set_deferred_device_pixels(Arc::new(FeedbackReadback { feedback: jobs.feedback(), fallback, resolved: OnceLock::new() }));
        assert!(matches!(canvas.try_pixels(), Err(cs2_renderer::RendererError::DeviceReadbackFailed)));
        let feedback = jobs.feedback();
        jobs.invalidate();
        let mut canvas = Canvas::new(1, 1)?;
        canvas.clear(Color::rgb(45, 67, 89));
        let fallback = canvas.share_snapshot();
        canvas.set_deferred_device_pixels(Arc::new(FeedbackReadback { feedback, fallback, resolved: OnceLock::new() }));
        assert_eq!(canvas.try_pixels()?, [45, 67, 89, 255]);
        Ok(())
    }

    #[test]
    fn feedback_surface_resolves_one_device_lease_without_reading_pixels() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        #[derive(Debug)]
        struct DeviceLease(Arc<AtomicUsize>);
        impl cs2_renderer::CanvasReadback for DeviceLease {
            fn read_rgba(&self, output: &mut [u8]) -> bool {
                self.0.fetch_add(1, Ordering::Relaxed);
                output.copy_from_slice(&[21, 43, 65, 255].repeat(2));
                true
            }
            fn as_any(&self) -> &dyn std::any::Any { self }
        }
        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(2, 1)?;
        let mut completed = Renderer::default().draw(background(&mut player, 7)?)?;
        let reads = Arc::new(AtomicUsize::new(0));
        completed.canvas.set_deferred_device_pixels(Arc::new(DeviceLease(reads.clone())));
        let mut jobs = SceneRenderJobs::new()?;
        jobs.sequence = 7;
        assert!(jobs.mailbox.complete(&mut jobs.mailbox.state.lock().unwrap(), 7, Ok(completed)).is_none());
        let fallback = Canvas::new(2, 1)?;
        let mut proxy = fallback.clone();
        proxy.set_deferred_device_pixels(Arc::new(FeedbackReadback { feedback: jobs.feedback(), fallback,
            resolved: OnceLock::new() }));
        let surface = crate::native_tasks::render_tasks::surface_pass::RenderSurface::from_canvas(proxy);
        assert_eq!(reads.load(Ordering::Relaxed), 0, "capture only retains a lazy view");
        let lease = surface.try_canvas()?.unwrap().device_pixels().unwrap();
        assert!(lease.as_any().is::<DeviceLease>(), "GPU consumers see the actual immutable frame");
        assert_eq!(reads.load(Ordering::Relaxed), 0, "scene resolution must never materialize bytes");
        let _adopted = jobs.take_completed().unwrap()?;
        assert!(surface.try_canvas()?.unwrap().device_pixels().unwrap().as_any().is::<DeviceLease>(),
            "adopting the receipt cannot retarget an already resolved capture");
        assert_eq!(surface.try_frame()?.pixels(), &[21, 43, 65, 255].repeat(2));
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn profiled_worker_completion_retains_its_source_identity_and_queue_metrics() -> Result<()> {
        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(2, 1)?;
        player.state.clock.frame = 73;
        let mut jobs = SceneRenderJobs::new()?;
        let snapshot = background(&mut player, 42)?;
        let (_, submitting) = super::super::HostPerfDetails::capture(false, || jobs.submit(snapshot));
        assert!(!submitting.rows(1, 73, 1).contains("scene_render "));
        player.state.clock.frame = 75;
        let completed = jobs.flush()?.unwrap()?;
        let profile = completed.profile.as_ref().expect("profiled request must retain its worker timing");
        assert_eq!((profile.frame, profile.sequence, profile.commands, profile.replaced_previews), (73, 1, 0, 0));
        let (installed, details) = super::super::HostPerfDetails::capture(false,
            || player.install_completed_scene(Ok(completed)));
        assert!(installed?);
        let rows = details.rows(1, 75, 2);
        assert!(rows.contains("scene_render session=1 frame=75 call=2 source_frame=73 sequence=1 queue_age_us="), "{rows}");
        assert!(rows.contains(" encode_cpu_us=") && rows.contains(" replaced_previews=0"));
        jobs.submit(background(&mut player, 43)?);
        assert!(jobs.flush()?.unwrap()?.profile.is_none(), "normal play must not collect worker timings");
        Ok(())
    }

    #[test]
    fn synchronous_barrier_rejects_an_inflight_old_generation() -> Result<()> {
        let scratch = Scratch::new()?;
        let mut player = HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.canvas = Canvas::new(2, 1)?;
        let mut jobs = SceneRenderJobs::new()?;
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        jobs.mailbox.state.lock().unwrap().gate = Some((started_tx, release_rx));
        jobs.submit(background(&mut player, 11)?);
        started_rx.recv_timeout(std::time::Duration::from_secs(5))?;
        jobs.invalidate();
        release_tx.send(())?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut state = jobs.mailbox.state.lock().unwrap();
        while state.busy {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "old generation did not retire");
            state = jobs.mailbox.wake.wait_timeout(state, remaining).unwrap().0;
        }
        assert!(state.completed.is_none());
        drop(state);
        jobs.submit(background(&mut player, 22)?);
        loop {
            if let Some(completed) = jobs.take_completed() {
                assert_eq!(completed?.canvas.pixels()[0], 22);
                break;
            }
            assert!(std::time::Instant::now() < deadline, "new generation did not finish");
            std::thread::yield_now();
        }
        Ok(())
    }
}
