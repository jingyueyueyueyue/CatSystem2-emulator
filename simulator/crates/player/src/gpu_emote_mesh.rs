//! Indexed hardware triangle coverage followed by ordered integer composition.
//! Folded meshes are split into ordered non-overlapping triangle runs: one UV
//! attachment cannot represent multiple samples at the same pixel at once.
use super::*;
use crate::perf_detail::emote_gpu_encode_elapsed;

const OVERLAP_BINS: usize = 32;
const MAX_BATCH_RUNS: usize = 128;
const MAX_BATCHED_POSES: usize = 4;
pub(super) const MAX_BATCHED_TINTS: usize = MAX_BATCHED_POSES;
const MAX_IN_FLIGHT_MESH_BATCHES: usize = 4;
const MAX_UPLOAD_SLOTS: usize = MAX_BATCHED_POSES * MAX_IN_FLIGHT_MESH_BATCHES;
const MAX_REUSABLE_RASTERS: usize = 16;
const MAX_BATCHED_POSE_UPLOAD: usize = 2 * 1024 * 1024;
const SLOW_MESH_BATCH_PHASE: Duration = Duration::from_millis(8);
const MAX_EXTRA_COVERAGE_BYTES: u64 = 16 * 1024 * 1024;
const PACKED_PAGE_SIDE: u32 = 2048;
const PACKED_BYTES_PER_PIXEL: u64 = 8;
const PACKED_PAGE_PIXELS: u32 = 4 * 1024 * 1024;
const PACKED_TEXTURE_STEP: u32 = 128;
const PACKED_ATLASES: usize = 8;
const PACKED_TILE: u32 = 16;
const PACKED_RUN_WORDS: usize = 16;
const PACKED_PAGE_WORDS: usize = 8;
const MAX_PACKED_TILE_WORDS: usize = 128 * 1024;

fn packed_coverage_enabled() -> bool {
    #[cfg(test)]
    if let Some(enabled) = TEST_PACKED_COVERAGE.get() { return enabled; }
    #[cfg(windows)]
    {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| !std::env::var("CS2_EMOTE_PACKED_COVERAGE").is_ok_and(|value| value == "0"))
    }
    #[cfg(target_os = "android")]
    {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            !super::super::android_property(c"debug.cs2.emote_pack", |value| value == b"0").unwrap_or(false)
        })
    }
}

fn paired_coverage_enabled() -> bool {
    #[cfg(test)]
    if let Some(enabled) = TEST_PAIRED_COVERAGE.get() { return enabled; }
    #[cfg(windows)]
    {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var_os("CS2_EMOTE_PAIRED_COVERAGE").is_some_and(|value| value == "1"))
    }
    #[cfg(target_os = "android")]
    {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| super::super::android_property(c"debug.cs2.emote_pair", |value| value == b"1").unwrap_or(false))
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_PAIRED_COVERAGE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    pub(super) static TEST_PACKED_COVERAGE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub(super) fn enabled() -> bool {
    #[cfg(windows)]
    { !std::env::var("CS2_EMOTE_MESH").is_ok_and(|value| value == "0") }
    #[cfg(target_os = "android")]
    { !super::super::android_property(c"debug.cs2.emote_mesh", |value| value == b"0").unwrap_or(false) }
}

pub(super) fn batch_submissions_enabled() -> bool {
    #[cfg(windows)]
    {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| !std::env::var("CS2_EMOTE_MESH_BATCH").is_ok_and(|value| value == "0"))
    }
    #[cfg(target_os = "android")]
    { true }
}

fn layered_coverage_enabled() -> bool {
    #[cfg(windows)]
    {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| !std::env::var("CS2_EMOTE_MESH_LAYERED").is_ok_and(|value| value == "0"))
    }
    #[cfg(target_os = "android")]
    { !super::super::android_property(c"debug.cs2.emote_mesh_layered", |value| value == b"0").unwrap_or(false) }
}

fn triangle_area(v: [[f64; 4]; 3]) -> f64 {
    (v[1][0] - v[0][0]) * (v[2][1] - v[0][1])
        - (v[1][1] - v[0][1]) * (v[2][0] - v[0][0])
}

fn interiors_overlap(a: [[f64; 4]; 3], b: [[f64; 4]; 3]) -> bool {
    for axis in 0..2 {
        let range = |triangle: [[f64; 4]; 3]| {
            [triangle.iter().map(|v| v[axis]).fold(f64::INFINITY, f64::min),
             triangle.iter().map(|v| v[axis]).fold(f64::NEG_INFINITY, f64::max)]
        };
        let x = range(a); let y = range(b);
        if x[1] <= y[0] || y[1] <= x[0] { return false; }
    }
    let mut shared = [[0.; 4]; 3];
    let mut shared_count = 0;
    for vertex in a {
        if b.iter().any(|v| vertex[..2] == v[..2]) {
            shared[shared_count] = vertex;
            shared_count += 1;
        }
    }
    if shared_count == 2 {
        let edge = &shared[..2];
        let side = |v: &[f64; 4]| (edge[1][0] - edge[0][0]) * (v[1] - edge[0][1])
            - (edge[1][1] - edge[0][1]) * (v[0] - edge[0][0]);
        let p = a.iter().find(|v| !edge.iter().any(|s| v[..2] == s[..2])).map(side);
        let q = b.iter().find(|v| !edge.iter().any(|s| v[..2] == s[..2])).map(side);
        if p.zip(q).is_some_and(|(p, q)| p * q < 0.0) { return false; }
    }
    // Separating axes with equality excluded: a shared edge or vertex is legal.
    for triangle in [a, b] {
        for edge in 0..3 {
            let p = triangle[edge];
            let q = triangle[(edge + 1) % 3];
            let axis = [q[1] - p[1], p[0] - q[0]];
            let project = |v: [f64; 4]| v[0] * axis[0] + v[1] * axis[1];
            let range = |triangle: [[f64; 4]; 3]| {
                let v = triangle.map(project);
                [v.into_iter().fold(f64::INFINITY, f64::min),
                    v.into_iter().fold(f64::NEG_INFINITY, f64::max)]
            };
            let x = range(a);
            let y = range(b);
            if x[1] <= y[0] || y[1] <= x[0] { return false; }
        }
    }
    true
}

fn validate_mesh(mesh: &EmoteSpriteMesh<'_>) -> Result<()> {
    let [columns, rows] = mesh.mesh_dimensions();
    let vertices = (u64::from(columns) + 1) * (u64::from(rows) + 1);
    if vertices != mesh.vertices.len() as u64 || u64::from(columns) * u64::from(rows) > 256 {
        bail!("mesh_topology_limit");
    }
    if mesh.vertices.iter().flatten().any(|v| !v.is_finite() || v.abs() > 1_000_000.0) {
        bail!("mesh_coordinate_precision");
    }
    Ok(())
}

struct CachedRun {
    indices: std::ops::Range<u32>,
    bounds: [f64; 4],
}

fn ordered_runs(triangles: &[[[f64; 4]; 3]]) -> Vec<CachedRun> {
    // Compute broad-phase bounds once, rather than recomputing them for each
    // pair of triangles in a subdivided mesh.
    let bounds: Vec<[f64; 4]> = triangles.iter().map(|triangle| std::array::from_fn(|i| {
        if i < 2 { triangle.iter().map(|v| v[i]).fold(f64::INFINITY, f64::min) }
        else { triangle.iter().map(|v| v[i - 2]).fold(f64::NEG_INFINITY, f64::max) }
    })).collect();
    let visible: Vec<_> = triangles.iter().map(|v| triangle_area(*v).abs() >= 1e-12).collect();
    // A conservative spatial broad phase limits exact SAT tests to nearby
    // triangles. Every bin touched by a triangle is included; order and the
    // exact overlap predicate still decide every run boundary.
    let extent: [f64; 4] = std::array::from_fn(|axis| bounds.iter().map(|v| v[axis])
        .fold(if axis < 2 { f64::INFINITY } else { f64::NEG_INFINITY },
            if axis < 2 { f64::min } else { f64::max }));
    let axis = usize::from(extent[3] - extent[1] > extent[2] - extent[0]);
    let scale = OVERLAP_BINS as f64 / (extent[axis + 2] - extent[axis]).max(1e-12);
    let bins_for = |bounds: [f64; 4]| {
        let bin = |v: f64| (((v - extent[axis]) * scale).floor() as usize).min(OVERLAP_BINS - 1);
        bin(bounds[axis])..=bin(bounds[axis + 2])
    };
    let mut bins: [Vec<usize>; OVERLAP_BINS] = std::array::from_fn(|_| Vec::new());
    let mut visited = vec![usize::MAX; triangles.len()];
    let mut runs = Vec::new();
    let mut start = 0;
    let make_run = |start: usize, end: usize| CachedRun {
        indices: start as u32 * 3..end as u32 * 3,
        bounds: if end - start == triangles.len() { extent } else {
            bounds[start..end].iter().fold([f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY], |a, b|
                [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
        },
    };
    for (i, triangle) in triangles.iter().enumerate() {
        let mut overlap = false;
        if visible[i] {
            'search: for bin in bins_for(bounds[i]) {
                for &j in &bins[bin] {
                    if visited[j] == i { continue; }
                    visited[j] = i;
                    let a = bounds[j]; let b = bounds[i];
                    if a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
                        && interiors_overlap(triangles[j], *triangle)
                    {
                        overlap = true;
                        break 'search;
                    }
                }
            }
        }
        if overlap {
            runs.push(make_run(start, i));
            start = i;
            for bin in &mut bins { bin.clear(); }
        }
        if visible[i] { for bin in bins_for(bounds[i]) { bins[bin].push(i); } }
    }
    if start < triangles.len() { runs.push(make_run(start, triangles.len())); }
    runs
}

pub(super) fn compatible(draws: &[Draw<'_>]) -> Result<()> {
    for draw in draws { validate_mesh(&draw.mesh)?; }
    Ok(())
}

fn coverage_batches(bounds: &[[u32; 4]]) -> Vec<std::ops::Range<usize>> {
    let mut batches = Vec::new();
    let mut start = 0;
    for (i, b) in bounds.iter().enumerate() {
        if i - start == MAX_BATCH_RUNS || bounds[start..i].iter().any(|a| coverage_overlap(a, b))
        {
            batches.push(start..i);
            start = i;
        }
    }
    if start < bounds.len() { batches.push(start..bounds.len()); }
    batches
}

fn coverage_overlap(a: &[u32; 4], b: &[u32; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

#[derive(Debug)]
struct CoverageSchedule {
    ranges: Vec<std::ops::Range<usize>>,
    order: Vec<usize>,
    adjacent_count: usize,
}

impl CoverageSchedule {
    fn new(bounds: &[[u32; 4]], layered: bool) -> Self {
        let ranges = coverage_batches(bounds);
        let adjacent_count = ranges.len();
        if layered {
            let mut order = Vec::with_capacity(bounds.len());
            let mut layers = Vec::with_capacity(adjacent_count);
            for (chunk_index, chunk) in bounds.chunks(MAX_BATCH_RUNS).enumerate() {
                let mut levels = [0; MAX_BATCH_RUNS];
                let mut highest = 0;
                for (index, bounds) in chunk.iter().enumerate() {
                    // A dispatch reads and writes only inside this rectangle.
                    // Every earlier overlapping run must finish first.
                    let mut next_level = 0;
                    for (prior, &level) in chunk[..index].iter().zip(&levels[..index]) {
                        if level >= next_level && coverage_overlap(prior, bounds) {
                            next_level = level + 1;
                        }
                    }
                    levels[index] = next_level;
                    highest = highest.max(next_level);
                }
                let chunk_start = chunk_index * MAX_BATCH_RUNS;
                for level in 0..=highest {
                    let start = order.len();
                    order.extend(levels[..chunk.len()].iter().enumerate().filter_map(|(index, &other)|
                        (other == level).then_some(chunk_start + index)));
                    layers.push(start..order.len());
                }
            }
            if layers.len() < adjacent_count {
                return Self { ranges: layers, order, adjacent_count };
            }
        }
        Self { ranges, order: Vec::new(), adjacent_count }
    }

    fn runs(&self, batch: &std::ops::Range<usize>) -> impl Iterator<Item = usize> + '_ {
        batch.clone().map(|index| self.order.get(index).copied().unwrap_or(index))
    }
}

struct CoverageShelf {
    cursor: u32,
    top: u32,
    height: u32,
}

struct PackedCoverage {
    pages: Vec<PackedCoveragePage>,
    origins: Vec<[u32; 2]>,
}

struct PreparedCoverage {
    atlas_indices: Vec<usize>,
    plan: Option<PackedCoverage>,
}

struct PackedCoveragePage {
    runs: std::ops::Range<usize>,
    atlases: Vec<usize>,
    extent: [u32; 2],
    tile_origin: [u32; 2],
    tile_size: [u32; 2],
    tiles: Vec<u32>,
}

fn place_coverage(
    shelves: &mut Vec<CoverageShelf>, used: &mut [u32; 2], page: [u32; 2], [width, height]: [u32; 2],
) -> Option<[u32; 2]> {
    let shelf = shelves.iter_mut()
        .filter(|s| width <= page[0] - s.cursor && height <= s.height)
        .min_by_key(|s| s.height - height);
    let shelf = match shelf {
        Some(shelf) => shelf,
        None if height <= page[1] - used[1] => {
            shelves.push(CoverageShelf { cursor: 0, top: used[1], height });
            used[1] += height;
            shelves.last_mut().unwrap()
        }
        None => return None,
    };
    let origin = [shelf.cursor, shelf.top];
    shelf.cursor += width;
    used[0] = used[0].max(shelf.cursor);
    Some(origin)
}

fn packed_capacity(extent: [u32; 2], limit: u32) -> [u32; 2] {
    extent.map(|axis| axis.next_multiple_of(PACKED_TEXTURE_STEP).min(limit))
}

fn packed_area([width, height]: [u32; 2]) -> u32 {
    width * height
}

impl PackedCoverage {
    fn new(bounds: &[[u32; 4]], atlas_indices: &[usize], origin: [u32; 2], limit: u32) -> Option<Self> {
        let limit = limit.min(PACKED_PAGE_SIDE);
        let max_width = bounds.iter().map(|b| b[2] - b[0]).max()?;
        let max_height = bounds.iter().map(|b| b[3] - b[1]).max()?;
        let page_width = limit.min(PACKED_PAGE_PIXELS / max_height);
        let page_height = (PACKED_PAGE_PIXELS / page_width).min(limit);
        if max_width > page_width || max_height > page_height {
            return None;
        }
        if let Some(packed) = Self::single_page(bounds, atlas_indices, origin, limit, max_width, page_width) {
            return Some(packed);
        }
        let mut pages = Vec::new();
        let mut origins = Vec::with_capacity(bounds.len());
        let mut shelves = Vec::<CoverageShelf>::new();
        let mut left = MAX_PACKED_TILE_WORDS;
        while origins.len() < bounds.len() {
            let start = origins.len();
            let mut atlases = Vec::with_capacity(PACKED_ATLASES);
            let mut extent = [0; 2];
            shelves.clear();
            for (bound, &atlas) in bounds[start..].iter().zip(&atlas_indices[start..]) {
                if atlases.len() == PACKED_ATLASES && !atlases.contains(&atlas) {
                    break;
                }
                let size = [bound[2] - bound[0], bound[3] - bound[1]];
                let Some(origin) = place_coverage(&mut shelves, &mut extent, [page_width, page_height], size) else {
                    break;
                };
                origins.push(origin);
                if !atlases.contains(&atlas) {
                    atlases.push(atlas);
                }
            }
            let runs = start..origins.len();
            if runs.is_empty() { return None; }
            let page = PackedCoveragePage::new(runs, atlases, extent, &bounds[start..origins.len()], origin, left)?;
            left -= page.tiles.len();
            pages.push(page);
        }
        Some(Self { pages, origins })
    }

    fn single_page(
        bounds: &[[u32; 4]], atlas_indices: &[usize], origin: [u32; 2], limit: u32,
        max_width: u32, page_width: u32,
    ) -> Option<Self> {
        let mut atlases = Vec::with_capacity(PACKED_ATLASES);
        for &atlas in atlas_indices {
            if !atlases.contains(&atlas) {
                if atlases.len() == PACKED_ATLASES { return None; }
                atlases.push(atlas);
            }
        }
        let mut runs: Vec<_> = bounds.iter().enumerate().map(|(index, b)| {
            (index, [b[2] - b[0], b[3] - b[1]])
        }).collect();
        if runs.iter().map(|(_, size)| u64::from(packed_area(*size))).sum::<u64>() > u64::from(PACKED_PAGE_PIXELS) {
            return None;
        }
        runs.sort_unstable_by_key(|&(index, [width, height])| {
            (std::cmp::Reverse(height), std::cmp::Reverse(width), index)
        });
        let mut widths = [max_width.next_multiple_of(PACKED_TEXTURE_STEP).min(page_width), 1024, 1536, page_width];
        widths.sort_unstable();
        let mut shelves = Vec::new();
        let mut origins = vec![[0, 0]; runs.len()];
        let mut best = None;
        let mut best_area = u32::MAX;
        for (index, &width) in widths.iter().enumerate() {
            if width < max_width || width > page_width || (index > 0 && width == widths[index - 1]) {
                continue;
            }
            shelves.clear();
            let page = [width, (PACKED_PAGE_PIXELS / width).min(limit)];
            let mut extent = [0; 2];
            // Only atlas placement is sorted. Tile tables and shaders still
            // visit the same original run indices for ordered composition.
            if runs.iter().any(|&(index, size)| {
                if let Some(origin) = place_coverage(&mut shelves, &mut extent, page, size) {
                    origins[index] = origin;
                    false
                } else {
                    true
                }
            }) {
                continue;
            }
            let area = packed_area(packed_capacity(extent, limit));
            if area < best_area {
                best_area = area;
                best = Some((extent, origins.clone()));
            }
        }
        let (extent, origins) = best?;
        let page = PackedCoveragePage::new(0..bounds.len(), atlases, extent, bounds, origin, MAX_PACKED_TILE_WORDS)?;
        Some(Self { pages: vec![page], origins })
    }
}

impl PackedCoveragePage {
    fn new(
        runs: std::ops::Range<usize>, atlases: Vec<usize>, extent: [u32; 2],
        bounds: &[[u32; 4]], origin: [u32; 2], word_limit: usize,
    ) -> Option<Self> {
        let tiled = |b: &[u32; 4]| [
            (b[0] - origin[0]) / PACKED_TILE,
            (b[1] - origin[1]) / PACKED_TILE,
            (b[2] - origin[0]).div_ceil(PACKED_TILE),
            (b[3] - origin[1]).div_ceil(PACKED_TILE),
        ];
        let [left, top, right, bottom] = bounds.iter().map(tiled)
            .reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])?;
        let tile_size = [right - left, bottom - top];
        let tile_count = tile_size[0] as usize * tile_size[1] as usize;
        if tile_count >= word_limit { return None; }
        let tile_indices = |[x, y, right, bottom]: [u32; 4]| {
            (y..bottom).flat_map(move |y| (x..right).map(move |x| {
                ((y - top) * tile_size[0] + x - left) as usize
            }))
        };
        let mut offsets = vec![0u32; tile_count + 1];
        for bound in bounds {
            for tile in tile_indices(tiled(bound)) {
                offsets[tile + 1] += 1;
            }
        }
        offsets[0] = offsets.len() as u32;
        for i in 1..offsets.len() {
            offsets[i] += offsets[i - 1];
        }
        let words = offsets[tile_count] as usize;
        if words > word_limit { return None; }
        let mut cursor = offsets[..tile_count].to_vec();
        offsets.try_reserve_exact(words - offsets.len()).ok()?;
        offsets.resize(words, 0);
        // Fill each tile in original run order, preserving every stencil and
        // source-over dependency when multiple runs touch the same pixel.
        for (index, bound) in bounds.iter().enumerate() {
            for tile in tile_indices(tiled(bound)) {
                offsets[cursor[tile] as usize] = index as u32;
                cursor[tile] += 1;
            }
        }
        Some(Self { runs, atlases, extent, tile_origin: [left, top], tile_size, tiles: offsets })
    }
}

struct CachedMesh {
    grid: [u32; 2],
    vertices: Box<[[u64; 4]]>,
    bounds: [f64; 4],
    base: [f64; 2],
    indices: Arc<Vec<u32>>,
    runs: Arc<Vec<CachedRun>>,
}

struct IndexedRun {
    indices: std::ops::Range<u32>,
    bounds: [u32; 4],
}

struct IndexedDraw {
    bounds: [u32; 4],
    base: [f64; 2],
    runs: Vec<IndexedRun>,
}

pub(super) struct IndexedGeometry {
    viewport: [u32; 2],
    keys: Vec<Arc<CachedMesh>>,
    bounds: [u32; 4],
    vertices: Vec<u32>,
    indices: Arc<Vec<u32>>,
    draws: Vec<IndexedDraw>,
    coverage: Arc<CoverageSchedule>,
    packed: Option<PreparedCoverage>,
}

impl IndexedGeometry {
    pub(super) fn upload_words(&self, command_stride: usize) -> usize {
        self.draws.iter().map(|draw| draw.runs.len()).sum::<usize>()
            .saturating_mul(command_stride).saturating_add(self.vertices.len()).saturating_add(self.indices.len())
    }

    pub(super) fn active_draws(&self) -> impl Iterator<Item = usize> + '_ {
        self.draws.iter().enumerate().filter_map(|(index, draw)| (!draw.runs.is_empty()).then_some(index))
    }
}

/// Only the preceding pose is retained for each player. Batch preparation has
/// its own aggregate reservation in addition to the per-pose COMMAND_BYTES cap.
#[derive(Default)]
pub(super) struct GeometryCache {
    meshes: Vec<Arc<CachedMesh>>,
    frame: Option<Arc<IndexedGeometry>>,
    hits: usize,
    misses: usize,
}

impl GeometryCache {
    pub(super) fn retained_bytes(&self) -> usize {
        // Count allocated CPU geometry once even when the current frame,
        // mesh slots, or multiple topologies share immutable Arc allocations.
        fn shared_vec<T>(values: &Arc<Vec<T>>, seen: &mut std::collections::HashSet<usize>) -> usize {
            if !seen.insert(Arc::as_ptr(values) as usize) { return 0; }
            size_of::<Vec<T>>() + 2 * size_of::<usize>() + values.capacity() * size_of::<T>()
        }
        let mut seen = std::collections::HashSet::new();
        let mut bytes = self.meshes.capacity() * size_of::<Arc<CachedMesh>>();
        for mesh in self.meshes.iter().chain(self.frame.iter().flat_map(|frame| frame.keys.iter())) {
            if seen.insert(Arc::as_ptr(mesh) as usize) {
                bytes += size_of::<CachedMesh>() + 2 * size_of::<usize>()
                    + mesh.vertices.len() * size_of::<[u64; 4]>()
                    + shared_vec(&mesh.indices, &mut seen) + shared_vec(&mesh.runs, &mut seen);
            }
        }
        if let Some(frame) = &self.frame {
            bytes += size_of::<IndexedGeometry>() + 2 * size_of::<usize>()
                + frame.keys.capacity() * size_of::<Arc<CachedMesh>>()
                + frame.vertices.capacity() * size_of::<u32>()
                + frame.draws.capacity() * size_of::<IndexedDraw>()
                + frame.draws.iter().map(|draw| draw.runs.capacity() * size_of::<IndexedRun>()).sum::<usize>()
                + size_of::<CoverageSchedule>() + 2 * size_of::<usize>()
                + frame.coverage.ranges.capacity() * size_of::<std::ops::Range<usize>>()
                + frame.coverage.order.capacity() * size_of::<usize>()
                + shared_vec(&frame.indices, &mut seen);
            if let Some(packed) = &frame.packed {
                bytes += packed.atlas_indices.capacity() * size_of::<usize>();
                if let Some(plan) = &packed.plan {
                    bytes += plan.origins.capacity() * size_of::<[u32; 2]>()
                        + plan.pages.capacity() * size_of::<PackedCoveragePage>()
                        + plan.pages.iter().map(|page| {
                            page.atlases.capacity() * size_of::<usize>()
                                + page.tiles.capacity() * size_of::<u32>()
                        }).sum::<usize>();
                }
            }
        }
        bytes
    }

    pub(super) fn reservation_bytes(&self, draws: &[Draw<'_>]) -> usize {
        // Indexed-preparation admission estimate: exact retained geometry plus
        // prospective buffers and worst-case overlap scratch. Model/node
        // caches, evaluator work before admission, and GPU resources are separate.
        let prospective = draws.iter().map(|draw| {
            let [columns, rows] = draw.mesh.mesh_dimensions();
            let triangles = columns as usize * rows as usize * 2;
            // Owned vertices reuse the actual evaluated allocation. Exact keys
            // use boxed slices; growing packed/index/run Vecs allow 2x capacity.
            let vertices = draw.mesh.vertices.capacity() * size_of::<[f64; 4]>()
                + draw.mesh.vertices.len() * (size_of::<[u64; 4]>() + 2 * size_of::<[f32; 4]>());
            let indices_and_runs = 4 * size_of::<[u32; 3]>() + 2 * (size_of::<CachedRun>() + size_of::<IndexedRun>()
                + size_of::<std::ops::Range<usize>>() + 2 * size_of::<usize>() + size_of::<[u32; 4]>()
                + size_of::<[u32; 2]>() + size_of::<PackedCoveragePage>() + PACKED_ATLASES * size_of::<usize>());
            let overlap_scratch = size_of::<[[f64; 4]; 3]>() + size_of::<[f64; 4]>()
                + size_of::<usize>() + size_of::<bool>() + 2 * OVERLAP_BINS * size_of::<usize>();
            // Each spatial bin can retain entries for every triangle. Include
            // minimum Vec capacities and allocation headers in addition to 2x growth.
            let minimum_capacities = OVERLAP_BINS * (4 * size_of::<usize>() + size_of::<Vec<usize>>())
                + 8 * size_of::<u32>() + 4 * (size_of::<CachedRun>() + size_of::<IndexedRun>()) + 16 * size_of::<usize>();
            vertices + triangles * (indices_and_runs + overlap_scratch) + minimum_capacities
                + 2 * size_of::<CachedMesh>() + 2 * size_of::<IndexedDraw>()
                + 2 * size_of::<OwnedDraw>() + 2 * size_of::<Draw<'_>>() + size_of::<IndexedGeometry>()
                + 8 * size_of::<Arc<CachedMesh>>() + 2 * draw.mesh.source.len()
        }).fold(0usize, usize::saturating_add);
        let packing = if packed_coverage_enabled() {
            // Resident page tables plus scratch counts, cursors and resize.
            3 * MAX_PACKED_TILE_WORDS * size_of::<u32>()
        } else {
            0
        };
        self.retained_bytes().saturating_add(prospective).saturating_add(packing)
    }

    pub(super) fn counters(&self) -> [usize; 2] { [self.hits, self.misses] }

    pub(super) fn prepare(&mut self, draws: &[Draw<'_>], viewport: CpuViewport) -> Result<Arc<IndexedGeometry>> {
        let keys: Vec<_> = draws.iter().enumerate().map(|(i, draw)| {
            let mesh = &draw.mesh;
            let grid = mesh.mesh_dimensions();
            let prior = self.meshes.get(i);
            if let Some(prior) = prior
                && prior.grid == grid && prior.vertices.len() == mesh.vertices.len()
                && prior.vertices.iter().zip(mesh.vertices.iter()).all(|(a, b)| *a == b.map(f64::to_bits))
            {
                self.hits += 1;
                return prior.clone();
            }
            self.misses += 1;
            // Coverage and ordered overlap runs depend only on exact XY and
            // topology. Animated atlas/UV selection must not redo SAT work.
            let coverage = prior.filter(|prior| prior.grid == grid
                && prior.vertices.len() == mesh.vertices.len()
                && prior.vertices.iter().zip(mesh.vertices.iter()).all(|(a, b)|
                    [a[0], a[1]] == [b[0], b[1]].map(f64::to_bits)));
            let bounds = coverage.map(|prior| prior.bounds).unwrap_or_else(|| std::array::from_fn(|i| {
                let values = mesh.vertices.iter().map(|v| v[i % 2]);
                if i < 2 { values.fold(f64::INFINITY, f64::min) }
                else { values.fold(f64::NEG_INFINITY, f64::max) }
            }));
            let base = std::array::from_fn(|axis| mesh.vertices.iter().map(|v| v[axis + 2])
                .fold(f64::INFINITY, f64::min).floor());
            let indices = prior.filter(|prior| prior.grid == grid).map(|prior| prior.indices.clone())
                .unwrap_or_else(|| Arc::new(mesh.triangle_indices().flatten().map(|v| v as u32).collect()));
            let runs = coverage.map(|prior| prior.runs.clone()).unwrap_or_else(|| {
                let triangles: Vec<_> = indices.chunks_exact(3).map(|ids|
                    [mesh.vertices[ids[0] as usize], mesh.vertices[ids[1] as usize], mesh.vertices[ids[2] as usize]]).collect();
                Arc::new(ordered_runs(&triangles))
            });
            Arc::new(CachedMesh {
                grid, vertices: mesh.vertices.iter().map(|v| v.map(f64::to_bits)).collect(),
                bounds, base, indices, runs,
            })
        }).collect();
        let size = [viewport.width, viewport.height];
        if let Some(frame) = &self.frame
            && frame.viewport == size && frame.keys.len() == keys.len()
            && frame.keys.iter().zip(&keys).all(|(a, b)| Arc::ptr_eq(a, b))
        {
            return Ok(frame.clone());
        }
        let mut bounds = [viewport.width, viewport.height, 0, 0];
        let mut prepared: Vec<_> = keys.iter().map(|mesh| {
            let draw_bounds = std::array::from_fn(|i|
                mesh.bounds[i].ceil().clamp(0., f64::from(size[i % 2])) as u32);
            if draw_bounds[0] < draw_bounds[2] && draw_bounds[1] < draw_bounds[3] {
                extend_bounds(&mut bounds, draw_bounds);
            }
            IndexedDraw { bounds: draw_bounds, base: mesh.base, runs: Vec::new() }
        }).collect();
        let [x, y, right, bottom] = bounds;
        let [width, height] = [right.saturating_sub(x), bottom.saturating_sub(y)];
        let reused_indices = self.frame.as_ref().filter(|frame|
            frame.keys.len() == keys.len()
                && frame.keys.iter().zip(&keys).all(|(a, b)| Arc::ptr_eq(&a.indices, &b.indices))
                && frame.draws.iter().zip(&prepared).all(|(a, b)|
                    (a.bounds[0] < a.bounds[2] && a.bounds[1] < a.bounds[3])
                        == (b.bounds[0] < b.bounds[2] && b.bounds[1] < b.bounds[3])))
            .map(|frame| frame.indices.clone());
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        let mut vertex_words = 0;
        let mut index_words = 0;
        for ((draw, mesh), prepared) in draws.iter().zip(&keys).zip(&prepared) {
            let [left, top, right, bottom] = prepared.bounds;
            if left < right && top < bottom {
                vertex_words += draw.mesh.vertices.len() * 4;
                index_words += mesh.indices.len();
            }
        }
        // Reserve the packed pose once. Growing the vertex vector in the
        // inner loop can retain the old and new allocations during realloc.
        vertices.try_reserve_exact(vertex_words).context("reserve E-mote packed vertices")?;
        if reused_indices.is_none() {
            indices.try_reserve_exact(index_words).context("reserve E-mote packed indices")?;
        }
        let mut index_count = 0;
        for ((draw, mesh), prepared) in draws.iter().zip(&keys).zip(&mut prepared) {
            let [left, top, right, bottom] = prepared.bounds;
            if left >= right || top >= bottom { continue; }
            let first_vertex = vertices.len() as u32 / 4;
            let first_index = index_count;
            index_count += mesh.indices.len() as u32;
            for vertex in draw.mesh.vertices.iter() {
                vertices.extend([
                    ((vertex[0] - f64::from(x) + 0.5) / f64::from(width) * 2.0 - 1.0) as f32,
                    (1.0 - (vertex[1] - f64::from(y) + 0.5) / f64::from(height) * 2.0) as f32,
                    (vertex[2] - mesh.base[0]) as f32, (vertex[3] - mesh.base[1]) as f32,
                ].map(f32::to_bits));
            }
            if reused_indices.is_none() { indices.extend(mesh.indices.iter().map(|v| v + first_vertex)); }
            prepared.runs = mesh.runs.iter().filter_map(|run| {
                // Leave a pixel around the tighter bounds for hardware's
                // subpixel setup, then intersect with the original scissor.
                let bounds = std::array::from_fn(|axis| {
                    let edge = run.bounds[axis].ceil();
                    if axis < 2 { ((edge - 1.) as u32).max(prepared.bounds[axis]) }
                    else { ((edge + 1.) as u32).min(prepared.bounds[axis]) }
                });
                (bounds[0] < bounds[2] && bounds[1] < bounds[3]).then_some(IndexedRun {
                    indices: run.indices.start + first_index..run.indices.end + first_index,
                    bounds,
                })
            }).collect();
        }
        let indices = reused_indices.unwrap_or_else(|| Arc::new(indices));
        let run_bounds: Vec<_> = prepared.iter().flat_map(|draw| draw.runs.iter().map(|run| run.bounds)).collect();
        let coverage = Arc::new(CoverageSchedule::new(&run_bounds, layered_coverage_enabled()));
        let packed = (packed_coverage_enabled() && coverage.ranges.len() > 1).then(|| {
            let mut textures = Vec::new();
            let mut atlas_indices = Vec::new();
            let mut run_atlases = Vec::with_capacity(run_bounds.len());
            for (draw, info) in draws.iter().zip(&prepared) {
                if info.runs.is_empty() { continue; }
                let slot = texture_slot(&mut textures, draw.mesh.texture);
                atlas_indices.push(slot);
                run_atlases.extend(std::iter::repeat_n(slot, info.runs.len()));
            }
            let plan = PackedCoverage::new(&run_bounds, &run_atlases, [x, y], PACKED_PAGE_SIDE);
            PreparedCoverage { atlas_indices, plan }
        });
        self.meshes = keys.clone();
        let frame = Arc::new(IndexedGeometry { viewport: size, keys, bounds, vertices, indices, draws: prepared, coverage, packed });
        self.frame = Some(frame.clone());
        Ok(frame)
    }
}

fn texture_slot<'a>(textures: &mut Vec<&'a CpuTexture>, texture: &'a CpuTexture) -> usize {
    if let Some(slot) = textures.iter().position(|&other| std::ptr::eq(other, texture)) {
        return slot;
    }
    let slot = textures.len();
    textures.push(texture);
    slot
}

pub(super) struct MeshRaster {
    raster: wgpu::RenderPipeline,
    composite: wgpu::ComputePipeline,
    composite_layout: wgpu::BindGroupLayout,
    atlas_layout: wgpu::BindGroupLayout,
    stencil: wgpu::Buffer,
    uploads: Vec<MeshUpload>,
    pub(super) submission: Arc<MeshSubmission>,
    pub(super) geometry_upload_bytes: u64,
    pub(super) encoding_counts: [usize; 3],
    geometry: GeometryCache,
    coverage: Option<(wgpu::Texture, wgpu::TextureView)>,
    coverage_region_width: u32,
    pub(super) coverage_stamp: u32,
    poses: u64,
    packed: Option<PackedMesh>,
    payload: PackedPayload,
    index_cache: std::collections::VecDeque<(Arc<Vec<u32>>, wgpu::Buffer)>,
    raster_cache: std::collections::VecDeque<IndexedRaster>,
    composite_bindings: std::collections::VecDeque<MeshCompositeBinding>,
}

struct MeshUpload {
    commands: wgpu::Buffer,
    vertices: wgpu::Buffer,
    prior_vertices: Vec<u32>,
    resident_geometry: Weak<IndexedGeometry>,
}

struct MeshCompositeBinding {
    commands: wgpu::Buffer,
    coverage: wgpu::TextureView,
    output: Weak<wgpu::Buffer>,
    output_bytes: u64,
    stencil: wgpu::Buffer,
    binding: wgpu::BindGroup,
}

struct PackedMesh {
    raster: wgpu::RenderPipeline,
    composite: wgpu::ComputePipeline,
    composite_layout: wgpu::BindGroupLayout,
    atlas_layout: wgpu::BindGroupLayout,
    coverage: std::collections::VecDeque<(wgpu::Texture, wgpu::TextureView)>,
    composite_bindings: std::collections::VecDeque<PackedCompositeBinding>,
    atlas_bindings: std::collections::VecDeque<(Vec<wgpu::TextureView>, wgpu::BindGroup)>,
}

struct PackedCompositeBinding {
    commands: wgpu::Buffer,
    coverage: wgpu::TextureView,
    output: wgpu::Buffer,
    stencil: wgpu::Buffer,
    command_bytes: u64,
    binding: wgpu::BindGroup,
}

// Device poses may be read from another thread. Hold the submission lock
// while encoding so a reader cannot release an upload slot in mid-command.
#[derive(Debug)]
pub(in crate::gpu_raster) struct MeshSubmission<F = wgpu::SubmissionIndex> {
    pending: Mutex<MeshSubmissions<F>>,
    polling: AtomicBool,
    failed: AtomicBool,
    needs_flush: AtomicBool,
}

impl<F> Default for MeshSubmission<F> {
    fn default() -> Self {
        Self {
            pending: Mutex::new(MeshSubmissions::default()),
            polling: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            needs_flush: AtomicBool::new(false),
        }
    }
}

#[derive(Debug)]
struct MeshSubmissions<F = wgpu::SubmissionIndex> {
    batch: Option<MeshCommandBatch>,
    in_flight: VecDeque<(F, u32)>,
    submitting: Option<Arc<PendingMeshSubmit<F>>>,
    failed: bool,
}

impl<F> Default for MeshSubmissions<F> {
    fn default() -> Self {
        Self { batch: None, in_flight: VecDeque::new(), submitting: None, failed: false }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MeshPollOutcome {
    Complete,
    Pending,
    Busy,
}

struct MeshPollOwner<'a>(&'a AtomicBool);

impl Drop for MeshPollOwner<'_> {
    fn drop(&mut self) { self.0.store(false, Ordering::Release); }
}

impl<F> MeshSubmission<F> {
    fn lock_pending(&self) -> std::sync::MutexGuard<'_, MeshSubmissions<F>> {
        self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn try_poll_owner(&self) -> Option<MeshPollOwner<'_>> {
        self.polling.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok().map(|_| MeshPollOwner(&self.polling))
    }

    fn finish_submit(&self) -> bool {
        loop {
            let submitting = {
                let pending = self.lock_pending();
                if pending.failed {
                    self.failed.store(true, Ordering::Relaxed);
                    return false;
                }
                pending.submitting.clone()
            };
            let Some(submitting) = submitting else { return true; };
            let receipt = submitting.receipt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            {
                let pending = self.lock_pending();
                if pending.failed {
                    self.failed.store(true, Ordering::Relaxed);
                    return false;
                }
                if pending.submitting.as_ref().is_none_or(|current| !Arc::ptr_eq(current, &submitting)) {
                    continue;
                }
            }
            let wait_started = Instant::now();
            let submission = receipt.recv();
            emote_gpu_encode_elapsed(wait_started.elapsed());
            let mut pending = self.lock_pending();
            match submission {
                Ok(submission) => {
                    let Some(completed) = pending.submitting.take() else {
                        pending.failed = true;
                        self.failed.store(true, Ordering::Relaxed);
                        return false;
                    };
                    pending.in_flight.push_back((submission, completed.uploads));
                    return true;
                }
                Err(_) => {
                    pending.failed = true;
                    self.failed.store(true, Ordering::Relaxed);
                    return false;
                }
            }
        }
    }

    fn retire_with(&self, wait: Duration, mut finished: impl FnMut(&F, Duration) -> bool) -> MeshPollOutcome
    where F: Clone {
        let Some(_owner) = self.try_poll_owner() else { return MeshPollOutcome::Busy; };
        let mut wait = wait;
        loop {
            let submission = {
                let pending = self.lock_pending();
                let Some((submission, _)) = pending.in_flight.front() else { return MeshPollOutcome::Complete; };
                submission.clone()
            };
            if !finished(&submission, wait) { return MeshPollOutcome::Pending; }
            self.lock_pending().in_flight.pop_front();
            wait = Duration::ZERO;
        }
    }
}

impl<F> MeshSubmissions<F> {
    fn try_finish_submit(&mut self) -> bool {
        if self.failed { return false; }
        let Some(submitting) = self.submitting.clone() else { return true; };
        let receipt = match submitting.receipt.try_lock() {
            Ok(receipt) => receipt,
            Err(std::sync::TryLockError::WouldBlock) => return false,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        };
        match receipt.try_recv() {
            Ok(submission) => {
                let uploads = self.submitting.take().unwrap().uploads;
                self.in_flight.push_back((submission, uploads));
            }
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                // The worker may have submitted before losing its receipt.
                // Retain its slot mask and stop admission until this whole
                // device/session is rebuilt; no fence permits slot reuse.
                self.failed = true;
                return false;
            }
        }
        true
    }

    fn reserved_uploads(&self) -> u32 {
        let reserved = self.batch.as_ref().map_or(0, |batch| batch.uploads);
        let reserved = reserved | self.submitting.as_ref().map_or(0, |pending| pending.uploads);
        self.in_flight.iter().fold(reserved, |used, (_, slots)| used | slots)
    }

    fn next_slot(&self) -> usize { self.reserved_uploads().trailing_ones() as usize }
}

#[derive(Debug)]
struct PendingMeshSubmit<F = wgpu::SubmissionIndex> {
    receipt: Mutex<mpsc::Receiver<F>>,
    uploads: u32,
}

enum GpuSubmitWork {
    Mesh {
        batch: MeshCommandBatch,
        queue: wgpu::Queue,
        receipt: mpsc::Sender<wgpu::SubmissionIndex>,
    },
    Atlas(super::AtlasUploadWork),
}

fn mesh_submit_worker() -> Option<&'static mpsc::SyncSender<GpuSubmitWork>> {
    static WORKER: OnceLock<Option<mpsc::SyncSender<GpuSubmitWork>>> = OnceLock::new();
    WORKER.get_or_init(|| {
        #[cfg(windows)]
        if std::env::var_os("CS2_EMOTE_ASYNC_SUBMIT").is_some_and(|value| value == "0") {
            return None;
        }
        let (send, receive) = mpsc::sync_channel::<GpuSubmitWork>(1);
        std::thread::Builder::new().name("CS2 E-mote GPU submit".into()).spawn(move || {
            while let Ok(work) = receive.recv() {
                match work {
                    GpuSubmitWork::Mesh { batch, queue, receipt } => {
                        let (submission, _, _) = batch.submit(&queue);
                        let _ = receipt.send(submission);
                    }
                    GpuSubmitWork::Atlas(upload) => {
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| upload.submit())).is_err() {
                            report("emote_atlas_scene_worker_failed");
                        }
                    }
                }
            }
        }).ok().map(|_| send)
    }).as_ref()
}

#[cfg(target_os = "android")]
pub(super) fn android_async_submit_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| super::super::android_property(c"debug.cs2.emote_async", |value| value != b"0").unwrap_or(true))
        && mesh_submit_worker().is_some()
}

pub(super) fn atlas_upload_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        #[cfg(target_os = "android")]
        return super::super::android_property(c"debug.cs2.emote_atlas", |value| value != b"0").unwrap_or(true);
        #[cfg(windows)]
        return !std::env::var_os("CS2_EMOTE_ASYNC_ATLAS").is_some_and(|value| value == "0");
    })
        && mesh_submit_worker().is_some()
}

pub(super) fn enqueue_atlas_upload(work: super::AtlasUploadWork) -> bool {
    mesh_submit_worker().is_some_and(|worker| worker.try_send(GpuSubmitWork::Atlas(work)).is_ok())
}

pub(super) fn mesh_async_encode_enabled() -> bool {
    #[cfg(target_os = "android")]
    return BACKGROUND_BATCH.get() && android_async_submit_enabled();
    #[cfg(windows)]
    {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("CS2_EMOTE_ASYNC_ENCODE").is_some_and(|value| value == "1"))
        && mesh_submit_worker().is_some()
    }
}

#[derive(Debug)]
struct MeshRunCommand {
    indices: std::ops::Range<u32>,
    scissor: [u32; 4],
    stamp: u32,
    atlas: usize,
    command_offset: u32,
}

#[derive(Debug)]
struct MeshPoseCommands {
    raster: wgpu::RenderPipeline,
    composite: wgpu::ComputePipeline,
    coverage_view: Option<wgpu::TextureView>,
    coverage: Arc<CoverageSchedule>,
    clear_coverage: bool,
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
    output: Arc<wgpu::Buffer>,
    stencil: Option<wgpu::Buffer>,
    bytes: u64,
    size: [u32; 2],
    second_region_x: u32,
    composite_binding: Option<wgpu::BindGroup>,
    atlases: Vec<wgpu::BindGroup>,
    runs: Vec<MeshRunCommand>,
    packed: Option<PackedPoseCommands>,
}

#[derive(Debug)]
struct PackedPoseCommands {
    raster: wgpu::RenderPipeline,
    composite: wgpu::ComputePipeline,
    coverage: wgpu::TextureView,
    commands: wgpu::Buffer,
    transforms: u64,
    pages: Vec<PackedPageCommands>,
    binding: wgpu::BindGroup,
}

#[derive(Debug)]
struct PackedPageCommands {
    extent: [u32; 2],
    draws: Vec<(std::ops::Range<u32>, [u32; 4])>,
    atlas: wgpu::BindGroup,
    offset: u32,
    dispatch: [u32; 2],
    first_run: u32,
}

#[derive(Debug)]
pub(super) struct MeshTintCommands {
    pub(super) pipeline: wgpu::ComputePipeline,
    pub(super) binding: wgpu::BindGroup,
    pub(super) size: [u32; 2],
}

impl MeshTintCommands {
    fn record(&self, encoder: &mut wgpu::CommandEncoder) {
        encode_fade(encoder, &self.pipeline, &self.binding, self.size);
    }
}

impl MeshPoseCommands {
    fn record(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.clear_buffer(&self.output, 0, Some(self.bytes));
        if let Some(stencil) = &self.stencil {
            encoder.clear_buffer(stencil, 0, Some(self.bytes));
        }
        if let Some(packed) = &self.packed {
            packed.record(encoder, &self.vertices, &self.indices);
            return;
        }
        let group_size = if self.second_region_x == 0 { 1 } else { 2 };
        for (group_index, group) in self.coverage.ranges.chunks(group_size).enumerate() {
            // Intersecting writes keep their coverage/composition barriers.
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("CS2 ordered indexed E-mote meshes"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: self.coverage_view.as_ref().unwrap(), depth_slice: None, resolve_target: None,
                        ops: wgpu::Operations {
                            load: if self.clear_coverage && group_index == 0 {
                                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                            } else {
                                wgpu::LoadOp::Load
                            },
                            store: wgpu::StoreOp::Store,
                        },
                    })], ..Default::default()
                });
                pass.set_pipeline(&self.raster);
                pass.set_vertex_buffer(0, self.vertices.slice(..));
                pass.set_index_buffer(self.indices.slice(..), wgpu::IndexFormat::Uint32);
                for (region, batch) in group.iter().enumerate() {
                    let offset = region as u32 * self.second_region_x;
                    pass.set_viewport(offset as f32, 0., self.size[0] as f32, self.size[1] as f32, 0., 1.);
                    for index in self.coverage.runs(batch) {
                        let run = &self.runs[index];
                        let [x, y, width, height] = run.scissor;
                        pass.set_scissor_rect(x + offset, y, width, height);
                        pass.draw_indexed(run.indices.clone(), 0, run.stamp..run.stamp + 1);
                    }
                }
            }
            for batch in group {
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&self.composite);
                let mut current_atlas = None;
                for index in self.coverage.runs(batch) {
                    let run = &self.runs[index];
                    if current_atlas != Some(run.atlas) {
                        pass.set_bind_group(1, &self.atlases[run.atlas], &[]);
                        current_atlas = Some(run.atlas);
                    }
                    pass.set_bind_group(0, self.composite_binding.as_ref().unwrap(), &[run.command_offset]);
                    pass.dispatch_workgroups(run.scissor[2].div_ceil(8), run.scissor[3].div_ceil(8), 1);
                }
            }
        }
    }
}

impl PackedPoseCommands {
    fn record(&self, encoder: &mut wgpu::CommandEncoder, vertices: &wgpu::Buffer, indices: &wgpu::Buffer) {
        for page in &self.pages {
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("CS2 E-mote packed coverage"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &self.coverage, depth_slice: None, resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                pass.set_pipeline(&self.raster);
                pass.set_vertex_buffer(0, vertices.slice(..));
                pass.set_vertex_buffer(1, self.commands.slice(..self.transforms));
                pass.set_index_buffer(indices.slice(..), wgpu::IndexFormat::Uint32);
                pass.set_viewport(0., 0., page.extent[0] as f32, page.extent[1] as f32, 0., 1.);
                for (index, (range, [x, y, width, height])) in page.draws.iter().enumerate() {
                    let instance = page.first_run + index as u32;
                    pass.set_scissor_rect(*x, *y, *width, *height);
                    pass.draw_indexed(range.clone(), 0, instance..instance + 1);
                }
            }
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("CS2 E-mote packed composition"), ..Default::default()
            });
            pass.set_pipeline(&self.composite);
            pass.set_bind_group(0, &self.binding, &[page.offset]);
            pass.set_bind_group(1, &page.atlas, &[]);
            pass.dispatch_workgroups(page.dispatch[0], page.dispatch[1], 1);
        }
    }
}

#[derive(Debug)]
enum MeshBatchCommands {
    Recording(wgpu::CommandEncoder),
    Deferred { device: wgpu::Device, poses: Vec<MeshPoseCommands>, tints: Vec<MeshTintCommands> },
}

#[derive(Debug)]
struct MeshCommandBatch {
    commands: MeshBatchCommands,
    outputs: Vec<Arc<wgpu::Buffer>>,
    uploads: u32,
    poses: usize,
    tints: usize,
    coverage_passes: usize,
    coverage_raster_passes: usize,
    coverage_extra_bytes: u64,
    encode_time: Duration,
    sample_log: bool,
    profile: Option<crate::perf_detail::GpuCommandContext>,
}

impl MeshCommandBatch {
    fn new(device: &wgpu::Device, defer_recording: bool) -> Self {
        let commands = if defer_recording {
            MeshBatchCommands::Deferred { device: device.clone(), poses: Vec::new(), tints: Vec::new() }
        } else {
            MeshBatchCommands::Recording(crate::gpu_raster::profiled_command_encoder(&device, &Default::default()))
        };
        Self {
            commands,
            outputs: Vec::new(),
            uploads: 0,
            poses: 0,
            tints: 0,
            coverage_passes: 0,
            coverage_raster_passes: 0,
            coverage_extra_bytes: 0,
            encode_time: Duration::ZERO,
            sample_log: false,
            profile: crate::perf_detail::gpu_command_context(),
        }
    }

    fn defer_recording(&self) -> bool {
        match &self.commands {
            MeshBatchCommands::Recording(_) => false,
            MeshBatchCommands::Deferred { .. } => true,
        }
    }

    fn record(&mut self, pose: MeshPoseCommands) -> Duration {
        match &mut self.commands {
            MeshBatchCommands::Recording(encoder) => {
                let started = Instant::now();
                pose.record(encoder);
                started.elapsed()
            }
            MeshBatchCommands::Deferred { poses, .. } => {
                poses.push(pose);
                Duration::ZERO
            }
        }
    }

    fn record_tint(&mut self, tint: MeshTintCommands) {
        match &mut self.commands {
            MeshBatchCommands::Recording(encoder) => {
                let started = Instant::now();
                tint.record(encoder);
                self.encode_time += started.elapsed();
            }
            MeshBatchCommands::Deferred { tints, .. } => tints.push(tint),
        }
        self.tints += 1;
    }

    fn submit(self, queue: &wgpu::Queue) -> (wgpu::SubmissionIndex, Duration, Duration) {
        self.submit_followed_by(queue, [])
    }

    fn submit_followed_by(self, queue: &wgpu::Queue, after: impl IntoIterator<Item = wgpu::CommandBuffer>)
        -> (wgpu::SubmissionIndex, Duration, Duration) {
        let _profile = self.profile.clone().map(crate::perf_detail::GpuCommandContext::enter);
        let deferred = self.defer_recording();
        let (encoder, record_time) = match self.commands {
            MeshBatchCommands::Recording(encoder) => (encoder, Duration::ZERO),
            MeshBatchCommands::Deferred { device, poses, tints } => {
                let started = Instant::now();
                let mut encoder = crate::gpu_raster::profiled_command_encoder(&device, &Default::default());
                for pose in poses { pose.record(&mut encoder); }
                for tint in tints { tint.record(&mut encoder); }
                (encoder, started.elapsed())
            }
        };
        #[cfg(windows)]
        let thread_before_finish = mesh_thread_cpu_time();
        let finish_started = Instant::now();
        let commands = encoder.finish();
        let finish_time = finish_started.elapsed();
        #[cfg(windows)]
        let thread_before_submit = thread_before_finish.and_then(|_| mesh_thread_cpu_time());
        let submit_started = Instant::now();
        let submission = crate::gpu_raster::submit_gpu_commands(queue, std::iter::once(commands).chain(after));
        let submit_time = submit_started.elapsed();
        let record_time_total = self.encode_time + record_time;
        let slow = [record_time_total, finish_time, submit_time].into_iter()
            .any(|time| time > SLOW_MESH_BATCH_PHASE);
        #[cfg(windows)]
        let thread_cpu = thread_before_finish.zip(thread_before_submit)
            .filter(|_| slow)
            .and_then(|(before_finish, before_submit)| mesh_thread_cpu_time().map(|after_submit| (
                before_submit.saturating_sub(before_finish) / 10,
                after_submit.saturating_sub(before_submit) / 10,
            )));
        if self.sample_log || slow {
            report(&format!(
                "emote_mesh_batch poses={} tints={} cpu_encode_us={} cpu_submit_us={} submits=1 cpu_record_us={} cpu_finish_us={} slow={} coverage_passes={} deferred_recording={} coverage_raster_passes={} coverage_compute_passes={} coverage_extra_bytes={}",
                self.poses, self.tints, (record_time_total + finish_time).as_micros(), submit_time.as_micros(),
                record_time_total.as_micros(), finish_time.as_micros(), u32::from(slow), self.coverage_passes,
                u32::from(deferred), self.coverage_raster_passes, self.coverage_passes, self.coverage_extra_bytes,
            ));
        }
        #[cfg(windows)]
        if let Some((finish_us, submit_us)) = thread_cpu {
            report(&format!("emote_mesh_thread_cpu poses={} finish_thread_us={} submit_thread_us={}",
                self.poses, finish_us, submit_us));
        }
        (submission, record_time + finish_time, submit_time)
    }

    fn submit_deferred(self, queue: &wgpu::Queue) -> wgpu::SubmissionIndex {
        // Per-pose timing ended after command recording. Charge the
        // shared encoder finalization and submission to this frame.
        let (submission, finish_time, submit_time) = self.submit(queue);
        emote_gpu_encode_elapsed(finish_time + submit_time);
        submission
    }
}

#[cfg(windows)]
fn mesh_thread_cpu_time() -> Option<u64> {
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    impl FileTime {
        fn ticks(&self) -> u64 {
            u64::from(self.high) << 32 | u64::from(self.low)
        }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> isize;
        fn GetThreadTimes(thread: isize, created: *mut FileTime, exited: *mut FileTime,
            kernel: *mut FileTime, user: *mut FileTime) -> i32;
    }

    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var("CS2_EMOTE_MESH_THREAD_TIME").is_ok_and(|value| value == "1")) {
        return None;
    }
    let [mut created, mut exited, mut kernel, mut user] = std::array::from_fn(|_| FileTime::default());
    // The current thread pseudo-handle is valid for the caller and needs no close.
    let ok = unsafe { GetThreadTimes(GetCurrentThread(), &mut created, &mut exited, &mut kernel, &mut user) };
    (ok != 0).then(|| kernel.ticks() + user.ticks())
}

impl<F> MeshSubmission<F> {
    fn try_finish_submit(&self) -> bool {
        let Ok(mut pending) = self.pending.try_lock() else { return false; };
        let finished = pending.try_finish_submit();
        if pending.failed { self.failed.store(true, Ordering::Relaxed); }
        finished
    }
}

impl MeshSubmission {
    pub(super) fn record_tint(&self, source: &Arc<wgpu::Buffer>, output: &Arc<wgpu::Buffer>,
        build: impl FnOnce(usize) -> MeshTintCommands,
    ) -> bool {
        let mut pending = self.lock_pending();
        let Some(batch) = pending.batch.as_mut().filter(|batch| batch.tints < MAX_BATCHED_TINTS
            && batch.outputs.iter().any(|buffer| Arc::ptr_eq(buffer, source))) else { return false; };
        let tint = build(batch.tints);
        batch.record_tint(tint);
        // Both leases outlive recording and stay out of the reusable pools
        // until the shared submission consumes these commands.
        batch.outputs.push(output.clone());
        true
    }

    fn retire(&self, device: &wgpu::Device, wait: Duration) -> MeshPollOutcome {
        self.retire_with(wait, |submission, wait| gpu_submission_finished(device, submission, wait))
    }

    pub(in crate::gpu_raster) fn submit_with_scene(&self, queue: &wgpu::Queue,
        scene: impl IntoIterator<Item = wgpu::CommandBuffer>) -> bool {
        if !self.finish_submit() { return false; }
        let mut pending = self.lock_pending();
        if let Some(batch) = pending.batch.take() {
            let uploads = batch.uploads;
            let (fence, finish_time, submit_time) = batch.submit_followed_by(queue, scene);
            emote_gpu_encode_elapsed(finish_time + submit_time);
            pending.in_flight.push_back((fence, uploads));
        } else {
            crate::gpu_raster::submit_gpu_commands(queue, scene);
        }
        self.needs_flush.store(false, Ordering::Release);
        true
    }

    #[cfg(target_os = "android")]
    pub(super) fn has_unsealed_batch(&self) -> bool { self.lock_pending().batch.is_some() }

    pub(super) fn is_failed(&self) -> bool { self.failed.load(Ordering::Relaxed) }
    /// Interactive preflight does not wait for a worker or a GPU fence. The
    /// pending batch itself consumes a queue position, even before submission.
    pub(super) fn can_start_pose(&self, device: &wgpu::Device, upload_words: usize) -> bool {
        if !self.try_finish_submit() { return false; }
        self.retire(device, Duration::ZERO);
        let Ok(pending) = self.pending.try_lock() else { return false; };
        if pending.failed || pending.submitting.is_some() { return false; }
        let defer = batching() && !CAPTURING.get() && batch_submissions_enabled()
            && upload_words <= MAX_BATCHED_POSE_UPLOAD / size_of::<u32>();
        admits_pose(pending.in_flight.len(), pending.batch.as_ref().map(|batch| batch.poses), defer)
    }

    /// The scene prefix can compose while an independent set of pose outputs
    /// is finalized. A pose consumer flushes before reading those outputs.
    pub(super) fn seal(&self, queue: &wgpu::Queue, allow_background: bool) {
        if allow_background && let Some(worker) = mesh_submit_worker() {
            if !self.finish_submit() { return; }
            let mut pending = self.lock_pending();
            if let Some(batch) = pending.batch.take() {
                let uploads = batch.uploads;
                let (send, receipt) = mpsc::channel();
                let work = GpuSubmitWork::Mesh { batch, queue: queue.clone(), receipt: send };
                match worker.try_send(work) {
                    Ok(()) => pending.submitting = Some(Arc::new(PendingMeshSubmit {
                        receipt: Mutex::new(receipt), uploads,
                    })),
                    Err(mpsc::TrySendError::Full(work) | mpsc::TrySendError::Disconnected(work)) => {
                        let batch = match work {
                            GpuSubmitWork::Mesh { batch, .. } => batch,
                            GpuSubmitWork::Atlas(_) => unreachable!(),
                        };
                        pending.in_flight.push_back((batch.submit_deferred(queue), uploads));
                    }
                }
            }
            return;
        }
        self.flush(queue);
    }

    pub(super) fn flush(&self, queue: &wgpu::Queue) -> bool {
        // A completed scene batch is consumed by every actor. Once submitted,
        // those consumers need neither a mutex nor another submission receipt.
        if !self.needs_flush.load(Ordering::Acquire) {
            return !self.failed.load(Ordering::Relaxed);
        }
        if !self.finish_submit() { return false; }
        let mut pending = self.lock_pending();
        if let Some(batch) = pending.batch.take() {
            let uploads = batch.uploads;
            pending.in_flight.push_back((batch.submit_deferred(queue), uploads));
        }
        self.needs_flush.store(false, Ordering::Release);
        true
    }

    pub(super) fn can_start_batch(&self, device: &wgpu::Device) -> bool {
        if !self.try_finish_submit() { return false; }
        self.retire(device, Duration::ZERO);
        let Ok(pending) = self.pending.try_lock() else { return false; };
        let reserved = pending.in_flight.len() + usize::from(pending.batch.is_some());
        let reserved = reserved + usize::from(pending.submitting.is_some());
        reserved < MAX_IN_FLIGHT_MESH_BATCHES
    }

    #[cfg(test)]
    pub(super) fn pending_poses(&self) -> usize {
        self.lock_pending().batch.as_ref().map_or(0, |batch| batch.poses)
    }
}

fn admits_pose(in_flight: usize, pending_poses: Option<usize>, defer: bool) -> bool {
    let append = defer && pending_poses.is_some_and(|poses| poses < MAX_BATCHED_POSES);
    in_flight < MAX_IN_FLIGHT_MESH_BATCHES
        && (append || in_flight + usize::from(pending_poses.is_some()) < MAX_IN_FLIGHT_MESH_BATCHES)
}

fn backpressure_wait(in_flight: usize, capturing: bool) -> Option<Duration> {
    (in_flight >= MAX_IN_FLIGHT_MESH_BATCHES && capturing).then_some(ATLAS_UPLOAD_WINDOW)
}

struct MeshMaterial<'a> {
    texture: &'a CpuTexture,
    opacity: f64,
    stencil: Stencil,
    reference: u8,
    operation: Option<CpuStencilWrite>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RasterMaterial {
    texture: usize,
    opacity: u64,
    stencil: Stencil,
    reference: u8,
    operation: Option<CpuStencilWrite>,
}

impl MeshMaterial<'_> {
    fn raster_material(&self) -> RasterMaterial {
        RasterMaterial {
            texture: std::ptr::from_ref(self.texture) as usize, opacity: self.opacity.to_bits(),
            stencil: self.stencil, reference: self.reference, operation: self.operation,
        }
    }
}

struct IndexedRaster {
    model: Weak<CpuMotionModel>,
    geometry: Weak<IndexedGeometry>,
    coverage_mode: [bool; 2],
    materials: Vec<RasterMaterial>,
    frame: cs2_runtime::emote::EmoteFrameIdentity,
}

impl IndexedRaster {
    fn reuse(&self, model: &Arc<CpuMotionModel>, geometry: &Arc<IndexedGeometry>,
        materials: &[MeshMaterial<'_>], coverage_mode: [bool; 2],
    ) -> Option<EmoteRasterFrame> {
        // The model owns each texture. The geometry identity covers the viewport,
        // exact XY/UV bits and primitive order, including mask runs.
        if !std::ptr::eq(self.model.as_ptr(), Arc::as_ptr(model))
            || !std::ptr::eq(self.geometry.as_ptr(), Arc::as_ptr(geometry))
            || self.coverage_mode != coverage_mode
            || !self.materials.iter().copied()
                .eq(geometry.active_draws().map(|index| materials[index].raster_material()))
        {
            return None;
        }
        self.frame.upgrade().filter(EmoteRasterFrame::is_valid)
    }
}

impl MeshRaster {
    pub(super) fn new(device: &wgpu::Device) -> Result<Self> {
        let validation = crate::gpu_raster::lock_validation_scope();
        device.push_error_scope(wgpu::ErrorFilter::Validation);
        let source = format!("{}\n{}", include_str!("gpu_emote.wgsl"), include_str!("gpu_emote_mesh.wgsl"));
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("CS2 indexed E-mote"), source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let constants = &[("track_repairs", 0.0)];
        let make_raster = |packed| device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("CS2 E-mote indexed coverage"), layout: None,
            vertex: wgpu::VertexState {
                module: &module, entry_point: Some(if packed { "mesh_packed_vertex" } else { "mesh_vertex" }),
                compilation_options: Default::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: 16, step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2],
                }, wgpu::VertexBufferLayout {
                    array_stride: 16, step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![2 => Float32x2, 3 => Float32x2],
                }][..if packed { 2 } else { 1 }],
            },
            primitive: wgpu::PrimitiveState { cull_mode: None, ..Default::default() },
            depth_stencil: None, multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module, entry_point: Some(if packed { "mesh_packed_fragment" } else { "mesh_fragment" }),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: if packed { wgpu::TextureFormat::Rg32Uint } else { wgpu::TextureFormat::Rgba32Float },
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None, cache: None,
        });
        let raster = make_raster(false);
        let storage = |binding, read_only| wgpu::BindGroupLayoutEntry {
            binding, visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: binding == 0, min_binding_size: None,
            }, count: None,
        };
        let texture = |binding, sample_type| wgpu::BindGroupLayoutEntry {
            binding, visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Texture { sample_type, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false },
            count: None,
        };
        let bindings = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("CS2 E-mote indexed composition"),
            entries: &[
                storage(0, true),
                texture(4, wgpu::TextureSampleType::Float { filterable: false }),
                storage(5, false), storage(6, false),
            ],
        });
        let atlas_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("CS2 E-mote indexed atlas"),
            entries: &[texture(0, wgpu::TextureSampleType::Uint)],
        });
        let composite_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None, bind_group_layouts: &[&bindings, &atlas_layout], push_constant_ranges: &[],
        });
        let composite = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("CS2 E-mote ordered mesh composite"), module: &module,
            entry_point: Some("mesh_sprite"), layout: Some(&composite_layout),
            compilation_options: wgpu::PipelineCompilationOptions { constants, ..Default::default() }, cache: None,
        });
        if let Some(error) = pollster::block_on(device.pop_error_scope()) {
            bail!("indexed_mesh_pipeline: {error}");
        }
        let packed = if packed_coverage_enabled()
            && device.limits().max_sampled_textures_per_shader_stage > PACKED_ATLASES as u32
        {
            device.push_error_scope(wgpu::ErrorFilter::Validation);
            let packed_atlas_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("CS2 E-mote packed atlases"),
                entries: &(0..PACKED_ATLASES as u32)
                    .map(|slot| texture(slot, wgpu::TextureSampleType::Uint))
                    .collect::<Vec<_>>(),
            });
            let packed_bindings = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("CS2 E-mote packed composition"),
                entries: &[
                    storage(0, true), texture(8, wgpu::TextureSampleType::Uint),
                    storage(5, false), storage(6, false),
                ],
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None, bind_group_layouts: &[&packed_bindings, &packed_atlas_layout], push_constant_ranges: &[],
            });
            let packed = PackedMesh {
                raster: make_raster(true),
                composite: device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("CS2 E-mote packed mesh composite"), module: &module,
                    entry_point: Some("mesh_sprite_packed"), layout: Some(&layout),
                    compilation_options: wgpu::PipelineCompilationOptions { constants, ..Default::default() }, cache: None,
                }),
                composite_layout: packed_bindings, atlas_layout: packed_atlas_layout,
                coverage: Default::default(), composite_bindings: Default::default(), atlas_bindings: Default::default(),
            };
            match pollster::block_on(device.pop_error_scope()) {
                Some(error) => {
                    report(&format!("emote_mesh_packed_pipeline_error={error}"));
                    None
                }
                None => Some(packed),
            }
        } else {
            None
        };
        drop(validation);
        Ok(Self {
            raster, composite, composite_layout: bindings, atlas_layout,
            stencil: buffer(device, 4, UPLOAD),
            uploads: vec![MeshUpload::new(device)], submission: Arc::default(),
            geometry: GeometryCache::default(), geometry_upload_bytes: 0, encoding_counts: [0; 3],
            coverage: None, coverage_region_width: 0, coverage_stamp: 0, poses: 0,
            packed, index_cache: Default::default(), raster_cache: Default::default(),
            payload: PackedPayload::default(),
            composite_bindings: Default::default(),
        })
    }

    pub(super) fn evict_atlas_bindings(&mut self, view: &wgpu::TextureView) {
        if let Some(packed) = &mut self.packed {
            packed.atlas_bindings.retain(|(views, _)| !views.contains(view));
        }
    }

    pub(super) fn prune_output_bindings(&mut self) {
        self.composite_bindings.retain(|entry| entry.output.strong_count() != 0);
    }

    pub(super) fn ensure_coverage(&mut self, device: &wgpu::Device, width: u32, height: u32, limit: u32, pair: bool) -> bool {
        // Keep a little room for moving bounds. The viewport handles the
        // unpadded extent and the coverage generation excludes old contents.
        let padded = |axis: u32| {
            let step = axis.min(64).next_power_of_two();
            axis.next_multiple_of(step).min(limit)
        };
        let [padded_width, padded_height] = [padded(width), padded(height)];
        let paired = pair && padded_width <= limit / 2
            && u64::from(padded_width) * u64::from(padded_height) * 16 <= MAX_EXTRA_COVERAGE_BYTES;
        let max_retained_area = 2 * u64::from(padded_width) * u64::from(padded_height);
        if self.coverage.as_ref().is_some_and(|(texture, _)| {
            let area = u64::from(self.coverage_region_width) * u64::from(texture.height());
            self.coverage_region_width >= width && texture.height() >= height
                && area <= max_retained_area
                && (texture.width() > self.coverage_region_width) == paired
        }) {
            return false;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("CS2 E-mote hardware UV coverage"),
            size: wgpu::Extent3d { width: padded_width * if paired { 2 } else { 1 }, height: padded_height, depth_or_array_layers: 1 },
            mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        self.composite_bindings.clear();
        self.coverage_region_width = padded_width;
        self.coverage = Some((texture, view));
        true
    }

    fn index_buffer(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, indices: &Arc<Vec<u32>>) -> (wgpu::Buffer, u64) {
        if let Some(index) = self.index_cache.iter().position(|(key, _)| Arc::ptr_eq(key, indices)) {
            let entry = self.index_cache.remove(index).unwrap();
            let buffer = entry.1.clone();
            self.index_cache.push_back(entry);
            return (buffer, 0);
        }
        let data = words_as_bytes(indices);
        let bytes = data.len() as u64;
        let buffer = buffer(device, bytes, wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST);
        queue.write_buffer(&buffer, 0, data);
        if self.index_cache.len() == MAX_UPLOAD_SLOTS {
            self.index_cache.pop_front();
        }
        self.index_cache.push_back((indices.clone(), buffer.clone()));
        (buffer, bytes)
    }
}

fn words_as_bytes(words: &[u32]) -> &[u8] {
    // Both representations use exactly the same aligned allocation.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), std::mem::size_of_val(words)) }
}

impl MeshUpload {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            commands: buffer(device, 4, UPLOAD | wgpu::BufferUsages::VERTEX),
            vertices: buffer(device, 16, wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST),
            prior_vertices: Vec::new(),
            resident_geometry: Weak::new(),
        }
    }

    fn upload_geometry(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, geometry: &Arc<IndexedGeometry>) -> u64 {
        if self.resident_geometry.upgrade().is_some_and(|prior| Arc::ptr_eq(&prior, geometry)) { return 0; }
        self.resident_geometry = Arc::downgrade(geometry);
        if self.prior_vertices == geometry.vertices { return 0; }
        let data = words_as_bytes(&geometry.vertices);
        let bytes = data.len() as u64;
        if self.vertices.size() < bytes {
            self.vertices = buffer(device, bytes.next_power_of_two(), wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST);
        }
        queue.write_buffer(&self.vertices, 0, data);
        self.prior_vertices.clear();
        self.prior_vertices.extend_from_slice(&geometry.vertices);
        bytes
    }
}

#[derive(Default)]
struct PackedPayload {
    words: Vec<u32>,
    offsets: Vec<u32>,
    transforms: u64,
    binding_bytes: u64,
}

impl PackedPayload {
    fn encode(
        &mut self, plan: &PackedCoverage, runs: &[(usize, &IndexedRun)], materials: &[(&MeshMaterial<'_>, &IndexedDraw)],
        atlas_indices: &[usize], origin: [u32; 2], size: [u32; 2], alignment: usize,
        stencil: bool, max_binding_bytes: u64,
    ) -> bool {
        let transforms = runs.len() * 4;
        let page_words = |page: &PackedCoveragePage| {
            PACKED_PAGE_WORDS + page.runs.len() * PACKED_RUN_WORDS + page.tiles.len()
        };
        let Some((last, earlier)) = plan.pages.split_last() else { return false };
        let binding_words = earlier.iter().map(page_words).fold(page_words(last), usize::max).next_power_of_two();
        let binding_bytes = (binding_words * 4) as u64;
        let last_offset = earlier.iter().fold(transforms, |end, page| end.next_multiple_of(alignment) + page_words(page))
            .next_multiple_of(alignment);
        // All pages share a binding whose size must fit even at the last
        // dynamic offset. Earlier pages read only their own tile/run tables.
        let word_count = last_offset + binding_words;
        if word_count > COMMAND_WORDS || binding_bytes > max_binding_bytes {
            return false;
        }
        let words = &mut self.words;
        let offsets = &mut self.offsets;
        words.clear();
        words.reserve_exact(word_count);
        words.resize(transforms, 0);
        offsets.clear();
        offsets.reserve(plan.pages.len());
        for (page_index, page) in plan.pages.iter().enumerate() {
            let offset = words.len().next_multiple_of(alignment);
            words.resize(offset, 0);
            offsets.push((offset * 4) as u32);
            let tile_table = PACKED_PAGE_WORDS + page.runs.len() * PACKED_RUN_WORDS;
            words.extend([
                tile_table as u32, page.tile_size[0],
                page.tile_origin[0] * PACKED_TILE, page.tile_origin[1] * PACKED_TILE,
                size[0], size[1], u32::from(page_index == 0) | (u32::from(stencil) << 1), 0,
            ]);
            for index in page.runs.clone() {
                let (draw_index, run) = runs[index];
                let (material, draw) = materials[draw_index];
                let [left, top, _, _] = run.bounds;
                let local = [left - origin[0], top - origin[1]];
                let packed = plan.origins[index];
                let scale = [f64::from(size[0]) / f64::from(page.extent[0]), f64::from(size[1]) / f64::from(page.extent[1])];
                let shift = std::array::from_fn::<_, 2, _>(|axis| {
                    2. * (f64::from(packed[axis]) - f64::from(local[axis])) / f64::from(page.extent[axis])
                });
                words[index * 4..index * 4 + 4].copy_from_slice(
                    &[scale[0], scale[1], scale[0] - 1. + shift[0], 1. - scale[1] - shift[1]]
                        .map(|value| (value as f32).to_bits()),
                );
                let mut header = draw_header_words(run.bounds,
                    material.stencil, material.reference, material.operation, material.texture, material.opacity);
                header[2..6].copy_from_slice(&[local[0], local[1], packed[0], packed[1]]);
                words.extend(header);
                words.extend(draw.base.map(|value| value as i32 as u32));
                words.push(page.atlases.iter().position(|&slot| slot == atlas_indices[draw_index]).unwrap() as u32);
                words.push(0);
            }
            words.extend_from_slice(&page.tiles);
        }
        words.resize(word_count, 0);
        self.transforms = (transforms * 4) as u64;
        self.binding_bytes = binding_bytes;
        true
    }
}

impl PackedMesh {
    fn ensure_coverage(&mut self, device: &wgpu::Device, plan: &PackedCoverage) -> bool {
        let [width, height] = plan.pages.iter().fold([0, 0], |[w, h], page| {
            [w.max(page.extent[0]), h.max(page.extent[1])]
        });
        let limit = device.limits().max_texture_dimension_2d;
        let capacity = packed_capacity([width, height], limit);
        let area = packed_area(capacity);
        let texture_area = |texture: &wgpu::Texture| packed_area([texture.width(), texture.height()]);
        let best = self.coverage.iter().enumerate()
            .filter(|(_, (texture, _))| {
                texture.width() >= width && texture.height() >= height && texture_area(texture) <= area * 2
            }).min_by_key(|(_, (texture, _))| texture_area(texture)).map(|(index, _)| index);
        if let Some(best) = best {
            let entry = self.coverage.remove(best).unwrap();
            self.coverage.push_back(entry);
            return false;
        }
        // The entire attachment is cleared and stored for each page. Avoid
        // carrying a previous full-size pose into later compact poses, and
        // bound the two resident buckets by the original coverage budget.
        let mut retained = self.coverage.iter().map(|(texture, _)| texture_area(texture)).sum::<u32>();
        while self.coverage.len() >= 2 || retained + area > PACKED_PAGE_PIXELS {
            let (texture, view) = self.coverage.pop_front().unwrap();
            retained -= texture_area(&texture);
            self.composite_bindings.retain(|entry| entry.coverage != view);
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("CS2 E-mote packed coverage"),
            size: wgpu::Extent3d {
                width: capacity[0], height: capacity[1], depth_or_array_layers: 1,
            },
            mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rg32Uint,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        self.coverage.push_back((texture, view));
        true
    }

    fn bind_composite(
        &mut self, device: &wgpu::Device, commands: &wgpu::Buffer, output: &wgpu::Buffer,
        stencil: &wgpu::Buffer, command_bytes: u64,
    ) -> wgpu::BindGroup {
        let coverage = &self.coverage.back().unwrap().1;
        if let Some(position) = self.composite_bindings.iter().position(|entry| {
            entry.commands == *commands && entry.coverage == *coverage && entry.output == *output
                && entry.stencil == *stencil && entry.command_bytes == command_bytes
        }) {
            let entry = self.composite_bindings.remove(position).unwrap();
            let binding = entry.binding.clone();
            self.composite_bindings.push_back(entry);
            return binding;
        }
        let binding = crate::gpu_raster::profiled_bind_group(device, &wgpu::BindGroupDescriptor {
            label: Some("CS2 E-mote packed composition"),
            layout: &self.composite_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: commands, offset: 0, size: NonZeroU64::new(command_bytes),
                }) },
                wgpu::BindGroupEntry { binding: 8, resource: wgpu::BindingResource::TextureView(coverage) },
                wgpu::BindGroupEntry { binding: 5, resource: output.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 6, resource: stencil.as_entire_binding() },
            ],
        });
        if self.composite_bindings.len() == 2 * MAX_UPLOAD_SLOTS {
            self.composite_bindings.pop_front();
        }
        self.composite_bindings.push_back(PackedCompositeBinding {
            commands: commands.clone(), coverage: coverage.clone(), output: output.clone(),
            stencil: stencil.clone(), command_bytes, binding: binding.clone(),
        });
        binding
    }

    fn bind_atlases(&mut self, device: &wgpu::Device, views: Vec<wgpu::TextureView>) -> wgpu::BindGroup {
        if let Some(position) = self.atlas_bindings.iter().position(|(key, _)| *key == views) {
            let entry = self.atlas_bindings.remove(position).unwrap();
            let binding = entry.1.clone();
            self.atlas_bindings.push_back(entry);
            return binding;
        }
        let entries = (0..PACKED_ATLASES).map(|slot| {
            wgpu::BindGroupEntry {
                binding: slot as u32,
                resource: wgpu::BindingResource::TextureView(views.get(slot).unwrap_or(&views[0])),
            }
        }).collect::<Vec<_>>();
        let binding = crate::gpu_raster::profiled_bind_group(device, &wgpu::BindGroupDescriptor {
            label: Some("CS2 E-mote packed atlases"), layout: &self.atlas_layout, entries: &entries,
        });
        if self.atlas_bindings.len() == MAX_UPLOAD_SLOTS {
            self.atlas_bindings.pop_front();
        }
        self.atlas_bindings.push_back((views, binding.clone()));
        binding
    }
}

impl EmoteRaster {
    pub(super) fn render_indexed(&mut self, device: &wgpu::Device, queue: &wgpu::Queue,
        model: &Arc<CpuMotionModel>, viewport: CpuViewport, draws: Vec<Draw<'_>>,
        failed: &Arc<AtomicBool>, started: Option<Instant>, evaluated: Option<Instant>,
        geometry: Option<Arc<IndexedGeometry>>, reuse_raster: bool,
    ) -> Result<EmoteRasterFrame> {
        let preparation_started = Instant::now();
        #[cfg(test)]
        INDEXED_RENDER_PATHS.with(|counts| {
            let [prepared, fallback] = counts.get();
            counts.set([prepared + usize::from(geometry.is_some()), fallback + usize::from(geometry.is_none())]);
        });
        let geometry = match geometry {
            Some(geometry) => geometry,
            None => self.mesh.as_mut().unwrap().geometry.prepare(&draws, viewport)?,
        };
        let materials = draws.iter().map(|draw| MeshMaterial {
            texture: draw.mesh.texture, opacity: draw.mesh.opacity,
            stencil: draw.stencil, reference: draw.reference, operation: draw.operation,
        }).collect();
        self.render_indexed_materials(device, queue, model, materials, failed, started, evaluated, geometry, preparation_started, reuse_raster)
    }

    pub(super) fn render_prepared_indexed(&mut self, device: &wgpu::Device, queue: &wgpu::Queue,
        model: &Arc<CpuMotionModel>, draws: &[OwnedDraw],
        failed: &Arc<AtomicBool>, started: Option<Instant>, evaluated: Option<Instant>,
        geometry: Arc<IndexedGeometry>, reuse_raster: bool,
    ) -> Result<EmoteRasterFrame> {
        let preparation_started = Instant::now();
        #[cfg(test)]
        INDEXED_RENDER_PATHS.with(|counts| { let [prepared, fallback] = counts.get(); counts.set([prepared + 1, fallback]); });
        let materials = draws.iter().map(|draw| {
            let (texture, opacity) = draw.mesh.texture_opacity(model)?;
            Ok(MeshMaterial { texture, opacity, stencil: draw.stencil,
                reference: draw.reference, operation: draw.operation })
        }).collect::<cs2_runtime::emote::Result<Vec<_>>>()?;
        self.render_indexed_materials(device, queue, model, materials, failed, started, evaluated, geometry, preparation_started, reuse_raster)
    }

    fn render_indexed_materials(&mut self, device: &wgpu::Device, queue: &wgpu::Queue,
        model: &Arc<CpuMotionModel>, materials: Vec<MeshMaterial<'_>>,
        failed: &Arc<AtomicBool>, started: Option<Instant>, evaluated: Option<Instant>,
        geometry: Arc<IndexedGeometry>, preparation_started: Instant, reuse_raster: bool,
    ) -> Result<EmoteRasterFrame> {
        let coverage_mode = [packed_coverage_enabled(), paired_coverage_enabled()];
        if reuse_raster {
            let mesh = self.mesh.as_mut().context("mesh_pipeline_unavailable")?;
            if let Some((index, frame)) = mesh.raster_cache.iter().enumerate().rev().find_map(|(index, cached)| {
                cached.reuse(model, &geometry, &materials, coverage_mode).map(|frame| (index, frame))
            }) && let Some(entry) = mesh.raster_cache.remove(index) {
                mesh.raster_cache.push_back(entry);
                mesh.geometry_upload_bytes = 0;
                mesh.encoding_counts = [0; 3];
                return Ok(frame);
            }
        }
        let active: Vec<_> = materials.iter().zip(&geometry.draws).filter(|(_, info)| !info.runs.is_empty()).collect();
        if active.is_empty() { return Ok(EmoteRasterFrame::new(1, 1, [0, 0], vec![0; 4])?); }
        let [x, y, right, bottom] = geometry.bounds;
        let [width, height] = [right - x, bottom - y];
        let bytes = fade_extent(device, [width, height]).context("mesh_output_limit")?;
        let limits = device.limits();
        if width.max(height) > limits.max_texture_dimension_2d {
            bail!("mesh_output_limit");
        }
        // Resolve every atlas before encoding: failure leaves no partial pose.
        let atlas_layout = self.mesh.as_ref().context("mesh_pipeline_unavailable")?.atlas_layout.clone();
        let mut atlas_bindings = Vec::new();
        let binding_indices: Vec<_> = active.iter().map(|(draw, _)| -> Result<usize> {
            if let Some(index) = atlas_bindings.iter().position(|(texture, _, _)| std::ptr::eq(*texture, draw.texture)) {
                return Ok(index);
            }
            let atlas = self.atlas(device, queue, model, draw.texture)?;
            let binding = atlas.mesh_binding.get_or_insert_with(|| crate::gpu_raster::profiled_bind_group(&device, &wgpu::BindGroupDescriptor {
                label: Some("CS2 E-mote mesh atlas"), layout: &atlas_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0, resource: wgpu::BindingResource::TextureView(&atlas.view),
                }],
            }));
            let index = atlas_bindings.len();
            atlas_bindings.push((draw.texture, binding.clone(), atlas.view.clone()));
            Ok(index)
        }).collect::<Result<_>>()?;
        let alignment = limits.min_storage_buffer_offset_alignment as usize / 4;
        let stride = 16usize.next_multiple_of(alignment);
        let runs: Vec<_> = active.iter().enumerate().flat_map(|(draw, (_, info))|
            info.runs.iter().map(move |run| (draw, run))).collect();
        let run_count = runs.len();
        if run_count * stride > COMMAND_WORDS { bail!("mesh_run_command_limit"); }
        let mesh = self.mesh.as_mut().context("mesh_pipeline_unavailable")?;
        // Float32 stores these generations exactly. On wrap a single clear
        // retires all old generations before numbering restarts at one.
        let clear_coverage = u64::from(mesh.coverage_stamp) + run_count as u64 > 16_777_215;
        let mut coverage_stamp = if clear_coverage { 0 } else { mesh.coverage_stamp };
        let batches = &geometry.coverage.ranges;
        let stencil_needed = active.iter().any(|(draw, _)| draw.stencil.serial != 0);
        let rebuilt;
        let plan = if !coverage_mode[0] || mesh.packed.is_none() || batches.len() <= 1 {
            None
        } else if let Some(prepared) = &geometry.packed
            && prepared.atlas_indices == binding_indices
            && limits.max_texture_dimension_2d >= PACKED_PAGE_SIDE
        {
            prepared.plan.as_ref()
        } else {
            rebuilt = PackedCoverage::new(
                &runs.iter().map(|(_, run)| run.bounds).collect::<Vec<_>>(),
                &runs.iter().map(|(draw, _)| binding_indices[*draw]).collect::<Vec<_>>(),
                [x, y], limits.max_texture_dimension_2d,
            );
            rebuilt.as_ref()
        };
        let packed = plan.filter(|plan| plan.pages.len() < batches.len() && mesh.payload.encode(
            plan, &runs, &active, &binding_indices, [x, y], [width, height], alignment,
            stencil_needed, u64::from(limits.max_storage_buffer_binding_size),
        ));
        if packed.is_none() {
            let headers = &mut mesh.payload.words;
            headers.clear();
            headers.reserve_exact(run_count * stride);
            headers.resize(run_count * stride, 0);
            for (index, (draw, run)) in runs.iter().enumerate() {
                let (draw, info) = active[*draw];
                let offset = index * stride;
                headers[offset..offset + 12].copy_from_slice(&draw_header_words(run.bounds,
                    draw.stencil, draw.reference, draw.operation, draw.texture, draw.opacity));
                headers[offset + 4..offset + 7].copy_from_slice(&[width, x, y]);
                headers[offset + 12..offset + 14].copy_from_slice(&info.base.map(|v| v as i32 as u32));
                coverage_stamp += 1;
                headers[offset + 14] = coverage_stamp;
            }
        }
        let header_words = mesh.payload.words.len();
        let header_bytes = (header_words * 4) as u64;
        let output_started = started.map(|_| Instant::now());
        let (output, output_reused) = self.acquire_output(device, bytes);
        let output_us = output_started.map_or(0, |start| start.elapsed().as_micros());
        let mesh = self.mesh.as_mut().context("mesh_pipeline_unavailable")?;
        let submission = mesh.submission.clone();
        if !submission.finish_submit() {
            failed.store(true, Ordering::Relaxed);
            bail!("mesh_submission_worker_failed");
        }
        let upload_words = header_words + geometry.vertices.len() + geometry.indices.len();
        let defer = batching() && !CAPTURING.get() && batch_submissions_enabled()
            && upload_words <= MAX_BATCHED_POSE_UPLOAD / size_of::<u32>();
        let defer_recording = defer && mesh_async_encode_enabled();
        let mut pending = submission.lock_pending();
        let batch_full = pending.batch.as_ref().is_some_and(|batch| batch.poses == MAX_BATCHED_POSES);
        if (!defer || batch_full) && let Some(batch) = pending.batch.take() {
            let uploads = batch.uploads;
            pending.in_flight.push_back((batch.submit_deferred(queue), uploads));
        }
        drop(pending);
        // Offscreen batches can be produced without a swapchain acquire.
        // Reap old command buffers before the driver allocates another batch.
        submission.retire(device, Duration::ZERO);
        pending = submission.lock_pending();
        if let Some(wait) = backpressure_wait(pending.in_flight.len(), CAPTURING.get()) {
            drop(pending);
            submission.retire(device, wait);
            pending = submission.lock_pending();
        }
        if pending.in_flight.len() >= MAX_IN_FLIGHT_MESH_BATCHES {
            crate::perf_detail::emote_fallback("queue_busy");
            bail!("mesh_gpu_backpressure");
        }
        let slot = pending.next_slot();
        debug_assert!(slot < MAX_UPLOAD_SLOTS);
        if packed.is_none() {
            mesh.coverage_stamp = coverage_stamp;
        }
        if slot == mesh.uploads.len() {
            mesh.uploads.push(MeshUpload::new(device));
        }
        if stencil_needed && mesh.stencil.size() < bytes {
            mesh.stencil = buffer(device, bytes, UPLOAD);
            mesh.composite_bindings.clear();
        }
        let (index_buffer, index_upload_bytes) = mesh.index_buffer(device, queue, &geometry.indices);
        let mut coverage_allocated = false;
        let mut second_region_x = 0;
        if packed.is_none() {
            coverage_allocated = mesh.ensure_coverage(device, width, height, limits.max_texture_dimension_2d,
                batches.len() > 1 && coverage_mode[1]);
            second_region_x = mesh.coverage.as_ref().unwrap().0.width() - mesh.coverage_region_width;
        }
        if second_region_x != 0 {
            for batch in batches.iter().skip(1).step_by(2) {
                for index in geometry.coverage.runs(batch) {
                    mesh.payload.words[index * stride + 15] = second_region_x;
                }
            }
        }
        let upload = &mut mesh.uploads[slot];
        if upload.commands.size() < header_bytes {
            mesh.composite_bindings.retain(|entry| entry.commands != upload.commands);
            upload.commands = buffer(device, header_bytes.next_power_of_two(), UPLOAD | wgpu::BufferUsages::VERTEX);
        }
        queue.write_buffer(&upload.commands, 0, words_as_bytes(&mesh.payload.words));
        mesh.geometry_upload_bytes = index_upload_bytes + upload.upload_geometry(device, queue, &geometry);
        let triangle_count = geometry.indices.len() / 3;
        mesh.poses += 1;
        let sample_log = mesh.poses <= 3 || mesh.poses % 120 == 0;
        let prepared = started.map(|_| Instant::now());
        // The canvas and upload slot may vary per pose. Atlas groups stay with
        // their cached texture and can be reused across slots and poses.
        let coverage_bytes;
        let extra_coverage_bytes;
        let coverage_view;
        let composite_binding;
        let mut pack_passes = 0;
        let mut coverage_clears = usize::from(clear_coverage);
        let packed_commands = if let Some(plan) = packed {
            let packed = mesh.packed.as_mut().unwrap();
            let payload = &mesh.payload;
            coverage_allocated = packed.ensure_coverage(device, plan);
            let (texture, coverage) = packed.coverage.back().unwrap();
            coverage_bytes = u64::from(texture.width()) * u64::from(texture.height()) * PACKED_BYTES_PER_PIXEL;
            extra_coverage_bytes = coverage_bytes.saturating_sub(u64::from(width) * u64::from(height) * 16);
            let coverage = coverage.clone();
            let binding = packed.bind_composite(device, &upload.commands, &output, &mesh.stencil, payload.binding_bytes);
            let pages = plan.pages.iter().zip(payload.offsets.iter().copied()).map(|(page, offset)| {
                let atlas = packed.bind_atlases(device, page.atlases.iter().map(|&index| atlas_bindings[index].2.clone()).collect());
                let draws = page.runs.clone().map(|index| {
                    let run = runs[index].1;
                    let [x, y] = plan.origins[index];
                    (run.indices.clone(), [x, y, run.bounds[2] - run.bounds[0], run.bounds[3] - run.bounds[1]])
                }).collect();
                PackedPageCommands {
                    extent: page.extent, draws, atlas, offset,
                    dispatch: page.tile_size.map(|size| size * (PACKED_TILE / 8)),
                    first_run: page.runs.start as u32,
                }
            }).collect::<Vec<_>>();
            pack_passes = pages.len();
            coverage_clears = pack_passes;
            coverage_view = None;
            composite_binding = None;
            Some(PackedPoseCommands {
                raster: packed.raster.clone(), composite: packed.composite.clone(), coverage,
                commands: upload.commands.clone(), transforms: payload.transforms, pages, binding,
            })
        } else {
            let (texture, coverage) = mesh.coverage.as_ref().unwrap();
            coverage_bytes = u64::from(texture.width()) * u64::from(texture.height()) * 16;
            extra_coverage_bytes = u64::from(second_region_x) * u64::from(texture.height()) * 16;
            coverage_view = Some(coverage.clone());
            let cached = mesh.composite_bindings.iter().position(|entry| {
                entry.commands == upload.commands && entry.coverage == *coverage
                    && std::ptr::eq(entry.output.as_ptr(), Arc::as_ptr(&output))
                    && entry.output_bytes == bytes && entry.stencil == mesh.stencil
            });
            composite_binding = if let Some(entry) = cached.and_then(|index| mesh.composite_bindings.remove(index)) {
                let binding = entry.binding.clone();
                mesh.composite_bindings.push_back(entry);
                Some(binding)
            } else {
                let binding = crate::gpu_raster::profiled_bind_group(device, &wgpu::BindGroupDescriptor {
                    label: Some("CS2 E-mote mesh composite"), layout: &mesh.composite_layout,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &upload.commands, offset: 0, size: NonZeroU64::new(64),
                        }) },
                        wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(coverage) },
                        wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &output, offset: 0, size: NonZeroU64::new(bytes),
                        }) },
                        wgpu::BindGroupEntry { binding: 6, resource: mesh.stencil.as_entire_binding() },
                    ],
                });
                // The output pool retains reusable buffers. A binding should not
                // extend the lifetime of a one-off allocation after this pose.
                if Arc::strong_count(&output) > 1 {
                    if mesh.composite_bindings.len() == 2 * MAX_UPLOAD_SLOTS {
                        mesh.composite_bindings.pop_front();
                    }
                    mesh.composite_bindings.push_back(MeshCompositeBinding {
                        commands: upload.commands.clone(), coverage: coverage.clone(), output: Arc::downgrade(&output),
                        output_bytes: bytes, stencil: mesh.stencil.clone(), binding: binding.clone(),
                    });
                }
                Some(binding)
            };
            None
        };
        let coverage_passes = if pack_passes == 0 { batches.len() } else { pack_passes };
        let raster_passes = if pack_passes == 0 { batches.len().div_ceil(if second_region_x == 0 { 1 } else { 2 }) } else { pack_passes };
        let atlas_count = atlas_bindings.len();
        let pose = MeshPoseCommands {
            raster: mesh.raster.clone(), composite: mesh.composite.clone(),
            coverage_view, coverage: geometry.coverage.clone(), clear_coverage,
            vertices: upload.vertices.clone(), indices: index_buffer.clone(),
            output: output.clone(), stencil: stencil_needed.then(|| mesh.stencil.clone()),
            bytes, size: [width, height], second_region_x, composite_binding,
            atlases: atlas_bindings.into_iter().map(|(_, binding, _)| binding).collect(),
            runs: if packed_commands.is_some() { Vec::new() } else { runs.iter().enumerate().map(|(index, (draw, run))| {
                let [left, top, right, bottom] = run.bounds;
                let offset = index * stride;
                MeshRunCommand {
                    indices: run.indices.clone(), scissor: [left - x, top - y, right - left, bottom - top],
                    stamp: mesh.payload.words[offset + 14], atlas: binding_indices[*draw], command_offset: (offset * 4) as u32,
                }
            }).collect() },
            packed: packed_commands,
        };
        let commands_started = Instant::now();
        let command_batch = pending.batch.get_or_insert_with(|| MeshCommandBatch::new(device, defer_recording));
        // Keep outputs out of the reusable pool until queue submission.
        command_batch.outputs.push(output.clone());
        command_batch.uploads |= 1 << slot;
        let encode_time = command_batch.record(pose);
        command_batch.poses += 1;
        command_batch.coverage_passes += coverage_passes;
        command_batch.coverage_raster_passes += raster_passes;
        command_batch.coverage_extra_bytes = command_batch.coverage_extra_bytes.max(extra_coverage_bytes);
        command_batch.encode_time += encode_time;
        command_batch.sample_log |= sample_log;
        submission.needs_flush.store(true, Ordering::Release);
        // The final pose can still append its tint before the batch is sealed.
        let submitted = !defer;
        let (finish_time, submit_time) = if submitted {
            let batch = pending.batch.take().unwrap();
            let uploads = batch.uploads;
            let (submission, finish_time, submit_time) = batch.submit(queue);
            pending.in_flight.push_back((submission, uploads));
            mesh.submission.needs_flush.store(false, Ordering::Release);
            (finish_time, submit_time)
        } else {
            (Duration::ZERO, Duration::ZERO)
        };
        drop(pending);
        let draw_count = active.len();
        mesh.encoding_counts = [run_count, coverage_passes, atlas_count];
        if sample_log {
            let composite_pixels = runs.iter().map(|(_, run)| run.bounds).map(|[left, top, right, bottom]|
                u64::from(right - left) * u64::from(bottom - top)).sum::<u64>();
            report(&format!("emote_mesh draws={draw_count} triangles={triangle_count} runs={run_count} preview=true cpu_prepare_encode_us={} uv_bytes={} vertex_upload_capacity={} index_upload_capacity={} geometry_upload_bytes={} coverage_clears={coverage_clears} composite_bindings={} coverage_batches={coverage_passes} adjacent_coverage_batches={} ordered_passes_saved={} fallback_geometry_hits={} fallback_geometry_misses={} cpu_prepare_us={} cpu_encode_us={} cpu_submit_us={} coverage_bytes={coverage_bytes} coverage_allocations={} header_upload_bytes={header_bytes} buffer_clear_bytes={} composite_pixels={composite_pixels} pack_passes={pack_passes} submits={}",
                preparation_started.elapsed().as_micros(), u64::from(width) * u64::from(height) * 16, upload.vertices.size(), index_buffer.size(),
                mesh.geometry_upload_bytes, atlas_count,
                geometry.coverage.adjacent_count, run_count * 2 - coverage_passes - raster_passes, mesh.geometry.hits, mesh.geometry.misses,
                (commands_started - preparation_started).as_micros(), (encode_time + finish_time).as_micros(),
                submit_time.as_micros(), u32::from(coverage_allocated), bytes * (1 + u64::from(stencil_needed)), u32::from(submitted)));
            let counters = model.node_cache_counters();
            report(&format!("emote_mesh_output bytes={bytes} capacity={} reused={} acquire_us={output_us}",
                output.size(), u8::from(output_reused)));
            report(&format!("emote_node_cache affine_hits={} affine_misses={} mesh_hits={} mesh_misses={} retained_bytes={}",
                counters[0], counters[1], counters[2], counters[3], counters[4]));
        }
        if let (Some(start), Some(evaluated), Some(prepared)) = (started, evaluated, prepared) {
            let now = Instant::now();
            emote_gpu_pose([start, evaluated, prepared, now, now], [Duration::ZERO, prepared - evaluated],
                draw_count, run_count, u64::from(width) * u64::from(height), 0);
        }
        static REPORTED: AtomicBool = AtomicBool::new(false);
        if !REPORTED.swap(true, Ordering::Relaxed) { report("draw=emote_mesh backend=indexed scanline_commands=0"); }
        #[cfg(test)]
        eprintln!("emote_mesh draws={draw_count} triangles={triangle_count} runs={run_count} preview=true");
        let frame = EmoteRasterFrame::from_device(width, height, [x as i32, y as i32], Arc::new(DevicePose {
            buffer: output, device: device.clone(), queue: queue.clone(), bytes, failed: failed.clone(), fade_alpha: None,
            readback_buffers: self.readback_buffers.clone(),
            mesh_submission: (!submitted).then_some(submission),
        }))?;
        if reuse_raster {
            // Keep the output pool's ownership rules. Only live scene or
            // surface references retain the completed pose's pixels.
            let old = if let Some(index) = mesh.raster_cache.iter().position(|entry| entry.geometry.strong_count() == 0) {
                mesh.raster_cache.remove(index)
            } else if mesh.raster_cache.len() == MAX_REUSABLE_RASTERS {
                mesh.raster_cache.pop_front()
            } else {
                None
            };
            let mut materials = old.map_or_else(Vec::new, |entry| entry.materials);
            materials.clear();
            materials.extend(active.iter().map(|(draw, _)| draw.raster_material()));
            mesh.raster_cache.push_back(IndexedRaster {
                model: Arc::downgrade(model), geometry: Arc::downgrade(&geometry), coverage_mode,
                materials, frame: frame.diagnostic_identity(),
            });
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_raster_material_tracks_atlas_opacity_and_stencil() -> Result<()> {
        let first = CpuTexture::from_rgba(1, 1, vec![255; 4])?;
        let second = CpuTexture::from_rgba(1, 1, vec![255; 4])?;
        let mut material = MeshMaterial {
            texture: &first, opacity: 0.0, stencil: Stencil { serial: 1, clear: 2 },
            reference: 3, operation: Some(CpuStencilWrite::IncrementWrapping),
        };
        let original = material.raster_material();
        material.texture = &second;
        assert!(material.raster_material() != original);
        material.texture = &first;
        material.opacity = -0.0;
        assert!(material.raster_material() != original);
        material.opacity = 0.0;
        material.stencil.clear = 4;
        assert!(material.raster_material() != original);
        material.stencil.clear = 2;
        material.reference = 4;
        assert!(material.raster_material() != original);
        material.reference = 3;
        material.operation = Some(CpuStencilWrite::DecrementWrapping);
        assert!(material.raster_material() != original);
        material.operation = Some(CpuStencilWrite::IncrementWrapping);
        assert!(material.raster_material() == original);
        Ok(())
    }

    #[test]
    fn interactive_admission_keeps_an_unfinished_worker_receipt_without_waiting() {
        let (_sender, receipt) = mpsc::channel();
        let mut pending = MeshSubmissions::<u64> {
            submitting: Some(Arc::new(PendingMeshSubmit { receipt: Mutex::new(receipt), uploads: 7 })),
            ..Default::default()
        };
        assert!(!pending.try_finish_submit());
        assert_eq!(pending.submitting.as_ref().unwrap().uploads, 7);
        assert!(pending.in_flight.is_empty());
        assert!(!pending.try_finish_submit(), "retries leave the same receipt available");
    }

    #[test]
    fn disconnected_submit_receipts_fail_without_releasing_unfenced_upload_slots() {
        for blocking in [false, true] {
            let (sender, receipt) = mpsc::channel();
            drop(sender);
            let submission = MeshSubmission::<u64>::default();
            submission.lock_pending().submitting = Some(Arc::new(PendingMeshSubmit {
                receipt: Mutex::new(receipt), uploads: 7,
            }));
            assert!(!(if blocking { submission.finish_submit() } else { submission.try_finish_submit() }));
            assert!(submission.failed.load(Ordering::Relaxed));
            {
                let pending = submission.lock_pending();
                assert!(pending.failed);
                assert_eq!(pending.submitting.as_ref().unwrap().uploads, 7);
                assert_eq!(pending.next_slot(), 3, "unknown submissions keep all three upload slots reserved");
                assert!(pending.in_flight.is_empty(), "a missing receipt cannot manufacture a fence");
            }
            assert!(!submission.try_finish_submit());
            assert!(!submission.finish_submit());
        }
    }

    #[test]
    fn blocking_receipt_wait_leaves_pending_state_available() {
        let submission = Arc::new(MeshSubmission::<u64>::default());
        let (sender, receipt) = mpsc::channel();
        submission.lock_pending().submitting = Some(Arc::new(PendingMeshSubmit {
            receipt: Mutex::new(receipt), uploads: 0b010,
        }));
        let waiter = {
            let submission = submission.clone();
            std::thread::spawn(move || submission.finish_submit())
        };
        let started = Instant::now();
        loop {
            if let Ok(pending) = submission.pending.try_lock() {
                let receiving = matches!(pending.submitting.as_ref().unwrap().receipt.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock));
                drop(pending);
                if receiving { break; }
            }
            assert!(started.elapsed() < Duration::from_secs(2), "receipt waiter did not start");
            std::thread::yield_now();
        }
        assert!(submission.pending.try_lock().is_ok(), "receipt recv must not retain the pending lock");
        sender.send(41).unwrap();
        assert!(waiter.join().unwrap());
        let pending = submission.lock_pending();
        assert!(pending.submitting.is_none());
        assert_eq!(pending.in_flight.iter().map(|(fence, slots)| (*fence, *slots)).collect::<Vec<_>>(), [(41, 0b010)]);
        assert_eq!(pending.reserved_uploads(), 0b010);
    }

    #[test]
    fn poll_is_single_owner_and_runs_outside_the_pending_lock() {
        let submission = Arc::new(MeshSubmission::<u64>::default());
        submission.lock_pending().in_flight.push_back((11, 0b0101));
        let (entered_send, entered_receive) = mpsc::channel();
        let (release_send, release_receive) = mpsc::channel();
        let owner = {
            let submission = submission.clone();
            std::thread::spawn(move || {
                assert_eq!(submission.retire_with(Duration::from_millis(16), |fence, wait| {
                    assert_eq!(*fence, 11);
                    assert_eq!(wait, Duration::from_millis(16));
                    entered_send.send(()).unwrap();
                    release_receive.recv().unwrap();
                    true
                }), MeshPollOutcome::Complete);
            })
        };
        entered_receive.recv().unwrap();
        assert_eq!(submission.retire_with(Duration::ZERO, |_, _| panic!("non-owner polled the device")),
            MeshPollOutcome::Busy);
        let pending = submission.pending.try_lock().expect("device poll must not retain the pending lock");
        assert_eq!(pending.reserved_uploads(), 0b0101);
        drop(pending);
        release_send.send(()).unwrap();
        owner.join().unwrap();
        assert!(submission.lock_pending().in_flight.is_empty());
        assert!(!submission.polling.load(Ordering::Relaxed));
    }

    #[test]
    fn retirement_releases_only_completed_fence_upload_slots() {
        let submission = MeshSubmission::<u64>::default();
        {
            let mut pending = submission.lock_pending();
            pending.in_flight.extend([(10, 0b0001), (11, 0b0010), (12, 0b0100)]);
        }
        let mut visited = Vec::new();
        assert_eq!(submission.retire_with(Duration::ZERO, |fence, wait| {
            assert_eq!(wait, Duration::ZERO);
            visited.push(*fence);
            *fence == 10
        }), MeshPollOutcome::Pending);
        assert_eq!(visited, [10, 11]);
        let pending = submission.lock_pending();
        assert_eq!(pending.reserved_uploads(), 0b0110);
        assert_eq!(pending.next_slot(), 0);
        drop(pending);
        assert_eq!(submission.retire_with(Duration::ZERO, |_, _| false), MeshPollOutcome::Pending);
        assert_eq!(submission.lock_pending().reserved_uploads(), 0b0110);
        assert_eq!(submission.retire_with(Duration::ZERO, |_, _| true), MeshPollOutcome::Complete);
        assert_eq!(submission.lock_pending().reserved_uploads(), 0);
    }

    #[test]
    fn backpressure_never_waits_interactively_but_preserves_capture_wait() {
        assert_eq!(backpressure_wait(MAX_IN_FLIGHT_MESH_BATCHES, false), None);
        assert_eq!(backpressure_wait(MAX_IN_FLIGHT_MESH_BATCHES + 1, false), None);
        assert_eq!(backpressure_wait(MAX_IN_FLIGHT_MESH_BATCHES, true), Some(ATLAS_UPLOAD_WINDOW));
        assert_eq!(backpressure_wait(MAX_IN_FLIGHT_MESH_BATCHES - 1, true), None);
        assert!(!admits_pose(MAX_IN_FLIGHT_MESH_BATCHES, None, true),
            "interactive admission leaves the last complete pose displayed");
    }

    #[test]
    fn interactive_admission_accounts_for_every_batch_and_large_pose() {
        assert!(admits_pose(3, None, true));
        assert!(admits_pose(3, Some(3), true), "the fourth pose fits in the reserved batch");
        assert!(!admits_pose(3, Some(4), true), "a fifth pose needs another queue position");
        assert!(!admits_pose(3, Some(1), false), "large or unbatched poses need a new batch");
        assert!(!admits_pose(4, None, true));
        assert!(admits_pose(2, Some(4), true));

        // With three old submissions, a scene of sixteen ordinary actors can
        // admit only its first four poses until a fence retires. An oversized
        // scene pose consumes the entire remaining position by itself.
        let mut batch = None;
        let mut accepted = 0;
        for _ in 0..16 {
            if !admits_pose(3, batch, true) { break; }
            batch = Some(batch.unwrap_or(0) + 1);
            accepted += 1;
        }
        assert_eq!(accepted, MAX_BATCHED_POSES);
        assert!(!admits_pose(3, Some(1), false));
    }

    #[test]
    fn coverage_batches_join_only_consecutive_disjoint_pixel_regions() {
        // Adjacent regions may share an edge, while any intersecting write
        // region must retire coverage before a later run overwrites it.
        let regions = [[0, 0, 4, 4], [4, 0, 8, 4], [2, 2, 6, 6], [8, 0, 12, 4], [8, 0, 12, 4]];
        assert_eq!(coverage_batches(&regions), vec![0..2, 2..4, 4..5]);
        assert!(coverage_batches(&[]).is_empty());
    }

    #[test]
    fn packed_coverage_places_tall_runs_first_but_composites_in_source_order() {
        let bounds = [[0, 0, 1024, 400], [0, 0, 1024, 1800]];
        let plan = PackedCoverage::new(&bounds, &[0, 0], [0, 0], PACKED_PAGE_SIDE).unwrap();
        assert_eq!(plan.pages.len(), 1);
        assert_eq!(plan.origins, [[1024, 0], [0, 0]]);
        let page = &plan.pages[0];
        assert_eq!(page.extent, [2048, 1800]);
        assert_eq!(&page.tiles[page.tiles[0] as usize..page.tiles[1] as usize], [0, 1]);
    }

    #[test]
    fn packed_payload_reuses_storage_and_clears_padding_between_poses() -> Result<()> {
        let texture = CpuTexture::from_rgba(1, 1, vec![255; 4])?;
        let material = MeshMaterial {
            texture: &texture, opacity: 1.0, stencil: Stencil { serial: 0, clear: 0 },
            reference: 0, operation: None,
        };
        let mut payload = PackedPayload::default();
        let mut encode = |bounds: &[[u32; 4]], size: [u32; 2], stencil: bool| {
            let atlases = vec![0; bounds.len()];
            let plan = PackedCoverage::new(bounds, &atlases, [0, 0], PACKED_PAGE_SIDE).unwrap();
            let draw = IndexedDraw {
                bounds: bounds[0], base: [-3.0, 2.0],
                runs: bounds.iter().map(|&bounds| IndexedRun { indices: 0..3, bounds }).collect(),
            };
            let runs = draw.runs.iter().map(|run| (0, run)).collect::<Vec<_>>();
            assert!(!payload.encode(&plan, &runs, &[(&material, &draw)], &atlases, [0, 0], size, 64, stencil, 1));
            let mut fresh = PackedPayload::default();
            assert!(payload.encode(&plan, &runs, &[(&material, &draw)], &atlases, [0, 0], size, 64, stencil, u64::MAX));
            assert!(fresh.encode(&plan, &runs, &[(&material, &draw)], &atlases, [0, 0], size, 64, stencil, u64::MAX));
            assert_eq!(payload.words, fresh.words);
            assert_eq!(payload.offsets, fresh.offsets);
            assert_eq!(payload.transforms, (runs.len() * 16) as u64);
            let mut previous_end = runs.len() * 4;
            for (page, &offset) in plan.pages.iter().zip(&payload.offsets) {
                assert_eq!(offset % 256, 0);
                let offset = offset as usize / 4;
                assert!(payload.words[previous_end..offset].iter().all(|&word| word == 0));
                previous_end = offset + PACKED_PAGE_WORDS + page.runs.len() * PACKED_RUN_WORDS + page.tiles.len();
            }
            assert!(payload.words[previous_end..].iter().all(|&word| word == 0));
            (payload.words.as_ptr(), payload.offsets.len())
        };
        let (first, pages) = encode(&[[0, 0, PACKED_PAGE_SIDE, 600]; 5], [PACKED_PAGE_SIDE, 600], true);
        assert!(pages > 1);
        let (second, pages) = encode(&[[2, 3, 31, 42]], [48, 64], false);
        assert_eq!(pages, 1);
        assert_eq!(first, second);
        Ok(())
    }

    #[test]
    fn coverage_layers_preserve_every_pixel_dependency() {
        let a = [0, 0, 4, 4];
        let b = [4, 0, 8, 4];
        let mut regions = Vec::new();
        for _ in 0..40 {
            regions.extend([a, a, b, b]);
        }
        let layers = CoverageSchedule::new(&regions, true);
        assert!(layers.ranges.len() < layers.adjacent_count);
        let mut slots = vec![None; regions.len()];
        for (layer, batch) in layers.ranges.iter().enumerate() {
            for run in layers.runs(batch) {
                assert!(slots[run].replace(layer).is_none());
            }
        }
        assert!(slots.iter().all(Option::is_some));
        for (index, current) in regions.iter().enumerate() {
            for (prior, previous) in regions[..index].iter().enumerate() {
                if coverage_overlap(current, previous) {
                    assert!(slots[prior] < slots[index]);
                }
            }
        }
        assert_eq!(layers.runs(&layers.ranges[0]).collect::<Vec<_>>(), [0, 2]);
        let stable = CoverageSchedule::new(&[a, a, a], true);
        assert!(stable.order.is_empty());
        assert_eq!(stable.ranges, [0..1, 1..2, 2..3]);
    }

    #[test]
    fn indexed_reservation_covers_retained_geometry_and_overlap_scratch() -> Result<()> {
        use cs2_runtime::emote::CpuMeshGrid;
        let texture = CpuTexture::from_rgba(1, 1, vec![255; 4])?;
        let vertices = (0..=16).flat_map(|y| (0..=16).map(move |x|
            [f64::from(x), f64::from(y), 0., 0.])).collect::<Vec<_>>();
        let mut draws = vec![Draw {
            mesh: EmoteSpriteMesh::from_grid("texture", &texture, 1., vertices, CpuMeshGrid { columns: 16, rows: 16 })?,
            stencil: Stencil::default(), reference: 0, operation: None, bounds: [0; 4], offset: 0, words: 0,
        }];
        let viewport = CpuViewport { width: 32, height: 32, origin_x: 0., origin_y: 0., scale: 1., time_units_per_frame: 1. };
        let mut cache = GeometryCache::default();
        let previous = cache.prepare(&draws, viewport).unwrap();
        Arc::make_mut(&mut draws[0].mesh.vertices)[0][0] = 0.125;
        // During changed-pose overlap analysis the previous immutable frame,
        // current evaluated vertices, and overlap scratch are all live. This
        // lower bound deliberately excludes spatial-bin capacity and metadata.
        let retained = previous.vertices.capacity() * size_of::<u32>()
            + previous.indices.capacity() * size_of::<u32>()
            + previous.keys.iter().map(|key| key.vertices.len() * size_of::<[u64; 4]>()
                + key.indices.capacity() * size_of::<u32>()
                + key.runs.capacity() * size_of::<CachedRun>()).sum::<usize>();
        let evaluated = draws[0].mesh.vertices.capacity() * size_of::<[f64; 4]>();
        let triangles = draws[0].mesh.triangle_indices().count();
        let scratch_minimum = triangles * (size_of::<[[f64; 4]; 3]>()
            + size_of::<[f64; 4]>() + size_of::<usize>() + size_of::<bool>());
        let reserved = cache.reservation_bytes(&draws);
        assert!(reserved >= retained + evaluated + scratch_minimum,
            "reservation={reserved} cannot cover retained={retained} evaluated={evaluated} overlap_scratch_minimum={scratch_minimum}");
        let smaller = vec![Draw {
            mesh: EmoteSpriteMesh::from_grid("texture", &texture, 1.,
                vec![[0., 0., 0., 0.], [1., 0., 0., 0.], [0., 1., 0., 0.], [1., 1., 0., 0.]],
                CpuMeshGrid { columns: 1, rows: 1 })?,
            stencil: Stencil::default(), reference: 0, operation: None, bounds: [0; 4], offset: 0, words: 0,
        }];
        assert!(cache.reservation_bytes(&smaller) >= retained,
            "shrinking topology still accounts for the previous large frame until replacement");
        Ok(())
    }

    #[test]
    fn indexed_geometry_cache_checks_exact_uv_topology_and_viewport() -> Result<()> {
        use cs2_runtime::emote::CpuMeshGrid;
        let texture = CpuTexture::from_rgba(1, 1, vec![255; 4])?;
        let vertices = vec![[0., 0., 0., 0.], [4., 0., 1., 0.], [0., 4., 0., 1.], [4., 4., 1., 1.], [0., 8., 0., 2.], [4., 8., 1., 2.]];
        let mut draws = vec![Draw {
            mesh: EmoteSpriteMesh::from_grid("texture", &texture, 0.5, vertices, CpuMeshGrid { columns: 1, rows: 2 })?,
            stencil: Stencil::default(), reference: 0, operation: None, bounds: [0; 4], offset: 0, words: 0,
        }];
        let mut viewport = CpuViewport { width: 16, height: 16, origin_x: 0., origin_y: 0., scale: 1., time_units_per_frame: 1. };
        let mut cache = GeometryCache::default();
        let first = cache.prepare(&draws, viewport).unwrap();
        assert_eq!(first.indices.as_slice(), &[0, 1, 2, 2, 1, 3, 2, 3, 4, 4, 3, 5]);
        draws[0].mesh.opacity = 0.7;
        draws[0].reference = 3;
        let same = cache.prepare(&draws, viewport).unwrap();
        assert!(Arc::ptr_eq(&first, &same), "live alpha and stencil headers do not change coverage geometry");
        Arc::make_mut(&mut draws[0].mesh.vertices)[0][2] = f64::from_bits(1);
        let uv = cache.prepare(&draws, viewport).unwrap();
        assert!(!Arc::ptr_eq(&same, &uv), "even UV changes below f32 precision must invalidate the exact cache");
        assert!(Arc::ptr_eq(&same.keys[0].indices, &uv.keys[0].indices), "deforming geometry keeps its exact topology");
        assert!(Arc::ptr_eq(&same.indices, &uv.indices), "unchanged topology and visibility reuse the combined GPU index data");
        assert!(Arc::ptr_eq(&same.keys[0].runs, &uv.keys[0].runs), "UV-only changes must reuse exact XY overlap analysis");
        viewport.height = 6;
        let clipped = cache.prepare(&draws, viewport).unwrap();
        assert!(!Arc::ptr_eq(&uv, &clipped));
        assert_eq!(clipped.bounds, [0, 0, 4, 6]);
        let changed = EmoteSpriteMesh::from_grid("texture", &texture, 0.7,
            draws.remove(0).mesh.vertices, CpuMeshGrid { columns: 2, rows: 1 })?;
        draws.push(Draw { mesh: changed, stencil: Stencil::default(), reference: 0,
            operation: None, bounds: [0; 4], offset: 0, words: 0 });
        let topology = cache.prepare(&draws, viewport).unwrap();
        assert_eq!(topology.indices.as_slice(), &[0, 1, 3, 3, 1, 4, 1, 2, 4, 4, 2, 5]);
        assert!(!Arc::ptr_eq(&uv.keys[0].indices, &topology.keys[0].indices));
        Ok(())
    }

    #[test]
    fn spatial_runs_match_brute_force_for_folded_and_degenerate_triangles() {
        let mut seed = 0x319afu32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            f64::from((seed >> 16) % 32)
        };
        for count in [0, 1, 2, 64, 256, 512] {
            let triangles: Vec<_> = (0..count).map(|i| {
                let mut triangle = std::array::from_fn(|_| [random(), random(), 0., 0.]);
                if i % 7 == 0 { triangle[2] = triangle[0]; }
                triangle
            }).collect();
            let mut expected = Vec::new();
            let mut start = 0;
            for i in 0..triangles.len() {
                if triangle_area(triangles[i]).abs() >= 1e-12 && (start..i).any(|j|
                    triangle_area(triangles[j]).abs() >= 1e-12 && interiors_overlap(triangles[j], triangles[i]))
                {
                    expected.push(start as u32 * 3..i as u32 * 3);
                    start = i;
                }
            }
            if start < triangles.len() { expected.push(start as u32 * 3..triangles.len() as u32 * 3); }
            let actual: Vec<_> = ordered_runs(&triangles).into_iter().map(|run| run.indices).collect();
            assert_eq!(actual, expected, "broad-phase pruning must preserve every ordered boundary");
        }
    }

    #[test]
    fn hardware_mesh_rejects_overlap_but_accepts_shared_edges() {
        let a = [[0., 0., 0., 0.], [2., 0., 2., 0.], [0., 2., 0., 2.]];
        let b = [[0., 2., 0., 2.], [2., 0., 2., 0.], [2., 2., 2., 2.]];
        assert!(!interiors_overlap(a, b));
        assert!(interiors_overlap(a, a));
        let shifted = a.map(|mut v| { v[0] += 0.1; v[1] += 0.1; v });
        assert!(interiors_overlap(a, shifted));
        let adjacent = ordered_runs(&[a, b]);
        assert_eq!(adjacent.len(), 1);
        assert_eq!(adjacent[0].indices, 0..6);
        let folded = ordered_runs(&[a, shifted]);
        assert_eq!(folded.len(), 2);
        assert_eq!(folded[0].indices, 0..3);
        assert_eq!(folded[0].bounds, [0., 0., 2., 2.]);
        assert_eq!(folded[1].indices, 3..6);
        assert_eq!(folded[1].bounds, [0.1, 0.1, 2.1, 2.1]);
    }
}
