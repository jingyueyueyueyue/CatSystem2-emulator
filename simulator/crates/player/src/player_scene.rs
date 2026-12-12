//! Frame scheduling and rendering keep explicit service boundaries.
use super::*;

fn cached_scene_raster_available(canvas: &Canvas) -> bool {
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    if canvas.device_pixels().is_some() {
        return gpu_raster::owns_live_scene_frame(canvas);
    }
    let _ = canvas;
    true
}

impl HeadlessPlayer {
#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    pub(super) fn preflight_scene_emote_poses(&mut self, exact: bool) -> Result<bool> {
        let _timing = measure_host_phase(HostPhase::ComposeEmote);
        self.data_services.emote.preflight_scene_pose_jobs(
            &self.scene_nodes, self.state.clock.frame, exact,
        )
            .context("check interactive E-mote scene dependencies")
    }
pub(super) fn render_scene(&mut self) -> Result<bool> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let _gpu_session = gpu_raster::enter_context(&self.gpu_context);
        if let Some(completed) = self.render_scene_async()? { return Ok(completed); }
        #[cfg(all(windows, feature = "gpu-raster"))]
        let result = if gpu_raster::windows_device_output_requested() {
            let defer = self.data_services.frame_capture.enabled == 0
                && self.movie_playbacks.is_empty()
                && !self.movie_host.frame_surface().displaying_movie()
                && gpu_raster::deferred_scene_readback_enabled();
            let _readback = defer.then(gpu_raster::DeferredSceneReadback::begin);
            self.compose_scene_with_readback_recovery(Self::compose_scene)
        } else {
            self.compose_scene().map(|()| true)
        };
        #[cfg(not(all(windows, feature = "gpu-raster")))]
        let result = self.compose_scene().map(|()| true);
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        self.data_services.emote.finish_scene_pose_jobs();
        result
    }
#[cfg(all(windows, feature = "gpu-raster"))]
    pub(super) fn compose_scene_with_readback_recovery(
        &mut self, compose: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<bool> {
        let (width, height) = self.canvas.dimensions();
        let mut previous = match self.scene_compositor.back_buffer.take()
            .filter(|canvas| canvas.dimensions() == (width, height))
        {
            Some(canvas) => canvas,
            None => Canvas::new(width, height)?,
        };
        if previous.device_pixels().is_some()
            && let Some(retired) = self.scene_compositor.clear_scene(&mut previous)
            && !gpu_raster::window_device_output_enabled()
        {
            self.scene_compositor.readback_scratch.retire(retired);
        }
        std::mem::swap(&mut self.canvas, &mut previous);
        let revision = self.scene_compositor.revision;
        let result = compose(self).and_then(|()| {
            let _timing = measure_host_phase(HostPhase::Compose);
            if !gpu_raster::window_device_output_enabled() {
                self.scene_compositor.readback_scratch.try_pixels(&self.canvas)?;
            }
            Ok(())
        });
        match result {
            Ok(()) => {
                self.scene_compositor.back_buffer = Some(previous);
                Ok(true)
            }
            Err(error) => {
                std::mem::swap(&mut self.canvas, &mut previous);
                self.scene_compositor.back_buffer = Some(previous);
                self.scene_compositor.revision = revision;
                self.movie_host.planes.presentations.clear();
                if matches!(error.downcast_ref::<cs2_renderer::RendererError>(),
                    Some(cs2_renderer::RendererError::DeviceReadbackFailed))
                    || matches!(error.downcast_ref::<cs2_runtime::emote::EmoteError>(),
                        Some(cs2_runtime::emote::EmoteError::CanvasReadback))
                {
                    gpu_raster::discard_scene_plane_output();
                    perf_detail::emote_fallback("scene_readback_failed");
                    gpu_raster::report("scene_preview state=retained reason=readback_failed");
                    return Ok(false);
                }
                Err(error)
            }
        }
    }
pub(super) fn compose_scene(&mut self) -> Result<()> {
        use scene_snapshot::SceneSnapshot;

        let _timing = measure_host_phase(HostPhase::Compose);
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let _format = gpu_raster::PackedSceneScope::begin(self.scene_nodes.values().any(|node|
            node.visible && node.initialized && (node.kind == 61
                || self.data_services.css_models.owners.contains_key(&node.id)
                || self.data_services.css_models.utate_models.contains_key(&node.id)
                || self.data_services.particle_external.canvases.contains_key(&node.id))));
        let previous_revision = self.scene_compositor.revision.take();
        let previous_static = self.scene_compositor.stateless_frame.take();
        let mut stateless_signature = None;
        let mut graphics_snapshot = self.scene_compositor.take_graphics_snapshot(&self.graphics_canvas);
        let stale_movies = self
            .movie_host
            .begin_movie_plane_frame(&self.scene_nodes)
            .context("prepare scene movie planes")?;
        for handle in stale_movies {
            self.movie_playbacks.remove(&handle);
            self.movie_resources.remove(&handle);
        }
        if self.data_services.tasks.render.has_composition() {
            let _timing = measure_host_phase(HostPhase::ComposeTransition);
            self.scene_compositor.clear_prefix();
            if self.image_frame.is_some() || self.cst.is_some() || !self.cst_images.is_empty() {
                bail!("render effect needs the legacy scene's actual drawable depth bindings");
            }
            let mut output = match self.scene_compositor.effect_canvas.take() {
                Some(canvas) if canvas.dimensions() == self.canvas.dimensions() => canvas,
                _ => Canvas::new(self.canvas.width(), self.canvas.height())?,
            };
            output.clear(Color::rgba(0, 0, 0, 255));
            let mut effects = std::mem::take(&mut self.data_services.tasks.render);
            let mut snapshot = None;
            let result = effects.compose(&mut output, &mut |target, lower, upper| {
                if snapshot.is_none() {
                    snapshot = Some(SceneSnapshot::capture(self, false)?);
                }
                let snapshot = snapshot.as_ref().unwrap();
                std::mem::swap(&mut self.canvas, target);
                let result = self.render_scene_depth_range(snapshot, lower..upper, &mut graphics_snapshot, None)
                    .and_then(|()| {
                        #[cfg(all(windows, feature = "gpu-raster"))]
                        if !gpu_raster::DeferredSceneReadback::active() {
                            self.canvas.try_pixels()?;
                        }
                        Ok(())
                    });
                std::mem::swap(&mut self.canvas, target);
                result
            });
            self.data_services.tasks.render = effects;
            result.context("compose render-task feedback and scene depth ranges")?;
            self.scene_compositor.effect_canvas = Some(std::mem::replace(&mut self.canvas, output));
        } else {
            let prefix_cached = self.image_frame.is_some() || !self.cst_images.is_empty();
            let static_prefix = prefix_cached
                && self.scene_nodes.is_empty()
                && (self.cst.is_none() || self.font.is_empty())
                && !fes_text::has_visible_scene_projection(
                    &self.data_services, f32::NEG_INFINITY, f32::INFINITY,
                );
            let prefix = prefix_cached.then(|| self.scene_image_prefix());
            let snapshot = if static_prefix { None } else { Some(SceneSnapshot::capture(self, prefix_cached)?) };
            if let Some(snapshot) = &snapshot {
                stateless_signature = snapshot.stateless_signature(self, prefix.as_deref(), &mut graphics_snapshot)?;
            }
            if previous_revision.is_some()
                && let Some((signature, mut cached)) = previous_static
                && let Some(next) = &stateless_signature
                && cached.dimensions() == self.canvas.dimensions()
                && cached_scene_raster_available(&cached)
                && signature.matches(next)
            {
                for layer in next.text() {
                    self.data_services.fes_text.note_rebellions_novel_composed(layer, self.state.clock.frame);
                }
                self.canvas = cached.share_snapshot();
                self.scene_compositor.stateless_frame = Some((signature, cached));
                self.scene_compositor.revision = previous_revision;
                self.scene_compositor.graphics_frame = graphics_snapshot;
                return Ok(());
            }
            let unchanged = if let Some(layers) = prefix {
                let _timing = measure_host_phase(HostPhase::ComposeLayers);
                use scene_compositor::PrefixStorage;
                let mut storage = PrefixStorage::SharedCpu;
                #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                if self.scene_nodes.values().any(|node| node.visible && node.initialized && node.kind == 54) {
                    storage = if self.cst.is_none() || self.font.is_empty() { PrefixStorage::Device }
                        else { PrefixStorage::SharedCpu };
                }
                self.scene_compositor.compose_prefix(&mut self.canvas, layers, static_prefix, storage)?
            } else {
                self.scene_compositor.clear_prefix();
                self.scene_compositor.clear_scene(&mut self.canvas);
                false
            };
            if static_prefix {
                let movie = self.movie_host.draw_exclusive_movie(&mut self.canvas)
                    .context("compose exclusive movie surface")?;
                if !movie {
                    self.scene_compositor.record_static(previous_revision, unchanged);
                }
                #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                gpu_raster::flush_native_scene_commands();
                return Ok(());
            }
            if let Some(snapshot) = snapshot {
                self.render_scene_depth_range(
                    &snapshot, f32::NEG_INFINITY..f32::INFINITY, &mut graphics_snapshot, Some(prefix_cached),
                )?;
            }
        }
        self.movie_host.draw_exclusive_movie(&mut self.canvas)
            .context("compose exclusive movie surface")?;
        self.scene_compositor.graphics_frame = graphics_snapshot;
        #[cfg(all(feature = "gpu-raster", target_os = "android"))]
        let defer_submit = self.data_services.frame_capture.enabled == 0
            && !self.data_services.tasks.render.has_composition()
            && self.movie_playbacks.is_empty()
            && gpu_raster::can_submit_scene_at_present(&self.canvas);
        #[cfg(all(feature = "gpu-raster", windows))]
        let defer_submit = false;
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        if !defer_submit { gpu_raster::flush_native_scene_commands(); }
        if let Some(signature) = stateless_signature {
            self.scene_compositor.record_static(None, false);
            self.scene_compositor.stateless_frame = Some((signature, self.canvas.share_snapshot()));
        }
        Ok(())
    }
pub(super) fn scene_image_prefix(&self) -> Vec<scene_compositor::SceneImage> {
        use scene_compositor::SceneImage;
        let mut layers: Vec<_> = self.cst_images.iter().flat_map(|(&(kind, bank), images)| {
            images.iter().map(move |image| (image_priority(kind, bank), SceneImage {
                frame: image.image.clone(), position: image.draw_position(), opacity: image.opacity,
            }))
        }).collect();
        layers.sort_by_key(|(priority, _)| *priority);
        self.image_frame.iter().map(|frame| SceneImage {
            frame: frame.clone(), position: Point::new(0, 0), opacity: 255,
        }).chain(layers.into_iter().map(|(_, image)| image)).collect()
    }
/// Draw a normal scene slice into the already selected back/work buffer.
    /// Persistent logical VRAM is sampled separately and never cleared here.
    pub(super) fn render_scene_depth_range(
        &mut self, snapshot: &scene_snapshot::SceneSnapshot,
        range: std::ops::Range<f32>,
        graphics_snapshot: &mut Option<RgbaFrame>,
        legacy_prefix: Option<bool>,
    ) -> Result<()> {
        let nodes = snapshot.drawables(&range);
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let mut emote_batch = if gpu_raster::emote_batch_requested() {
            let candidates: Vec<_> = nodes.clone()
                .filter(|drawable| drawable.kind == 54)
                .map(|drawable| &self.scene_nodes[&drawable.id])
                .collect();
            if candidates.is_empty() {
                None
            } else {
                let _timing = measure_host_phase(HostPhase::ComposeEmote);
                let batch = gpu_raster::begin_emote_batch().context("begin E-mote pose batch")?;
                self.data_services.emote.prepare_scene_tasks(
                    candidates, [self.canvas.width(), self.canvas.height()],
                ).context("prepare batched E-mote poses")?;
                batch.seal();
                Some(batch)
            }
        } else { None };
        if let Some(inherited_prefix) = legacy_prefix {
            let use_device = nodes.clone().any(|drawable| drawable.kind == 54);
            self.scene_compositor.compose_legacy_prefix(&mut self.canvas, snapshot.legacy_layers(), inherited_prefix, use_device)?;
        } else {
            snapshot.draw_legacy_layers(&mut self.canvas)?;
        }
        let mut scene_text = snapshot.text(&range).peekable();
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let (gpu_planes, mut pending_planes) = (gpu_raster::available(), Vec::new());
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let mut pending_emote = Vec::new();
        #[cfg(all(windows, feature = "gpu-raster"))]
        let verify_cpu_input = gpu_raster::windows_device_output_requested();
        #[cfg(all(target_os = "android", feature = "gpu-raster"))]
        let verify_cpu_input = false;
        for drawable in nodes {
            let id = drawable.id;
            let depth = drawable.depth;
            while scene_text.peek().is_some_and(|layer| (layer.priority as f32) < depth) {
                #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                self.flush_scene_emote(&mut pending_emote)?;
                #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                self.flush_plane_group(&mut pending_planes, graphics_snapshot)?;
                let _timing = measure_host_phase(HostPhase::ComposeText);
                let layer = scene_text.next().unwrap();
                layer.draw(&mut self.canvas)?;
                self.data_services.fes_text.note_rebellions_novel_composed(layer, self.state.clock.frame);
            }
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            let (queue_emote, verify_legacy_input) = if gpu_planes || verify_cpu_input {
                let independent = !drawable.foreign_depth
                    && !self.particles.contains_key(&id)
                    && !self.data_services.css_models.owners.contains_key(&id)
                    && !self.data_services.css_models.utate_models.contains_key(&id)
                    && !self.data_services.particle_external.canvases.contains_key(&id)
                    && !self.data_services.tasks.javascript.owns_plane(id)
                    && self.kx_geometry(id).is_none();
                if independent && gpu_planes {
                    if drawable.kind == 2 {
                        self.flush_scene_emote(&mut pending_emote)?;
                        pending_planes.push(id);
                        continue;
                    }
                    if matches!(drawable.kind, 0 | 1 | 6 | 8 | 11..=13 | 15 | 16 | 32..=34 | 40..=49 | 55 | 62 | 63) {
                        continue;
                    }
                }
                let queue_emote = independent && gpu_planes && drawable.kind == 54;
                if !queue_emote { self.flush_scene_emote(&mut pending_emote)?; }
                self.flush_plane_group(&mut pending_planes, graphics_snapshot)?;
                (queue_emote, verify_cpu_input && (!independent || drawable.kind == 61))
            } else { (false, false) };
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            let _scene_draw = gpu_raster::scene_draw_scope(id, drawable.kind);
            if particle_native::draw_ordinary_task(
                id, &mut self.canvas, &self.particles,
                &self.movie_host.planes.projection, &self.movie_host.planes.cameras,
                range.start, range.end,
            )? { continue; }
            if self.data_services.css_models.draw(id, &mut self.canvas, &self.scan.resources, self.script_encoding)? { continue; }
            if self.data_services.particle_external.draw(id, &mut self.canvas, &self.particles)? { continue; }
            // Particles and models can continue a device canvas directly. Their
            // CPU fallbacks request pixels fallibly at the first actual access.
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            if verify_legacy_input { self.canvas.try_pixels()?; }
            if self.kx_geometry(id).is_some() {
                let _timing = measure_host_phase(HostPhase::ComposeKx);
                let source = scene_compositor::graphics_source(&mut self.graphics_canvas, graphics_snapshot)?;
                if self.draw_kx_geometry(id, source).context("compose live KX plane mesh")? {
                    continue;
                }
            }
            let Some(node) = self.scene_nodes.get(&id) else { continue; };
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            if node.kind == 54 && let Some(batch) = emote_batch.take() {
                let _timing = measure_host_phase(HostPhase::ComposeEmote);
                batch.finish().context("finish batched E-mote poses")?;
            }
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            if queue_emote {
                let _timing = measure_host_phase(HostPhase::ComposeEmote);
                let size = [self.canvas.width(), self.canvas.height()];
                if let Some(frame) = self.data_services.emote.take_scene_task_frame(node, size)
                    .context("capture ordered E-mote draw")?
                {
                    pending_emote.push((id, frame));
                    if pending_emote.len() == gpu_raster::MAX_SCENE_EMOTE_POSES {
                        self.flush_scene_emote(&mut pending_emote)?;
                    }
                }
                continue;
            }
            if self.data_services.emote.draw_scene_task(node, &mut self.canvas)
                .context("compose strict E-mote CPU task")?
            {
                continue;
            }
            if self.data_services.effekseer.draw_scene_task(node, &mut self.canvas)
                .context("compose type61 Effekseer CPU sprites")?
            {
                continue;
            }
            if self.data_services.tasks.javascript.render_plane(&mut self.canvas, node)
                .context("compose JavaScript-owned image plane")?
            {
                continue;
            }
            if self
                .movie_host
                .draw_movie_plane(&mut self.canvas, node, &self.scene_nodes)
                .context("draw scene movie plane")?
            {
                continue;
            }
            let phase = if drawable.kind == 2 { HostPhase::ComposePlane } else { HostPhase::ComposeLayers };
            let drew_plane = measure_host_operation(phase, || {
                let canvas_source = if node.kind == 2 && self.data_services.planes.state(id)
                    .is_some_and(|state| state.shape == plane_native::PlaneShape::Canvas)
                {
                    Some(scene_compositor::graphics_source(&mut self.graphics_canvas, graphics_snapshot)?)
                } else { None };
                plane_native::draw_plane_with_view(
                    &mut self.canvas,
                    node,
                    &self.data_services.planes,
                    canvas_source,
                    &self.movie_host.planes.cameras,
                    &self.movie_host.planes.projection,
                )
            })?;
            if drew_plane {
                continue;
            }
            if matches!(node.kind,
                0 | 1 | 6 | 8 | 11..=13 | 15 | 16 | 32..=34 | 40..=49 | 55 | 62 | 63)
            {
                // Script/input/list/text/media owners submit through their
                // actual services. A metadata node is not a color rectangle.
                continue;
            }
            bail!("task {} type {} has no concrete drawable renderer", node.id, node.kind);
        }
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        self.flush_scene_emote(&mut pending_emote)?;
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        if let Some(batch) = emote_batch {
            let _timing = measure_host_phase(HostPhase::ComposeEmote);
            batch.finish().context("finish batched E-mote poses")?;
        }
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        self.flush_plane_group(&mut pending_planes, graphics_snapshot)?;
        let _timing = measure_host_phase(HostPhase::ComposeText);
        for layer in scene_text {
            layer.draw(&mut self.canvas)?;
            self.data_services.fes_text.note_rebellions_novel_composed(layer, self.state.clock.frame);
        }
        self.render_message_objects_range(range.start, range.end).context("compose message object depth range")?;
        Ok(())
    }
#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    fn flush_scene_emote(&mut self, pending: &mut Vec<(u32, cs2_runtime::emote::EmoteRasterFrame)>) -> Result<()> {
        if !pending.is_empty() {
            let _timing = measure_host_phase(HostPhase::ComposeEmote);
            self.data_services.emote.submit_scene_task_group(&mut self.canvas, pending)
                .context("compose adjacent E-mote tasks")?;
        }
        Ok(())
    }
#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    pub(super) fn flush_plane_group(&mut self, pending: &mut Vec<u32>, graphics_snapshot: &mut Option<RgbaFrame>) -> Result<()> {
        if pending.is_empty() { return Ok(()); }
        let _timing = measure_host_phase(HostPhase::ComposePlane);
        let planes = &self.data_services.planes;
        let source = if pending.iter().any(|&id| planes.state(id)
            .is_some_and(|state| state.shape == plane_native::PlaneShape::Canvas))
        {
            Some(scene_compositor::graphics_source(&mut self.graphics_canvas, graphics_snapshot)?)
        } else { None };
        let cameras = &self.movie_host.planes.cameras;
        let projection = &self.movie_host.planes.projection;
        if !plane_native::draw_plane_group(&mut self.canvas,
            pending.iter().map(|id| &self.scene_nodes[id]), planes, source, cameras, projection)?
        {
            for id in pending.iter() {
                plane_native::draw_plane_with_view(&mut self.canvas, &self.scene_nodes[id], planes,
                    source, cameras, projection)?;
            }
        }
        pending.clear();
        Ok(())
    }
}
