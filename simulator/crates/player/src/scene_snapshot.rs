use std::{ops::Range, sync::Arc};

use anyhow::Result;
use cs2_renderer::{Canvas, ImageDrawOptions, Point, RenderCommand, RenderNode, RenderQueue, RgbaFrame, ScenePlane};
pub(super) use cs2_renderer::SceneDrawable;

use super::{
    HeadlessPlayer, HostPhase, SceneNode, ScriptTextEncoding, data_services::DataServices, fes_text, image_priority,
    measure_host_operation, plane_native, scene_compositor, text::{LoadedFont, draw_message_text},
};

/// Stable draw inputs shared by all depth ranges of one same-thread composition.
/// The scene and its renderer services stay with the player until composition ends.
pub(super) struct SceneSnapshot {
    drawables: Vec<SceneDrawable>,
    text: Vec<fes_text::FesTextProjection>,
    legacy: LegacyLayers,
}

impl SceneSnapshot {
    pub(super) fn capture(player: &mut HeadlessPlayer, prefix_cached: bool) -> Result<Self> {
        Self::collect_depths(player, |_, _| true)?;
        Ok(Self::capture_with_depths(player, prefix_cached))
    }

    pub(super) fn capture_supported(
        player: &mut HeadlessPlayer, prefix_cached: bool,
        supports: impl FnMut(&DataServices, &SceneNode) -> bool,
    ) -> Result<Option<Self>> {
        if !Self::collect_depths(player, supports)? { return Ok(None); }
        Ok(Some(Self::capture_with_depths(player, prefix_cached)))
    }

    fn collect_depths(
        player: &mut HeadlessPlayer, mut supports: impl FnMut(&DataServices, &SceneNode) -> bool,
    ) -> Result<bool> {
        let depths = &mut player.scene_compositor.foreign_depths;
        depths.clear();
        let nodes = &player.scene_nodes;
        let movies = &player.movie_host;
        let mut depth_error = None;
        for node in nodes.values() {
            if node.visible && node.initialized && !matches!(node.kind, 35..=39)
                && !supports(&player.data_services, node)
            {
                return Ok(false);
            }
            if node.kind == 61 {
                match player.data_services.effekseer.manager.plane_base(node.id) {
                    Ok(base) => depths.push((node.id, base[2])),
                    Err(error) => { depth_error.get_or_insert(error); }
                }
                continue;
            }
            if movies.plane_target_handle(node.id).is_none() {
                continue;
            }
            let mut depth = movies.movie_plane_depth(node.id).unwrap_or(5000.);
            if let Some(properties) = movies.planes.properties.get(&node.id)
                && let Some(offset) = properties.parent_offset
                && let Some(parent) = nodes.get(&node.parent)
            {
                let parent_base = movies.planes.properties.get(&parent.id)
                    .map_or(5000., |properties| properties.base[2]);
                depth = parent_base + offset[2];
            }
            depths.push((node.id, depth));
        }
        if let Some(error) = depth_error { return Err(error.into()); }
        Ok(true)
    }

    fn capture_with_depths(player: &mut HeadlessPlayer, prefix_cached: bool) -> Self {
        let depths = &player.scene_compositor.foreign_depths;
        let nodes = &player.scene_nodes;
        let planes = &mut player.data_services.planes;
        // Scene nodes iterate by ID, so the override list is already sorted.
        let lookup_depth = |id| depths.binary_search_by_key(&id, |&(node, _)| node);
        planes.draw_order_with_depths(nodes, |id| lookup_depth(id).ok().map(|index| depths[index].1));
        let drawables = planes.draw_order().iter().copied()
            .filter_map(|id| {
                let node = nodes.get(&id)?;
                if !node.visible || !node.initialized || matches!(node.kind, 35..=39) {
                    return None;
                }
                Some(SceneDrawable {
                    id,
                    kind: node.kind,
                    depth: planes.current_draw_depth(id),
                    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                    foreign_depth: lookup_depth(id).is_ok(),
                })
            })
            .collect();
        let text = measure_host_operation(HostPhase::ComposeText, || {
            fes_text::scene_projections(&player.data_services, f32::NEG_INFINITY, f32::INFINITY)
        });
        let legacy = LegacyLayers::capture(player, prefix_cached);
        Self { drawables, text, legacy }
    }

    pub(super) fn drawables<'s>(
        &'s self, range: &'s Range<f32>,
    ) -> impl Iterator<Item = &'s SceneDrawable> + Clone {
        self.drawables.iter().filter(move |drawable| range.contains(&drawable.depth))
    }

    pub(super) fn text<'s>(
        &'s self, range: &'s Range<f32>,
    ) -> impl Iterator<Item = &'s fes_text::FesTextProjection> {
        self.text.iter().filter(move |layer| range.contains(&(layer.priority as f32)))
    }

    /// After worker preflight, move text into commands and release the draw
    /// order as soon as capture finishes. Only legacy layers cross as a group.
    pub(super) fn into_parts(self) -> (Vec<SceneDrawable>, Vec<fes_text::FesTextProjection>, LegacyLayers) {
        (self.drawables, self.text, self.legacy)
    }

    pub(super) fn draw_legacy_layers(&self, target: &mut Canvas) -> Result<()> {
        self.legacy.draw(target)
    }

    pub(super) fn legacy_layers(&self) -> &LegacyLayers {
        &self.legacy
    }

    pub(super) fn stateless_signature(
        &self, player: &mut HeadlessPlayer, prefix: Option<&[scene_compositor::SceneImage]>,
        graphics: &mut Option<RgbaFrame>,
    ) -> Result<Option<StatelessScene>> {
        if self.text.iter().any(|layer| layer.options.mask.is_some())
            || !player.data_services.messages.objects().is_empty()
            || !player.movie_playbacks.is_empty()
            || player.movie_host.frame_surface().displaying_movie()
            || player.data_services.frame_capture.enabled != 0
            || player.capture_script_evidence
        {
            return Ok(None);
        }
        let planes = &player.data_services.planes;
        let mut draws = Vec::new();
        for drawable in self.drawables(&(f32::NEG_INFINITY..f32::INFINITY)) {
            let id = drawable.id;
            if player.particles.contains_key(&id)
                || player.data_services.css_models.owners.contains_key(&id)
                || player.data_services.css_models.utate_models.contains_key(&id)
                || player.data_services.particle_external.canvases.contains_key(&id)
                || player.data_services.tasks.javascript.owns_plane(id)
                || player.kx_geometry(id).is_some()
                || player.movie_host.plane_target_handle(id).is_some()
            {
                return Ok(None);
            }
            if matches!(drawable.kind, 0 | 1 | 6 | 8 | 11..=13 | 15 | 16 | 32..=34 | 40..=49 | 55 | 62 | 63) {
                continue;
            }
            if drawable.kind != 2 { return Ok(None); }
            let source = if planes.state(id).is_some_and(|state| state.shape == plane_native::PlaneShape::Canvas) {
                if planes.vram_overflow.is_some() { return Ok(None); }
                Some(scene_compositor::graphics_source(&mut player.graphics_canvas, graphics)?)
            } else { None };
            if let Some(plane) = plane_native::capture_scene_plane(&player.scene_nodes[&id], planes,
                source, &player.movie_host.planes.cameras, &player.movie_host.planes.projection)?
            {
                draws.push((drawable.depth.to_bits(), plane));
            }
        }
        Ok(Some(StatelessScene {
            prefix: prefix.unwrap_or_default().to_vec(),
            legacy: self.legacy.clone(),
            text: self.text.clone(),
            draws,
        }))
    }
}

pub(super) struct StatelessScene {
    prefix: Vec<scene_compositor::SceneImage>,
    legacy: LegacyLayers,
    text: Vec<fes_text::FesTextProjection>,
    draws: Vec<(u32, ScenePlane)>,
}

impl StatelessScene {
    pub(super) fn matches(&self, other: &Self) -> bool {
        self.prefix.len() == other.prefix.len() && self.prefix.iter().zip(&other.prefix)
            .all(|(a, b)| scene_compositor::same_image(a, b))
        && self.legacy.matches(&other.legacy)
        && self.text.len() == other.text.len() && self.text.iter().zip(&other.text)
            .all(|(a, b)| {
                let (x, y) = (&a.options, &b.options);
                a.priority == b.priority && a.frame.dimensions() == b.frame.dimensions()
                    && a.frame.pixel_identity().matches(&b.frame)
                    && x.position == y.position && x.clip == y.clip
                    && x.opacity == y.opacity && x.visible == y.visible
                    && x.scale_x.to_bits() == y.scale_x.to_bits() && x.scale_y.to_bits() == y.scale_y.to_bits()
                    && x.pivot.map(f32::to_bits) == y.pivot.map(f32::to_bits)
                    && x.rotation_radians.to_bits() == y.rotation_radians.to_bits()
                    && x.flip_x == y.flip_x && x.flip_y == y.flip_y
                    && x.blend_mode == y.blend_mode && x.filter == y.filter
            })
        && self.draws.len() == other.draws.len() && self.draws.iter().zip(&other.draws)
            .all(|((depth_a, a), (depth_b, b))| {
                depth_a == depth_b && a.argb() == b.argb() && a.clip() == b.clip() && a.blend() == b.blend()
                    && a.vertices().as_flattened().iter().zip(b.vertices().as_flattened())
                        .all(|(a, b)| a.to_bits() == b.to_bits())
                    && match (a.source(), b.source()) {
                        (Some(a), Some(b)) => a.pixel_identity().matches(b),
                        (a, b) => a.is_none() && b.is_none(),
                    }
            })
    }

    pub(super) fn text(&self) -> &[fes_text::FesTextProjection] {
        &self.text
    }
}

#[derive(Clone)]
struct LegacyMessage {
    font: Arc<[LoadedFont]>,
    speaker: String,
    text: String,
    encoding: ScriptTextEncoding,
}

#[derive(Clone)]
pub(super) struct LegacyLayers {
    background: Option<cs2_renderer::RgbaFrame>,
    cst_images: RenderQueue,
    message: Option<LegacyMessage>,
}

impl LegacyLayers {
    pub(super) fn is_empty(&self) -> bool {
        self.background.is_none() && self.cst_images.is_empty() && self.message.is_none()
    }

    pub(super) fn matches(&self, other: &Self) -> bool {
        fn queue_matches(first: &RenderQueue, second: &RenderQueue) -> bool {
            first.len() == second.len() && first.nodes().iter().zip(second.nodes()).all(|(first, second)| {
                match (&first.command, &second.command) {
                    (RenderCommand::Frame { frame: a, options: x }, RenderCommand::Frame { frame: b, options: y }) => {
                        // Captured legacy queues set only position, clip, and opacity.
                        first.priority == second.priority && x.position == y.position && x.clip == y.clip
                            && x.opacity == y.opacity && a.pixel_identity().matches(b)
                    }
                    _ => false,
                }
            })
        }
        let background_matches = match (&self.background, &other.background) {
            (Some(a), Some(b)) => a.pixel_identity().matches(b),
            (a, b) => a.is_none() && b.is_none(),
        };
        let message_matches = match (&self.message, &other.message) {
            (Some(a), Some(b)) => Arc::ptr_eq(&a.font, &b.font) && a.encoding == b.encoding
                && a.speaker == b.speaker && a.text == b.text,
            (a, b) => a.is_none() && b.is_none(),
        };
        background_matches && message_matches
            && queue_matches(&self.cst_images, &other.cst_images)
    }

    fn capture(player: &HeadlessPlayer, prefix_cached: bool) -> Self {
        let (background, cst_images) = measure_host_operation(HostPhase::ComposeLayers, || {
            let background = if prefix_cached { None } else { player.image_frame.clone() };
            let mut cst_images = RenderQueue::new();
            if !prefix_cached {
                for (&(kind, bank), images) in &player.cst_images {
                    for image in images {
                        let mut options = ImageDrawOptions::new(image.draw_position());
                        options.opacity = image.opacity;
                        cst_images.push(RenderNode::new(image_priority(kind, bank), RenderCommand::Frame {
                            frame: image.image.clone(),
                            options,
                        }));
                    }
                }
            }
            (background, cst_images)
        });
        let message = measure_host_operation(HostPhase::ComposeText, || {
            let cst = player.cst.as_ref().filter(|_| !player.font.is_empty())?;
            let (speaker, text) = cst.display_text();
            Some(LegacyMessage {
                font: player.font.clone(),
                speaker,
                text,
                encoding: cst.display_encoding(),
            })
        });
        Self { background, cst_images, message }
    }

    pub(super) fn draw(&self, target: &mut Canvas) -> Result<()> {
        let allow_gpu = self.message.is_none();
        {
            let _timing = super::measure_host_phase(HostPhase::ComposeLayers);
            if let Some(frame) = &self.background {
                Self::draw_frame(target, frame, &ImageDrawOptions::new(Point::new(0, 0)), allow_gpu)?;
            }
            if !self.cst_images.is_empty() {
                Self::draw_queue(target, &self.cst_images, allow_gpu)?;
            }
        }
        if let Some(message) = &self.message {
            let _timing = super::measure_host_phase(HostPhase::ComposeText);
            draw_message_text(target, &message.font, &message.speaker, &message.text, message.encoding)?;
        }
        Ok(())
    }

    fn draw_frame(target: &mut Canvas, frame: &cs2_renderer::RgbaFrame,
        options: &ImageDrawOptions, _allow_gpu: bool) -> Result<()> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        if _allow_gpu && super::gpu_raster::draw_image(target, frame, options) {
            return Ok(());
        }
        target.draw_frame(frame, options)?;
        Ok(())
    }

    fn draw_queue(target: &mut Canvas, queue: &RenderQueue, allow_gpu: bool) -> Result<()> {
        let mut nodes: Vec<_> = queue.nodes().iter().collect();
        // Stable ordering retains insertion order for equal priorities, just
        // like RenderQueue::render_into. These queues only contain frames.
        nodes.sort_by_key(|node| node.priority);
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        if allow_gpu && nodes.len() > 1 && super::gpu_raster::available() {
            let size = [target.width(), target.height()];
            let jobs = nodes.iter().map(|node| match &node.command {
                RenderCommand::Frame { frame, options } => super::gpu_raster::image_job(size, frame, options),
                _ => None,
            }).collect::<Option<Vec<_>>>();
            if let Some(jobs) = jobs && super::gpu_raster::draw_plane_group(target, &jobs) {
                return Ok(());
            }
        }
        for node in nodes {
            if let RenderCommand::Frame { frame, options } = &node.command {
                Self::draw_frame(target, frame, options, allow_gpu)?;
            }
        }
        Ok(())
    }
}
