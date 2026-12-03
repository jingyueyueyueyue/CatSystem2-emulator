//! CPU movie image rectangles in the same sorted scene pass as ordinary nodes.
//! Projection and clipping are portable; decoder and device ownership stay in desktop.
use crate::movie_plane::{IDENTITY, MoviePresentation, PlaneCamera, PlaneProperties};
use crate::{HeadlessPlayer, MpegMovieHost, SceneNode};
use anyhow::{Context, Result, bail};
use cs2_renderer::{
    BlendMode, Canvas, Color, ImageDrawOptions, Point, Rect, RgbaFrame, ScaleFilter,
};
use std::collections::BTreeMap;

#[derive(Clone)]
pub(super) struct ExclusiveMoviePixels {
    source: std::sync::Weak<crate::movie::MovieFrame>,
    rectangle: [i32; 4],
    canvas: Canvas,
}

/// Immutable owned input for a render worker. Some(empty) consumes an owned
/// movie node before its first frame, so ordinary rectangle fallback cannot
/// replace an unavailable movie texture.
#[derive(Clone)]
pub(super) struct MoviePlaneDraw { pixels: Option<MoviePlanePixels> }

#[derive(Clone)]
struct MoviePlanePixels {
    frame: RgbaFrame,
    at: [f32; 3],
    size: [f32; 2],
    node: SceneNode,
    properties: PlaneProperties,
    camera: PlaneCamera,
    projection: MoviePlaneProjection,
    receipt: MoviePresentation,
}

impl MoviePlaneDraw {
    pub(super) fn depth_sequence(&self) -> Option<(f32, u64)> {
        self.pixels.as_ref().map(|pixels| (pixels.properties.base[2], pixels.properties.sequence))
    }

    /// Produces a composition receipt only. Host submission remains the
    /// caller's separate acknowledge_movie_frame boundary after display.
    pub(super) fn draw(&self, canvas: &mut Canvas) -> Result<Option<MoviePresentation>> {
        let Some(pixels) = &self.pixels else { return Ok(None); };
        Ok(draw_movie(canvas, &pixels.frame, pixels.at, pixels.size, &pixels.node,
            &pixels.properties, &pixels.camera, &pixels.projection)?
            .then(|| pixels.receipt.clone()))
    }
}

#[derive(Clone)]
pub(super) struct ExclusiveMovieDraw {
    dimensions: [u32; 2],
    snapshot: Option<crate::movie_plane::MovieDrawSnapshot>,
    rectangle: [i32; 4],
    cached: Option<ExclusiveMoviePixels>,
}

pub(super) struct ExclusiveMovieDrawResult {
    pub(super) presentation: Option<MoviePresentation>,
    pub(super) cache: Option<ExclusiveMoviePixels>,
}

impl ExclusiveMovieDraw {
    pub(super) fn draw(&self, canvas: &mut Canvas) -> Result<ExclusiveMovieDrawResult> {
        if canvas.dimensions() != self.dimensions.into() { bail!("exclusive movie canvas dimensions changed after capture"); }
        let empty = || ExclusiveMovieDrawResult { presentation: None, cache: None };
        let [x, y, width, height] = self.rectangle;
        let Some(snapshot) = self.snapshot.as_ref().filter(|_| width > 0 && height > 0) else {
            canvas.clear(Color::BLACK);
            return Ok(empty());
        };
        #[cfg(windows)]
        let timing = crate::perf_detail::enabled().then(std::time::Instant::now);
        let cache = if let Some(pixels) = &self.cached {
            *canvas = pixels.canvas.clone();
            pixels.clone()
        } else {
            canvas.clear(Color::BLACK);
            let frame = &snapshot.frame;
            let source = RgbaFrame::from_shared_rgba8(frame.width, frame.height, frame.rgba.clone())?;
            let mut options = ImageDrawOptions::new(Point::new(x, y));
            options.scale_x = width as f32 / frame.width as f32;
            options.scale_y = height as f32 / frame.height as f32;
            options.filter = ScaleFilter::Linear;
            canvas.draw_frame_with_workers(&source, &options, movie_scale_workers())
                .context("compose native788 movie rectangle")?;
            ExclusiveMoviePixels { source: std::sync::Arc::downgrade(frame), rectangle: self.rectangle,
                canvas: canvas.share_snapshot() }
        };
        #[cfg(windows)]
        if let Some(start) = timing { crate::perf_detail::movie_scale(self.cached.is_some(), start.elapsed()); }
        Ok(ExclusiveMovieDrawResult {
            presentation: Some(MoviePresentation { surface: snapshot.surface.clone(),
                playback: snapshot.playback, sequence: snapshot.sequence, time: snapshot.frame.presentation_time }),
            cache: Some(cache),
        })
    }
}

fn movie_scale_workers() -> usize {
    #[cfg(windows)]
    {
        static WORKERS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *WORKERS.get_or_init(|| std::env::var("CS2_MOVIE_SCALE_WORKERS").ok()
            .and_then(|value| value.parse::<usize>().ok()).unwrap_or(4).clamp(1, 4))
    }
    #[cfg(target_os = "android")]
    {
        static WORKERS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *WORKERS.get_or_init(|| std::thread::available_parallelism().map_or(1, |count| count.get().min(4)))
    }
    #[cfg(not(any(windows, target_os = "android")))]
    { 1 }
}

#[derive(Clone, Debug)]
pub struct MoviePlaneProjection {
    pub center: [f32; 2],
    pub camera_depth: f32,
    pub translation: [f32; 2],
    pub matrix: [f32; 16],
    pub parent: [f32; 16],
    pub perspective: bool,
}

impl Default for MoviePlaneProjection {
    fn default() -> Self {
        Self {
            center: [0.; 2],
            camera_depth: 0.,
            translation: [0.; 2],
            matrix: IDENTITY,
            parent: IDENTITY,
            perspective: false,
        }
    }
}

impl MpegMovieHost {
    /// Final public software surface for an exclusive movie. Native788's
    /// rectangle and black surround are shared by GDI/GPU/JNI pixel consumers.
    /// A composed frame is not acknowledged as presented until its real host
    /// has successfully displayed it.
    pub(super) fn capture_exclusive_movie(&self, dimensions: [u32; 2]) -> Result<Option<ExclusiveMovieDraw>> {
        if !self.frame_surface().displaying_movie() { return Ok(None); }
        let snapshot = self.exclusive_draw_snapshot()?;
        let rectangle = snapshot.as_ref().and_then(|snapshot| snapshot.rectangle)
            .unwrap_or([0, 0, dimensions[0] as i32, dimensions[1] as i32]);
        let cached = snapshot.as_ref().and_then(|snapshot| self.planes.exclusive_pixels.as_ref()
            .filter(|pixels| pixels.source.as_ptr() == std::sync::Arc::as_ptr(&snapshot.frame)
                && pixels.rectangle == rectangle && pixels.canvas.dimensions() == dimensions.into())).cloned();
        Ok(Some(ExclusiveMovieDraw { dimensions, snapshot, rectangle, cached }))
    }

    pub(super) fn commit_exclusive_movie_draw(&mut self, result: ExclusiveMovieDrawResult) {
        self.planes.exclusive_pixels = result.cache;
        if let Some(receipt) = result.presentation { self.record_movie_presentation(receipt); }
    }

    pub(super) fn draw_exclusive_movie(&mut self, canvas: &mut Canvas) -> Result<bool> {
        let Some(draw) = self.capture_exclusive_movie(canvas.dimensions().into())? else {
            self.planes.exclusive_pixels = None;
            return Ok(false);
        };
        self.planes.presentations.clear();
        let result = draw.draw(canvas)?;
        self.commit_exclusive_movie_draw(result);
        Ok(true)
    }

    pub fn movie_plane_depth(&self, target: u32) -> Option<f32> {
        self.plane_target_handle(target)?;
        self.planes
            .properties
            .get(&target)
            .map(|properties| properties.base[2])
    }

    /// Begin an existing mixed scene pass. Returned handles were detached
    /// because their task or drawable disappeared and should leave script maps.
    pub(super) fn begin_movie_plane_frame(
        &mut self,
        nodes: &BTreeMap<u32, SceneNode>,
    ) -> Result<Vec<u32>> {
        let stale = self.capture_movie_plane_frame(nodes)?;
        self.planes.presentations.clear();
        Ok(stale)
    }

    /// Freeze the next descriptor without changing the receipts associated
    /// with the canvas currently offered to the host. A queued async preview
    /// acquires its own receipts only when the logic owner installs its output.
    pub(super) fn capture_movie_plane_frame(
        &mut self,
        nodes: &BTreeMap<u32, SceneNode>,
    ) -> Result<Vec<u32>> {
        let stale = self.reconcile_movie_planes(nodes)?;
        self.poll()?;
        // Freeze all decoder surfaces before any scene depth is captured.
        // Some(empty) is intentional: a first frame arriving during composition
        // belongs to the next boundary, rather than appearing in only one pass.
        let mut snapshots = BTreeMap::new();
        for (&handle, movie) in &self.planes.movies {
            if let Some(snapshot) =
                crate::movie_plane::MovieDrawSnapshot::read(movie.player.frame_surface())?
            {
                snapshots.insert(handle, snapshot);
            }
        }
        let exclusive = crate::movie_plane::MovieDrawSnapshot::read(self.frame_surface())?;
        self.planes.frame_snapshots = snapshots;
        self.planes.exclusive_snapshot = exclusive;
        self.planes.snapshot_active = true;
        Ok(stale)
    }

    /// Submit one movie plane in the caller's existing sorted graphics pass.
    /// True consumes the node even if stopped before its first frame/hidden,
    /// preventing a fallback solid rectangle from replacing a missing texture.
    pub(super) fn capture_movie_plane(
        &self, node: &SceneNode, nodes: &BTreeMap<u32, SceneNode>,
    ) -> Result<Option<MoviePlaneDraw>> {
        let Some(handle) = self.plane_target_handle(node.id) else { return Ok(None); };
        let empty = || Some(MoviePlaneDraw { pixels: None });
        if !node.visible || !node.initialized { return Ok(empty()); }
        let movie = &self.planes.movies[&handle];
        let Some(snapshot) = self.plane_draw_snapshot(handle)? else { return Ok(empty()); };
        let mut properties = self.planes.properties.get(&node.id).cloned().unwrap_or_default();
        let mut node = node.clone();
        if let Some(offset) = properties.parent_offset && let Some(parent) = nodes.get(&node.parent) {
            if !parent.visible { return Ok(empty()); }
            let base = self.planes.properties.get(&parent.id).map_or([0., 0., 5000.], |properties| properties.base);
            properties.base = [base[0] - offset[0], base[1] - offset[1], base[2] + offset[2]];
            node.position = parent.position;
        }
        let camera = self.planes.cameras.get(&properties.camera).cloned().unwrap_or_default();
        let (at, size) = match snapshot.rectangle {
            Some([x, y, width, height]) => {
                if width <= 0 || height <= 0 { return Ok(empty()); }
                ([x as f32, y as f32, movie.at[2]], [width as f32, height as f32])
            }
            None => (movie.at, movie.size),
        };
        let frame = RgbaFrame::from_shared_rgba8(snapshot.frame.width, snapshot.frame.height, snapshot.frame.rgba.clone())?;
        Ok(Some(MoviePlaneDraw { pixels: Some(MoviePlanePixels { frame, at, size, node, properties, camera,
            projection: self.planes.projection.clone(),
            receipt: MoviePresentation { surface: snapshot.surface, playback: snapshot.playback,
                sequence: snapshot.sequence, time: snapshot.frame.presentation_time },
        }) }))
    }

    pub(super) fn draw_movie_plane(
        &mut self, canvas: &mut Canvas, node: &SceneNode, nodes: &BTreeMap<u32, SceneNode>,
    ) -> Result<bool> {
        let Some(draw) = self.capture_movie_plane(node, nodes)? else { return Ok(false); };
        if let Some(receipt) = draw.draw(canvas)? { self.record_movie_presentation(receipt); }
        Ok(true)
    }

    pub fn set_movie_plane_projection(&mut self, projection: MoviePlaneProjection) {
        self.planes.projection = projection;
    }

    pub fn set_movie_plane_clip(&mut self, target: u32, clip: Option<Rect>) {
        self.planes.properties.entry(target).or_default().clip = clip;
    }
}

impl HeadlessPlayer {
    pub fn host_replay_movie_diagnostics(&self) -> Result<Vec<String>> {
        let presentations = self.movie_host.scene_movie_presentations();
        self.movie_playbacks.iter().map(|(&handle, &playback)| {
            let plane = self.movie_host.planes.movies.get(&handle);
            let host = plane.map_or(&self.movie_host, |movie| movie.player.as_ref());
            let surface = host.frame_surface();
            let sample = host.replay_playback_sample(playback)?;
            let composited = presentations.iter().find(|receipt| {
                receipt.playback == playback && std::sync::Arc::ptr_eq(&receipt.surface, &surface)
            }).map(|receipt| receipt.time);
            Ok(format!(
                "handle={handle} target={:?} resource={:?} playback={playback} active={} looped={:?} decoded_pts={:?} composited_pts={composited:?}",
                plane.map(|movie| movie.target), self.movie_resources.get(&handle), sample.is_some(),
                sample.map(|(looped, _)| looped), sample.and_then(|(_, pts)| pts),
            ))
        }).collect()
    }

    /// A new composed movie PTS needs submission even if its pixels
    /// match the last posted frame (for example a held intro image).
    pub fn has_unsubmitted_movie_frame(&self) -> Result<bool> {
        for receipt in &self.movie_host.planes.presentations {
            if receipt.surface.needs_submission(receipt.playback, receipt.sequence)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Call on the composing thread after the backend accepts the frame for
    /// submission. This receipt does not measure physical display time.
    pub fn acknowledge_movie_frame(&self) -> Result<()> {
        for receipt in &self.movie_host.planes.presentations {
            receipt
                .surface
                .mark_submitted(receipt.playback, receipt.sequence, receipt.time)?;
        }
        Ok(())
    }

    /// Replace the old final SceneNode rectangle loop with this call. This is
    /// used by software frames and the window, not an extra window-only overlay.
    pub(super) fn render_scene_nodes_with_movies(&mut self) -> Result<()> {
        for handle in self.movie_host.reconcile_movie_planes(&self.scene_nodes)? {
            self.movie_playbacks.remove(&handle);
            self.movie_resources.remove(&handle);
        }
        self.movie_host.poll().context("poll scene movie players")?;
        render_nodes(&mut self.canvas, &self.scene_nodes, &mut self.movie_host)
    }

    /// Task-tree release adapters can call this immediately at actual release.
    pub(super) fn release_task_movies(&mut self, target: u32) -> Result<()> {
        if let Some(handle) = self.movie_host.plane_target_handle(target) {
            self.movie_playbacks.remove(&handle);
            self.movie_resources.remove(&handle);
        }
        self.movie_host.release_plane(target)?;
        self.movie_host.planes.properties.remove(&target);
        self.movie_host.planes.cameras.remove(&target);
        Ok(())
    }
}

enum Draw {
    Rectangle {
        rect: Rect,
        color: Color,
    },
    Movie(MoviePlaneDraw),
}

struct Entry {
    depth: f32,
    sequence: u64,
    draw: Draw,
}

fn render_nodes(
    canvas: &mut Canvas,
    nodes: &BTreeMap<u32, SceneNode>,
    host: &mut MpegMovieHost,
) -> Result<()> {
    host.planes.presentations.clear();
    let mut entries = Vec::new();
    for node in nodes.values() {
        if !node.visible || !node.initialized {
            continue;
        }
        if let Some(draw) = host.capture_movie_plane(node, nodes)? {
            if let Some((depth, sequence)) = draw.depth_sequence() {
                entries.push(Entry { depth, sequence, draw: Draw::Movie(draw) });
            }
        } else {
            entries.push(Entry {
                depth: node.position[2],
                sequence: u64::from(node.id),
                draw: Draw::Rectangle {
                    rect: Rect::new(
                        node.position[0] as i32,
                        node.position[1] as i32,
                        node.size[0].max(0.) as u32,
                        node.size[1].max(0.) as u32,
                    ),
                    color: argb(node.color),
                },
            });
        }
    }
    // Ordered comparison intentionally does not turn NaN depths into integers.
    // Insert equal-depth movies in their stable registration order.
    for index in 1..entries.len() {
        let mut cursor = index;
        while cursor > 0
            && (entries[cursor - 1].depth > entries[cursor].depth
                || entries[cursor - 1].depth == entries[cursor].depth
                    && entries[cursor - 1].sequence > entries[cursor].sequence)
        {
            entries.swap(cursor - 1, cursor);
            cursor -= 1;
        }
    }
    for entry in entries {
        match entry.draw {
            Draw::Rectangle { rect, color } => canvas.fill_rect(rect, color)?,
            Draw::Movie(draw) => {
                if let Some(receipt) = draw.draw(canvas)? { host.record_movie_presentation(receipt); }
            }
        }
    }
    Ok(())
}

fn argb(value: u32) -> Color {
    Color::rgba(
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
        (value >> 24) as u8,
    )
}

#[derive(Clone, Copy)]
struct Vertex {
    p: [f64; 3],
    rhw: f64,
    uv_rhw: [f64; 2],
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_movie(
    canvas: &mut Canvas,
    frame: &RgbaFrame,
    at: [f32; 3],
    size: [f32; 2],
    node: &SceneNode,
    properties: &PlaneProperties,
    camera: &PlaneCamera,
    projection: &MoviePlaneProjection,
) -> Result<bool> {
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    let _renderer = crate::gpu_raster::scene_renderer_scope("movie_plane_triangles");
    let local = [
        [at[0], at[1], at[2]],
        [at[0] + size[0], at[1], at[2]],
        [at[0], at[1] + size[1], at[2]],
        [at[0] + size[0], at[1] + size[1], at[2]],
    ];
    let uv = [[0., 0.], [1., 0.], [0., 1.], [1., 1.]];
    let matrix = object_matrix(node.scale, properties)?;
    let mut vertices = [Vertex {
        p: [0.; 3],
        rhw: 1.,
        uv_rhw: [0.; 2],
    }; 4];
    for index in 0..4 {
        let mut local_point = [
                local[index][0] - properties.base[0],
                local[index][1] - properties.base[1],
                local[index][2],
                1.,
            ];
        if let Some(callback) = properties.raster {
            callback.apply(&mut local_point)?;
        }
        let mut point = transform(local_point, matrix);
        for axis in 0..3 {
            point[axis] += node.position[axis];
        }
        point[3] += 1.;
        point = transform(point, projection.parent);
        let projected = project(point, properties, node, camera, projection);
        if projected.iter().any(|value| !value.is_finite()) {
            return Ok(false); // Non-finite transformed primitives are not submitted.
        }
        vertices[index] = Vertex {
            p: [
                projected[0] as f64,
                projected[1] as f64,
                projected[2] as f64,
            ],
            rhw: projected[3] as f64,
            uv_rhw: [
                uv[index][0] * projected[3] as f64,
                uv[index][1] * projected[3] as f64,
            ],
        };
    }
    let color = argb(properties.color.unwrap_or(node.color));
    let mut triangles = Vec::new();
    for indexes in [[0, 1, 2], [2, 1, 3]] {
        let mut polygon = indexes.map(|index| vertices[index]).to_vec();
        polygon = clip_depth(&polygon, 0., true);
        polygon = clip_depth(&polygon, 1., false);
        for index in 1..polygon.len().saturating_sub(1) {
            triangles.push([polygon[0], polygon[index], polygon[index + 1]]);
        }
    }
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    {
        use crate::gpu_raster::{SceneTriangle, SceneVertex};
        let geometry: Vec<SceneTriangle> = triangles.iter().map(|vertices| vertices.map(|vertex| SceneVertex {
            point: [vertex.p[0], vertex.p[1]], rhw: vertex.rhw, uv_over_w: vertex.uv_rhw,
            color: [color.r, color.g, color.b, color.a].map(f64::from),
        })).collect();
        // Keep the existing positive reciprocal-W error, even when a GPU
        // dispatch could otherwise produce a finite (but invalid) projection.
        for vertices in &triangles {
            if edge(vertices[0], vertices[1], vertices[2].p[0], vertices[2].p[1]) != 0.
                && vertices.iter().any(|vertex| !vertex.rhw.is_finite() || vertex.rhw <= 0.) {
                bail!("visible movie-plane triangle has a non-positive reciprocal W");
            }
        }
        if crate::gpu_raster::draw_scene_triangles(canvas, &geometry, Some(frame),
            properties.blend, properties.clip, true, false) {
            let mut drew = false;
            // A presentation receipt requires a covered pixel. Coverage-only
            // traversal returns at its first pixel and never reads the canvas.
            for vertices in triangles {
                drew |= triangle_impl(canvas, frame, vertices, color, properties.clip, properties.blend, true)?;
            }
            return Ok(drew);
        }
    }
    let mut drew = false;
    for vertices in triangles {
        drew |= triangle(canvas, frame, vertices, color, properties.clip, properties.blend)?;
    }
    Ok(drew)
}

fn object_matrix(scale: [f32; 3], properties: &PlaneProperties) -> Result<[f32; 16]> {
    if scale
        .iter()
        .chain(properties.rotation.iter())
        .any(|value| !value.is_finite())
    {
        bail!("movie-plane transform has a non-finite scale/rotation");
    }
    let mut matrix = IDENTITY;
    matrix[0] = scale[0];
    matrix[5] = scale[1];
    matrix[10] = scale[2];
    if let Some(explicit) = properties.matrix {
        return Ok(multiply(matrix, explicit));
    }
    for axis in 0..3 {
        let (sine, cosine) = properties.rotation[axis].sin_cos();
        let mut rotation = IDENTITY;
        let a = (axis + 1) % 3;
        let b = (axis + 2) % 3;
        rotation[a * 4 + a] = cosine;
        rotation[b * 4 + b] = cosine;
        rotation[a * 4 + b] = sine;
        rotation[b * 4 + a] = -sine;
        matrix = multiply(matrix, rotation);
    }
    Ok(matrix)
}

fn multiply(left: [f32; 16], right: [f32; 16]) -> [f32; 16] {
    std::array::from_fn(|index| {
        let row = index / 4;
        let column = index % 4;
        (0..4).fold(0., |sum, inner| {
            sum + left[row * 4 + inner] * right[inner * 4 + column]
        })
    })
}

fn transform(point: [f32; 4], matrix: [f32; 16]) -> [f32; 4] {
    std::array::from_fn(|column| {
        (0..4).fold(0., |sum, row| sum + point[row] * matrix[row * 4 + column])
    })
}

fn project(
    mut point: [f32; 4],
    properties: &PlaneProperties,
    node: &SceneNode,
    camera: &PlaneCamera,
    view: &MoviePlaneProjection,
) -> [f32; 4] {
    if view.perspective && point[2] != 0. {
        let distance = (65000. - properties.base[2]) - view.camera_depth;
        let denominator = if point[2] == distance {
            1.
        } else {
            point[2] - distance
        };
        let ratio = (view.camera_depth / denominator).max(0.);
        let origin = match properties.perspective_origin {
            0 => [node.position[0], node.position[1]],
            1 => view.center,
            _ => [0.; 2],
        };
        point = [
            (point[0] - origin[0]) * ratio + origin[0],
            (point[1] - origin[1]) * ratio + origin[1],
            point[2] / 65000.,
            1. / denominator,
        ];
    } else {
        point[2] = (65000. - (point[2] + properties.base[2])) * (1. / 65000.);
    }
    let depth = point[2];
    point[0] = (point[0] - view.center[0]) * camera.scale[0];
    point[1] = (point[1] - view.center[1]) * camera.scale[1];
    point = transform(point, camera.matrix);
    point[0] += view.center[0] - camera.offset[0];
    point[1] += view.center[1] - camera.offset[1];
    if !view.perspective {
        point[2] = depth;
    }
    point = transform(point, view.matrix);
    point[0] += view.translation[0];
    point[1] += view.translation[1];
    point
}

fn clip_depth(input: &[Vertex], plane: f64, lower: bool) -> Vec<Vertex> {
    let mut output = Vec::new();
    let Some(mut previous) = input.last().copied() else {
        return output;
    };
    let inside = |vertex: Vertex| {
        if lower {
            vertex.p[2] >= plane
        } else {
            vertex.p[2] <= plane
        }
    };
    for &current in input {
        if inside(previous) != inside(current) {
            let weight = (plane - previous.p[2]) / (current.p[2] - previous.p[2]);
            output.push(Vertex {
                p: std::array::from_fn(|axis| {
                    previous.p[axis] + (current.p[axis] - previous.p[axis]) * weight
                }),
                rhw: previous.rhw + (current.rhw - previous.rhw) * weight,
                uv_rhw: std::array::from_fn(|axis| {
                    previous.uv_rhw[axis] + (current.uv_rhw[axis] - previous.uv_rhw[axis]) * weight
                }),
            });
        }
        if inside(current) {
            output.push(current);
        }
        previous = current;
    }
    output
}

fn edge(a: Vertex, b: Vertex, x: f64, y: f64) -> f64 {
    (b.p[0] - a.p[0]) * (y - a.p[1]) - (b.p[1] - a.p[1]) * (x - a.p[0])
}

fn triangle(
    canvas: &mut Canvas,
    frame: &RgbaFrame,
    vertices: [Vertex; 3],
    color: Color,
    clip: Option<Rect>,
    mode: BlendMode,
) -> Result<bool> {
    triangle_impl(canvas, frame, vertices, color, clip, mode, false)
}

fn triangle_impl(
    canvas: &mut Canvas, frame: &RgbaFrame, mut vertices: [Vertex; 3], color: Color,
    clip: Option<Rect>, mode: BlendMode, coverage_only: bool,
) -> Result<bool> {
    let mut area = edge(vertices[0], vertices[1], vertices[2].p[0], vertices[2].p[1]);
    if area == 0. {
        return Ok(false);
    }
    if vertices
        .iter()
        .any(|vertex| !vertex.rhw.is_finite() || vertex.rhw <= 0.)
    {
        bail!("visible movie-plane triangle has a non-positive reciprocal W");
    }
    if area < 0. {
        vertices.swap(1, 2);
        area = -area;
    }
    let mut limits = [0, 0, canvas.width() as i64, canvas.height() as i64];
    if let Some(clip) = clip {
        limits[0] = limits[0].max(i64::from(clip.x));
        limits[1] = limits[1].max(i64::from(clip.y));
        limits[2] = limits[2].min(i64::from(clip.x) + i64::from(clip.width));
        limits[3] = limits[3].min(i64::from(clip.y) + i64::from(clip.height));
    }
    let bounds = |axis: usize| {
        let min = vertices
            .iter()
            .map(|vertex| vertex.p[axis])
            .fold(f64::INFINITY, f64::min)
            .floor() as i64;
        let max = vertices
            .iter()
            .map(|vertex| vertex.p[axis])
            .fold(f64::NEG_INFINITY, f64::max)
            .ceil() as i64;
        (min.max(limits[axis]), max.min(limits[axis + 2]))
    };
    let (left, right) = bounds(0);
    let (top, bottom) = bounds(1);
    let top_left = |a: Vertex, b: Vertex| b.p[1] < a.p[1] || b.p[1] == a.p[1] && b.p[0] > a.p[0];
    let inclusive = [
        top_left(vertices[1], vertices[2]),
        top_left(vertices[2], vertices[0]),
        top_left(vertices[0], vertices[1]),
    ];
    let mut drew = false;
    for y in top..bottom {
        for x in left..right {
            let weights = [
                edge(vertices[1], vertices[2], x as f64 + 0.5, y as f64 + 0.5),
                edge(vertices[2], vertices[0], x as f64 + 0.5, y as f64 + 0.5),
                edge(vertices[0], vertices[1], x as f64 + 0.5, y as f64 + 0.5),
            ];
            if (0..3).any(|index| weights[index] < 0. || weights[index] == 0. && !inclusive[index])
            {
                continue;
            }
            if coverage_only { return Ok(true); }
            let weights = weights.map(|weight| weight / area);
            let rhw = (0..3)
                .map(|index| vertices[index].rhw * weights[index])
                .sum::<f64>();
            let uv = [0, 1].map(|axis| {
                (0..3)
                    .map(|index| vertices[index].uv_rhw[axis] * weights[index])
                    .sum::<f64>()
                    / rhw
            });
            let sampled = sample(frame, uv);
            let modulation = [color.r, color.g, color.b, color.a];
            let rgba: [u8; 4] = std::array::from_fn(|axis| {
                (sampled[axis] * f64::from(modulation[axis]) / 255.)
                    .round()
                    .clamp(0., 255.) as u8
            });
            canvas.blend_pixel_with_mode(
                x as i32,
                y as i32,
                Color::rgba(rgba[0], rgba[1], rgba[2], rgba[3]),
                mode,
            )?;
            drew = true;
        }
    }
    Ok(drew)
}

fn sample(frame: &RgbaFrame, uv: [f64; 2]) -> [f64; 4] {
    let x = (uv[0] * f64::from(frame.width()) - 0.5).clamp(0., f64::from(frame.width() - 1));
    let y = (uv[1] * f64::from(frame.height()) - 0.5).clamp(0., f64::from(frame.height() - 1));
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(frame.width() - 1);
    let y1 = (y0 + 1).min(frame.height() - 1);
    let pixel = |x: u32, y: u32, axis: usize| {
        f64::from(frame.pixels()[(y as usize * frame.width() as usize + x as usize) * 4 + axis])
    };
    let wx = x - f64::from(x0);
    let wy = y - f64::from(y0);
    std::array::from_fn(|axis| {
        (pixel(x0, y0, axis) * (1. - wx) + pixel(x1, y0, axis) * wx) * (1. - wy)
            + (pixel(x0, y1, axis) * (1. - wx) + pixel(x1, y1, axis) * wx) * wy
    })
}

#[cfg(test)]
#[test]
fn immutable_movie_plane_draw_keeps_boundary_pixels_and_defers_receipt_commit() -> Result<()> {
    use crate::movie::{MovieFrame, MovieFramePresenter};
    use crate::movie_plane::{MovieDrawSnapshot, PlaneMovie, PlaneMovieKind};
    use std::sync::Arc;
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<MoviePlaneDraw>();
    assert_send_sync::<ExclusiveMovieDraw>();
    let mut host = MpegMovieHost::new(|_| unreachable!());
    let mut node = SceneNode::new(1, 2, 0, "movie".into());
    node.initialized = true; node.visible = true; node.size = [2.; 2];
    let mut nodes = BTreeMap::from([(1, node.clone())]);
    assert!(host.capture_movie_plane(&node, &nodes)?.is_none());
    let movie = MpegMovieHost::new(|_| unreachable!());
    let surface = movie.frame_surface();
    movie.show_on_window();
    host.planes.movies.insert(9, PlaneMovie { target: 1, kind: PlaneMovieKind::Movie,
        at: [0.; 3], size: [2.; 2], player: Box::new(movie) });
    let empty = host.capture_movie_plane(&node, &nodes)?.unwrap();
    assert!(empty.draw(&mut Canvas::new(4, 4)?)?.is_none());
    let frame = Arc::new(MovieFrame { width: 2, height: 2, presentation_time: 0.5,
        rgba: Arc::from([255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255]) });
    surface.present(42, frame)?;
    host.planes.frame_snapshots.insert(9, MovieDrawSnapshot::read(surface.clone())?.unwrap());
    host.planes.snapshot_active = true;
    let draw = host.capture_movie_plane(&node, &nodes)?.unwrap();
    let mut expected = Canvas::new(4, 4)?;
    let expected_receipt = draw.draw(&mut expected)?.context("movie descriptor did not draw")?;
    assert!(surface.needs_submission(expected_receipt.playback, expected_receipt.sequence)?);
    assert!(host.scene_movie_presentations().is_empty());
    nodes.get_mut(&1).unwrap().visible = false;
    host.planes.properties.entry(1).or_default().base = [1000.; 3];
    host.planes.projection.translation = [1000.; 2];
    host.planes.frame_snapshots.clear();
    let (actual, receipt) = std::thread::spawn(move || -> Result<_> {
        let mut canvas = Canvas::new(4, 4)?;
        let receipt = draw.draw(&mut canvas)?;
        Ok((canvas, receipt))
    }).join().map_err(|_| anyhow::anyhow!("movie render worker panicked"))??;
    assert_eq!(actual, expected);
    let receipt = receipt.context("worker lost movie receipt")?;
    assert_eq!((receipt.playback, receipt.sequence), (expected_receipt.playback, expected_receipt.sequence));
    assert!(host.scene_movie_presentations().is_empty());
    host.record_movie_presentation(receipt.clone());
    assert!(surface.needs_submission(receipt.playback, receipt.sequence)?);
    surface.mark_submitted(receipt.playback, receipt.sequence, receipt.time)?;
    assert!(!surface.needs_submission(receipt.playback, receipt.sequence)?);
    Ok(())
}

#[cfg(test)]
#[test]
fn immutable_exclusive_movie_draw_commits_cache_and_receipt_after_success() -> Result<()> {
    use crate::movie::{MovieFrame, MovieFramePresenter};
    use std::sync::Arc;
    let mut host = MpegMovieHost::new(|_| unreachable!());
    let surface = host.frame_surface();
    host.show_on_window();
    let frame = Arc::new(MovieFrame { width: 1, height: 1, presentation_time: 0.5,
        rgba: Arc::from([255, 0, 0, 255]) });
    surface.present(42, frame)?;
    let draw = host.capture_exclusive_movie([4, 4])?.unwrap();
    host.set_display_rectangle([1, 1, 1, 1])?;
    let (canvas, result) = std::thread::spawn(move || -> Result<_> {
        let mut canvas = Canvas::new(4, 4)?;
        let result = draw.draw(&mut canvas)?;
        Ok((canvas, result))
    }).join().map_err(|_| anyhow::anyhow!("exclusive movie render worker panicked"))??;
    assert_eq!(canvas.pixel(0, 0)?, Color::rgba(255, 0, 0, 255));
    assert!(host.planes.exclusive_pixels.is_none());
    assert!(host.scene_movie_presentations().is_empty());
    let receipt = result.presentation.clone().unwrap();
    assert!(surface.needs_submission(receipt.playback, receipt.sequence)?);
    host.commit_exclusive_movie_draw(result);
    assert!(host.planes.exclusive_pixels.is_some());
    assert_eq!(host.scene_movie_presentations().len(), 1);
    assert!(surface.needs_submission(receipt.playback, receipt.sequence)?);
    let wrong_canvas = host.capture_exclusive_movie([4, 4])?.unwrap().draw(&mut Canvas::new(3, 4)?);
    assert!(wrong_canvas.is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn exclusive_movie_reuses_pixels_and_preserves_presentation() -> Result<()> {
    use crate::movie::{MovieFrame, MovieFramePresenter};
    use std::sync::Arc;

    let mut host = MpegMovieHost::new(|_| unreachable!());
    let surface = host.frame_surface();
    let frame = Arc::new(MovieFrame {
        width: 2,
        height: 2,
        presentation_time: 0.5,
        rgba: Arc::from([16, 32, 64, 255, 32, 64, 128, 127, 64, 128, 192, 0, 128, 192, 255, 255]),
    });
    host.show_on_window();
    surface.present(42, frame.clone())?;
    host.set_display_rectangle([-1, 1, 6, 4])?;
    let mut canvas = Canvas::new(8, 6)?;
    assert!(host.draw_exclusive_movie(&mut canvas)?);
    let first = canvas.share_snapshot();
    let first_receipt = host.scene_movie_presentations().remove(0);
    assert_eq!(first.pixel(7, 5)?, Color::BLACK);

    canvas.clear(Color::WHITE);
    assert!(host.draw_exclusive_movie(&mut canvas)?);
    assert!(std::ptr::eq(canvas.pixels(), first.pixels()));
    let repeated = host.scene_movie_presentations().remove(0);
    assert_eq!((repeated.playback, repeated.sequence, repeated.time),
        (first_receipt.playback, first_receipt.sequence, first_receipt.time));

    host.set_display_rectangle([2, 0, 6, 4])?;
    assert!(host.draw_exclusive_movie(&mut canvas)?);
    assert_ne!(canvas, first);
    assert_eq!(canvas.pixel(0, 1)?, Color::BLACK);

    let next = Arc::new(MovieFrame {
        presentation_time: 1.0,
        rgba: Arc::from([255; 16]),
        ..(*frame).clone()
    });
    surface.present(42, next)?;
    assert!(host.draw_exclusive_movie(&mut canvas)?);
    assert_eq!(canvas.pixel(2, 0)?, Color::WHITE);
    let updated = host.scene_movie_presentations().remove(0);
    assert!(updated.sequence > first_receipt.sequence);
    assert_eq!(updated.time, 1.0);

    host.release(42)?;
    assert!(host.planes.exclusive_pixels.is_none());
    assert!(!host.draw_exclusive_movie(&mut canvas)?);
    Ok(())
}
