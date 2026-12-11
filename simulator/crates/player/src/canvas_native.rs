//! Native canvas tile lifetime and explicit depth-range frame capture.
use super::fes_task_platform::ImageListMemory;
use super::movie_plane::PlaneCamera;
use super::{LoggingHost, MoviePlaneProjection, native_state_error, read_u32};
use anyhow::{Context, Result, bail};
use cs2_formats::ConfigXml;
use cs2_renderer::{Canvas, Color, Rect, RgbaFrame, SceneOverflowSnapshot};
use cs2_script::{NativeReturn, Vm};
use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::Arc;

#[path = "canvas_snapshot.rs"]
mod graph;
pub(crate) use graph::ViewSnapshot;

#[derive(Clone, Copy, cs2_runtime::graph_serde::Serialize, cs2_runtime::graph_serde::Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
struct Tile {
    depth: u32,
    dirty: bool,
}

fn texture_geometry(xml: Option<&ConfigXml>, logical: [u32; 2]) -> Result<([u32; 2], [u32; 2])> {
    let value = |section: &[u8], axis: &[u8], default| -> Result<u32> {
        let number = xml.map_or(default, |xml| {
            xml.integer(&[b"document", b"TEXTURE", section, axis], default)
        });
        u32::try_from(number).context("canvas texture dimensions must not be negative")
    };
    let tile = [value(b"size", b"x", 256)?, value(b"size", b"y", 256)?];
    if tile.contains(&0) {
        bail!("canvas texture size must be positive");
    }
    let mut grid = [value(b"vt", b"x", 0)?, value(b"vt", b"y", 0)?];
    for (axis, configured) in grid.iter_mut().enumerate() {
        if *configured == 0 {
            *configured = logical[axis].div_ceil(tile[axis]);
        }
    }
    texture_extent(tile, grid)?;
    Ok((tile, grid))
}

fn texture_extent(tile: [u32; 2], grid: [u32; 2]) -> Result<[u32; 2]> {
    if tile.contains(&0) || grid.contains(&0) {
        bail!("canvas texture layout must have positive tile and grid dimensions");
    }
    if u64::from(grid[0]) * u64::from(grid[1]) > 1_000_000 {
        bail!("canvas grid exceeds one million slots");
    }
    let width = tile[0].checked_mul(grid[0]);
    let height = tile[1].checked_mul(grid[1]);
    let (Some(width), Some(height)) = (width, height) else {
        bail!("canvas texture extent overflows");
    };
    if width > i32::MAX as u32 || height > i32::MAX as u32 {
        bail!("canvas texture extent exceeds signed coordinates");
    }
    // The grid describes addresses. Each written tile is checked at allocation.
    Ok([width, height])
}

#[derive(Clone, Debug, cs2_runtime::graph_serde::Serialize, cs2_runtime::graph_serde::Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
pub(super) struct VramOverflow {
    tile: [u32; 2],
    grid: [u32; 2],
    #[serde(with = "tile_pixels_wire")]
    pixels: BTreeMap<u32, Arc<Vec<u8>>>,
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    #[serde(skip)]
    packed: std::cell::RefCell<PackedRegions>,
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    #[serde(skip)]
    texture_updates: std::cell::RefCell<AtlasUpdates>,
}

mod tile_pixels_wire {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use cs2_runtime::{graph_serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap},
        object_graph::wire_bytes};

    #[derive(Serialize)]
    #[serde(crate = "cs2_runtime::graph_serde")]
    struct TileBytesRef<'a>(#[serde(serialize_with = "wire_bytes::serialize")] &'a [u8]);

    #[derive(Deserialize)]
    #[serde(crate = "cs2_runtime::graph_serde")]
    struct TileBytes(#[serde(with = "wire_bytes")] Vec<u8>);

    pub(super) fn serialize<S: Serializer>(pixels: &BTreeMap<u32, Arc<Vec<u8>>>, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(pixels.len()))?;
        for (index, bytes) in pixels {
            map.serialize_entry(index, &TileBytesRef(bytes))?;
        }
        map.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<u32, Arc<Vec<u8>>>, D::Error> {
        let tiles = BTreeMap::<u32, TileBytes>::deserialize(deserializer)?;
        Ok(tiles.into_iter().map(|(index, bytes)| (index, Arc::new(bytes.0))).collect())
    }
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
#[derive(Debug, Default)]
struct AtlasUpdates {
    id: u64,
    version: u64,
    dirty: BTreeMap<u32, [u32; 4]>,
    latest: Option<Arc<BTreeMap<u32, [u32; 4]>>>,
    versions: BTreeMap<u32, u64>,
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
impl Clone for AtlasUpdates {
    fn clone(&self) -> Self { Self::default() }
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
#[derive(Default, Debug)]
struct PackedRegions {
    entries: std::collections::VecDeque<PackedRegion>,
    all_dirty: bool,
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
impl Clone for PackedRegions {
    fn clone(&self) -> Self { Self::default() }
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
#[derive(Debug)]
struct PackedRegion {
    origin: [u32; 2],
    size: [u32; 2],
    viewport: Option<cs2_renderer::FramePixelIdentity>,
    frame: RgbaFrame,
    valid: bool,
}

impl VramOverflow {
    pub(crate) fn snapshot(&self) -> SceneOverflowSnapshot {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let updates = {
            self.gpu_version();
            self.texture_updates.borrow()
        };
        let snapshot = SceneOverflowSnapshot::new(
            self.tile, self.grid, self.pixels.clone(),
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            (updates.id, updates.version, updates.versions.clone()),
        );
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        if let Some(rectangles) = &updates.latest {
            return snapshot.with_gpu_dirty_rectangles(Arc::clone(rectangles));
        }
        snapshot
    }
    /// Per-render adapter uses the existing CPU/GPU samplers without sharing
    /// their RefCell caches across threads. Encoded tile storage stays leased.
    pub(crate) fn from_snapshot(source: &SceneOverflowSnapshot) -> Self {
        let (tile, grid) = source.layout();
        Self { tile, grid, pixels: source.pixels().clone(),
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            packed: Default::default(),
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            texture_updates: std::cell::RefCell::new(AtlasUpdates {
                id: source.gpu().0,
                version: source.gpu().1,
                dirty: BTreeMap::new(),
                latest: source.gpu_dirty_rectangles().cloned(),
                versions: source.gpu().2.clone(),
            }),
        }
    }
    fn new(tile: [u32; 2], grid: [u32; 2]) -> Self {
        Self {
            tile,
            grid,
            pixels: BTreeMap::new(),
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            packed: Default::default(),
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            texture_updates: Default::default(),
        }
    }

    pub(super) fn dimensions(&self) -> [u32; 2] {
        [self.tile[0] * self.grid[0], self.tile[1] * self.grid[1]]
    }

    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    pub(super) fn gpu_version(&self) -> (u64, u64) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_ATLAS: AtomicU64 = AtomicU64::new(1);
        let mut updates = self.texture_updates.borrow_mut();
        if updates.id == 0 { updates.id = NEXT_ATLAS.fetch_add(1, Ordering::Relaxed); }
        if !updates.dirty.is_empty() {
            updates.version += 1;
            let version = updates.version;
            let dirty = std::mem::take(&mut updates.dirty);
            for &tile in dirty.keys() {
                updates.versions.insert(tile, version);
            }
            updates.latest = Some(Arc::new(dirty));
        }
        (updates.id, updates.version)
    }

    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    fn visit_gpu_tiles(&self, after: Option<u64>, visit: &mut dyn FnMut([u32; 2], [u32; 2])) {
        let updates = self.texture_updates.borrow();
        if after.and_then(|version| version.checked_add(1)) == Some(updates.version)
            && let Some(latest) = &updates.latest
        {
            for &[left, top, right, bottom] in latest.values() {
                visit([left, top], [right - left, bottom - top]);
            }
            return;
        }
        for &index in self.pixels.keys() {
            if after.is_some_and(|version| updates.versions.get(&index).copied().unwrap_or(0) <= version) {
                continue;
            }
            let origin = [(index % self.grid[0]) * self.tile[0], (index / self.grid[0]) * self.tile[1]];
            visit(origin, self.tile);
        }
    }

    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    fn mark_gpu_tile(&mut self, index: u32, rectangle: [u32; 4]) {
        let updates = self.texture_updates.get_mut();
        if updates.id != 0 {
            updates.dirty.entry(index)
                .and_modify(|bounds| merge_rectangle(bounds, rectangle))
                .or_insert(rectangle);
        }
    }

    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    pub(super) fn pack_region(&self, viewport: &RgbaFrame, origin: [u32; 2], size: [u32; 2]) -> Result<RgbaFrame> {
        let [width, height] = size;
        let depends_on_viewport = origin[0] < viewport.width() && origin[1] < viewport.height();
        let mut cache = self.packed.borrow_mut();
        if std::mem::take(&mut cache.all_dirty) {
            for entry in &mut cache.entries { entry.valid = false; }
        }
        let previous = cache.entries.iter().position(|entry| entry.origin == origin && entry.size == size)
            .and_then(|index| cache.entries.remove(index));
        if let Some(entry) = previous.as_ref().filter(|entry| entry.valid
            && if depends_on_viewport { entry.viewport.as_ref().is_some_and(|pixels| pixels.matches(viewport)) }
                else { entry.viewport.is_none() })
        {
            let frame = entry.frame.clone();
            cache.entries.push_back(previous.unwrap());
            return Ok(frame);
        }
        let mut canvas = Canvas::new(width, height)?;
        let source_width = viewport.width();
        for y in 0..height {
            let sample_y = origin[1] + y;
            let row = y as usize * width as usize * 4;
            let mut x = 0;
            while x < width {
                let sample_x = origin[0] + x;
                let (count, input) = if sample_y < viewport.height() && sample_x < source_width {
                    let count = (width - x).min(source_width - sample_x);
                    let start = (sample_y as usize * source_width as usize + sample_x as usize) * 4;
                    (count, Some(&viewport.pixels()[start..start + count as usize * 4]))
                } else {
                    self.row_span(sample_x, sample_y, width - x)
                };
                if let Some(input) = input {
                    let start = row + x as usize * 4;
                    canvas.pixels_mut()[start..start + input.len()].copy_from_slice(input);
                }
                x += count;
            }
        }
        // Dirty regions can be written more than once with the same pixels.
        // Preserve the immutable identity if repacking proves output equality.
        let frame = match previous {
            Some(entry) if entry.frame.pixels() == canvas.pixels() => entry.frame,
            _ => canvas.into_frame(),
        };
        let bytes = frame.pixels().len();
        const MAX_BYTES: usize = 16 * 1024 * 1024;
        if bytes <= MAX_BYTES {
            let mut resident: usize = cache.entries.iter().map(|entry| entry.frame.pixels().len()).sum();
            while resident + bytes > MAX_BYTES || cache.entries.len() >= 16 {
                resident -= cache.entries.pop_front().unwrap().frame.pixels().len();
            }
            cache.entries.push_back(PackedRegion { origin, size, frame: frame.clone(), valid: true,
                viewport: depends_on_viewport.then(|| viewport.pixel_identity()) });
        }
        Ok(frame)
    }

    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    fn invalidate_packed(&mut self, origin: [u32; 2], end: [u32; 2]) {
        for entry in &mut self.packed.get_mut().entries {
            if (0..2).all(|axis| origin[axis] < entry.origin[axis] + entry.size[axis] && entry.origin[axis] < end[axis]) {
                entry.valid = false;
            }
        }
    }

    fn tile_bytes(&self) -> u64 {
        u64::from(self.tile[0]) * u64::from(self.tile[1]) * 4
    }

    fn max_resident_tiles(&self, memory: ImageListMemory) -> usize {
        (memory.offscreen_limit() / self.tile_bytes()) as usize
    }

    fn tile_pixels_mut(&mut self, index: u32, memory: ImageListMemory) -> Result<&mut [u8]> {
        let tile_bytes = self.tile_bytes();
        let limit = self.max_resident_tiles(memory);
        if self.pixels.len() >= limit && !self.pixels.contains_key(&index) {
            self.pixels.retain(|_, bytes| list_span_occupies_tile(bytes, 32));
            if self.pixels.len() >= limit {
                bail!("offscreen canvas tile [{}, {}] needs {tile_bytes} bytes with {} resident tiles (budget {} bytes)",
                    index % self.grid[0], index / self.grid[0], self.pixels.len(), memory.offscreen_limit());
            }
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            self.reset_gpu_atlas();
        }
        match self.pixels.entry(index) {
            Entry::Occupied(entry) => Ok(Arc::make_mut(entry.into_mut()).as_mut_slice()),
            Entry::Vacant(entry) => {
                // The resident limit guarantees there is room for at least one tile.
                let tile_bytes = tile_bytes as usize;
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(tile_bytes).context("allocate offscreen canvas tile")?;
                bytes.resize(tile_bytes, 0);
                Ok(Arc::make_mut(entry.insert(Arc::new(bytes))).as_mut_slice())
            }
        }
    }

    fn remove_tile(&mut self, index: u32) {
        if self.pixels.remove(&index).is_some() {
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            {
                self.packed.get_mut().all_dirty = true;
                self.reset_gpu_atlas();
            }
        }
    }

    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    fn reset_gpu_atlas(&mut self) {
        *self.texture_updates.get_mut() = AtlasUpdates::default();
    }

    #[cfg(test)]
    fn set(&mut self, index: u32, x: u32, y: u32, color: Color, memory: ImageListMemory) -> Result<()> {
        if color == Color::TRANSPARENT && !self.pixels.contains_key(&index) {
            return Ok(());
        }
        let rgba = [color.r, color.g, color.b, color.a];
        if self.pixels.get(&index).is_some_and(|bytes| {
            let at = tile_byte_offset(self.tile, x, y); bytes[at..at + 4] == rgba
        }) { return Ok(()); }
        let tile = self.tile;
        let bytes = self.tile_pixels_mut(index, memory)?;
        let offset = tile_byte_offset(tile, x, y);
        let pixels = &mut bytes[offset..offset + 4];
        if pixels == rgba {
            return Ok(());
        }
        pixels.copy_from_slice(&rgba);
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        {
            self.packed.get_mut().all_dirty = true;
            self.mark_gpu_tile(index, [x, y, x + 1, y + 1]);
        }
        Ok(())
    }

    pub(super) fn pixel(&self, x: u32, y: u32) -> Option<Color> {
        self.pixel_sampler()(x, y)
    }

    pub(super) fn pixel_sampler(&self) -> impl Fn(u32, u32) -> Option<Color> + Sync + '_ {
        let Self { tile, grid, pixels, .. } = self;
        move |x, y| {
            let column = x / tile[0];
            let row = y / tile[1];
            if column >= grid[0] || row >= grid[1] {
                return None;
            }
            Some(pixels.get(&(row * grid[0] + column)).map_or(Color::TRANSPARENT, |bytes| {
                let offset = tile_byte_offset(*tile, x, y);
                Color::rgba(bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3])
            }))
        }
    }

    pub(super) fn row_span(&self, x: u32, y: u32, width: u32) -> (u32, Option<&[u8]>) {
        let column = x / self.tile[0];
        let row = y / self.tile[1];
        if column >= self.grid[0] || row >= self.grid[1] {
            return (width, None);
        }
        let count = width.min(self.tile[0] - x % self.tile[0]);
        let bytes = self.pixels.get(&(row * self.grid[0] + column))
            .map(|pixels| {
                let offset = tile_byte_offset(self.tile, x, y);
                &pixels[offset..offset + count as usize * 4]
            });
        (count, bytes)
    }
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
impl cs2_renderer::SceneAtlas for VramOverflow {
    fn dimensions(&self) -> [u32; 2] {
        VramOverflow::dimensions(self)
    }

    fn version(&self) -> (u64, u64) {
        self.gpu_version()
    }

    fn visit_tiles(&self, after: Option<u64>, visitor: &mut dyn FnMut([u32; 2], [u32; 2])) {
        self.visit_gpu_tiles(after, visitor);
    }

    fn row_span(&self, x: u32, y: u32, width: u32) -> (u32, Option<&[u8]>) {
        VramOverflow::row_span(self, x, y, width)
    }
}

fn tile_byte_offset(tile: [u32; 2], x: u32, y: u32) -> usize {
    ((y % tile[1]) as usize * tile[0] as usize + (x % tile[0]) as usize) * 4
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
fn merge_rectangle(area: &mut [u32; 4], [left, top, right, bottom]: [u32; 4]) {
    area[0] = area[0].min(left);
    area[1] = area[1].min(top);
    area[2] = area[2].max(right);
    area[3] = area[3].max(bottom);
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
fn changed_pixel_range(mut changed_bytes: impl DoubleEndedIterator<Item = usize>) -> Option<[u32; 2]> {
    let first = changed_bytes.next()?;
    let last = changed_bytes.next_back().unwrap_or(first);
    Some([(first / 4) as u32, (last / 4) as u32 + 1])
}

#[derive(Default)]
pub(super) struct CanvasNativeState {
    initialized: bool,
    pub(super) mode: u32,
    pub(super) enabled: bool,
    pub(super) active: bool,
    size: [u32; 2],
    tile: [u32; 2],
    grid: [u32; 2],
    memory: ImageListMemory,
    areas: [[u32; 4]; 8],
    split_row: u32,
    tiles: Vec<Option<Tile>>,
    view: Option<(MoviePlaneProjection, BTreeMap<u32, PlaneCamera>)>,
    // Retained for checkpoints written before native 568 used the auxiliary pool.
    offscreen: Option<Canvas>,
}

impl CanvasNativeState {
    pub(crate) fn graph_has_tile_state(&self) -> bool { self.initialized || self.offscreen.is_some() }
    pub(super) fn supports(index: u32) -> bool {
        matches!(index, 541 | 542 | 568 | 858 | 859)
    }
    pub(super) fn tile_size(&self) -> Option<[u32; 2]> {
        self.initialized.then_some(self.tile)
    }
    pub(super) fn tile_bit_depth(&self, index: usize) -> Option<u32> {
        self.tiles
            .get(index)
            .copied()
            .flatten()
            .map(|tile| tile.depth)
    }
    pub(super) fn dirty_tiles(&self) -> Vec<usize> {
        self.tiles
            .iter()
            .enumerate()
            .filter_map(|(index, tile)| tile.is_some_and(|tile| tile.dirty).then_some(index))
            .collect()
    }

    fn stores_pixels(&self) -> bool {
        !self.initialized || (self.mode == 0 && self.enabled && self.active)
    }

    #[cfg(test)]
    fn write_pixel(
        &mut self, target: &mut Canvas, overflow: &mut Option<VramOverflow>,
        x: i32, y: i32, mut color: Color,
    ) -> Result<()> {
        if x < 0 || y < 0 {
            return Ok(());
        }
        let in_viewport = (x as u32) < target.width() && (y as u32) < target.height();
        if in_viewport { target.try_pixels()?; }
        if self.initialized {
            let column = x as u32 / self.tile[0];
            let row = y as u32 / self.tile[1];
            if column >= self.grid[0] || row >= self.grid[1] {
                return Ok(());
            }
            let index = row * self.grid[0] + column;
            let Some(tile) = self.tiles.get_mut(index as usize).and_then(Option::as_mut) else {
                return Ok(());
            };
            if tile.depth == 16 {
                color = Color::rgba(
                    (color.r >> 4) * 17,
                    (color.g >> 4) * 17,
                    (color.b >> 4) * 17,
                    (color.a >> 4) * 17,
                );
            }
            if !in_viewport && (overflow.is_some() || color != Color::TRANSPARENT) {
                overflow.get_or_insert_with(|| VramOverflow::new(self.tile, self.grid))
                    .set(index, x as u32, y as u32, color, self.memory)?;
            }
            tile.dirty = true;
        }
        if in_viewport {
            target.set_pixel(x, y, color)?;
        }
        Ok(())
    }

    fn storage_bounds(&self, target: &Canvas) -> [i32; 4] {
        let size = if self.initialized {
            [self.tile[0] * self.grid[0], self.tile[1] * self.grid[1]]
        } else {
            [target.width(), target.height()]
        };
        [0, 0, size[0] as i32, size[1] as i32]
    }

    fn clear_rectangle(&mut self, target: &mut Canvas, overflow: &mut Option<VramOverflow>, rectangle: [i32; 4]) -> Result<()> {
        if !self.stores_pixels() {
            return Ok(());
        }
        let Some([left, top, right, bottom]) = clipped_rectangle(
            rectangle,
            self.storage_bounds(target),
        ) else {
            return Ok(());
        };
        let [left, top, right, bottom] = [left, top, right, bottom].map(|value| value as u32);
        target.try_pixels()?;
        if !self.initialized {
            zero_tile(target, left, top, [right - left, bottom - top])?;
            return Ok(());
        }
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        if let Some(atlas) = overflow.as_mut() { atlas.invalidate_packed([left, top], [right, bottom]); }

        let [tile_width, tile_height] = self.tile;
        let viewport = [target.width(), target.height()];
        for row in top / tile_height..=(bottom - 1) / tile_height {
            for column in left / tile_width..=(right - 1) / tile_width {
                let index = row * self.grid[0] + column;
                let Some(tile) = self.tiles.get_mut(index as usize).and_then(Option::as_mut) else { continue };
                tile.dirty = true;
                let [tile_x, tile_y] = [column * tile_width, row * tile_height];
                let [x0, y0] = [left.max(tile_x), top.max(tile_y)];
                let [x1, y1] = [right.min(tile_x + tile_width), bottom.min(tile_y + tile_height)];
                zero_tile(target, x0, y0, [x1 - x0, y1 - y0])?;
                if let Some(atlas) = overflow.as_mut() {
                    if [x0, y0, x1, y1] == [tile_x, tile_y, tile_x + tile_width, tile_y + tile_height] {
                        atlas.remove_tile(index);
                        continue;
                    }
                    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                    let track_updates = atlas.texture_updates.get_mut().id != 0;
                    let Some(bytes) = atlas.pixels.get_mut(&index) else { continue };
                    // A no-op clear must preserve an already shared tile lease.
                    let stride = tile_width as usize * 4;
                    let end = (x1 - tile_x) as usize * 4;
                    if !(y0..y1).any(|y| {
                        let left = if y < viewport[1] { x0.max(viewport[0]) } else { x0 };
                        if left >= x1 { return false; }
                        let start = (left - tile_x) as usize * 4;
                        let row = (y - tile_y) as usize * stride;
                        list_span_occupies_tile(&bytes[row + start..row + end], 32)
                    }) { continue; }
                    let bytes = Arc::make_mut(bytes);
                    // Only the part outside the viewport is owned by the
                    // sparse atlas. Clearing unused space never allocates it.
                    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                    let mut changed = None;
                    for y in y0..y1 {
                        let left = if y < viewport[1] { x0.max(viewport[0]) } else { x0 };
                        if left < x1 {
                            let start = (left - tile_x) as usize * 4;
                            let row = (y - tile_y) as usize * stride;
                            let pixels = &mut bytes[row + start..row + end];
                            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                            if track_updates && list_span_occupies_tile(pixels, 32) {
                                let changed_bytes = pixels.iter().enumerate()
                                    .filter_map(|(index, &byte)| (byte != 0).then_some(index));
                                if let Some([first, end]) = changed_pixel_range(changed_bytes) {
                                    let row = [left + first, y, left + end, y + 1];
                                    match &mut changed {
                                        Some(bounds) => merge_rectangle(bounds, row),
                                        None => changed = Some(row),
                                    }
                                }
                            }
                            pixels.fill(0);
                        }
                    }
                    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                    if let Some(bounds) = changed { atlas.mark_gpu_tile(index, bounds); }
                }
            }
        }
        Ok(())
    }

    fn copy_image(
        &mut self,
        target: &mut Canvas,
        overflow: &mut Option<VramOverflow>,
        source: &RgbaFrame,
        at: [i32; 2],
        rectangle: [i32; 4],
    ) -> Result<()> {
        if !self.stores_pixels() {
            return Ok(());
        }
        let [width, height] = [
            i32::try_from(source.width())?,
            i32::try_from(source.height())?,
        ];
        let offset = source.metadata().offset;
        let Some(from) = clipped_rectangle(rectangle, [offset[0], offset[1], width, height]) else {
            return Ok(());
        };
        let from_local = [
            from[0].wrapping_sub(offset[0]),
            from[1].wrapping_sub(offset[1]),
        ];
        let destination = [at[0].wrapping_add(offset[0]), at[1].wrapping_add(offset[1])];
        let Some(to) = clipped_rectangle(
            [
                destination[0],
                destination[1],
                from[2] - from[0],
                from[3] - from[1],
            ],
            self.storage_bounds(target),
        ) else {
            return Ok(());
        };
        let source_at = [
            from_local[0] + to[0].wrapping_sub(destination[0]),
            from_local[1] + to[1].wrapping_sub(destination[1]),
        ];
        // Native 115/367's canvas path walks the decoded bitmap with a
        // positive pitch. RgbaFrame and the destination atlas are top-down.
        self.copy_list_rectangle(source, target, overflow,
            Rect::new(source_at[0], source_at[1], (to[2] - to[0]) as u32, (to[3] - to[1]) as u32),
            [to[0] - source_at[0], to[1] - source_at[1]])
    }

    pub(super) fn copy_list_rectangle(
        &mut self,
        source: &RgbaFrame,
        target: &mut Canvas,
        overflow: &mut Option<VramOverflow>,
        rectangle: Rect,
        offset: [i32; 2],
    ) -> Result<()> {
        if !self.stores_pixels() {
            return Ok(());
        }
        let [_, _, width, height] = self.storage_bounds(target);
        let [offset_x, offset_y] = offset.map(i64::from);
        let [left, top] = [i64::from(rectangle.x), i64::from(rectangle.y)];
        let source_left = left.max(0).max(-offset_x);
        let source_top = top.max(0).max(-offset_y);
        let source_right = (left + i64::from(rectangle.width))
            .min(i64::from(source.width()))
            .min(i64::from(width) - offset_x);
        let source_bottom = (top + i64::from(rectangle.height))
            .min(i64::from(source.height()))
            .min(i64::from(height) - offset_y);
        if source_left >= source_right || source_top >= source_bottom {
            return Ok(());
        }

        let destination_left = (source_left + offset_x) as u32;
        let destination_right = (source_right + offset_x) as u32;
        let (target_width, target_height) = target.dimensions();
        if destination_left < target_width && (source_top + offset_y) < i64::from(target_height) {
            target.try_pixels()?;
        }
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        if let Some(atlas) = overflow.as_mut() {
            atlas.invalidate_packed([destination_left, (source_top + offset_y) as u32],
                [destination_right, (source_bottom + offset_y) as u32]);
        }
        let source_stride = source.width() as usize * 4;
        let target_stride = target_width as usize * 4;
        for source_y in source_top..source_bottom {
            let destination_y = (source_y + offset_y) as u32;
            let mut destination_x = destination_left;
            while destination_x < destination_right {
                let in_viewport = destination_y < target_height && destination_x < target_width;
                let mut end = if in_viewport {
                    destination_right.min(target_width)
                } else {
                    destination_right
                };
                let mut depth = 32;
                let mut tile_index = 0;
                if self.initialized {
                    let column = destination_x / self.tile[0];
                    let row = destination_y / self.tile[1];
                    tile_index = row * self.grid[0] + column;
                    end = end.min((column + 1) * self.tile[0]);
                    let Some(tile) = self.tiles.get_mut(tile_index as usize).and_then(Option::as_mut) else {
                        destination_x = end;
                        continue;
                    };
                    depth = tile.depth;
                    tile.dirty = true;
                }
                let source_x = source_left as usize + (destination_x - destination_left) as usize;
                let source_start = source_y as usize * source_stride + source_x * 4;
                let byte_count = (end - destination_x) as usize * 4;
                let input = &source.pixels()[source_start..source_start + byte_count];
                if in_viewport {
                    let start = destination_y as usize * target_stride + destination_x as usize * 4;
                    copy_list_span(&mut target.try_pixels_mut()?[start..start + byte_count], input, depth);
                } else if overflow.as_ref().is_some_and(|atlas| atlas.pixels.contains_key(&tile_index))
                    || list_span_occupies_tile(input, depth)
                {
                    let atlas = overflow.get_or_insert_with(|| VramOverflow::new(self.tile, self.grid));
                    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                    let track_updates = atlas.texture_updates.get_mut().id != 0;
                    let output = atlas.tile_pixels_mut(tile_index, self.memory)?;
                    let start = tile_byte_offset(self.tile, destination_x, destination_y);
                    let pixels = &mut output[start..start + byte_count];
                    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                    let changed = if track_updates && (depth == 16 || pixels != input) {
                        let changed_bytes = pixels.iter().zip(input).enumerate()
                            .filter_map(|(index, (&old, &new))| {
                                let new = if depth == 16 { (new >> 4) * 17 } else { new };
                                (old != new).then_some(index)
                            });
                        changed_pixel_range(changed_bytes)
                    } else {
                        None
                    };
                    copy_list_span(pixels, input, depth);
                    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                    if let Some([first, end]) = changed {
                        atlas.mark_gpu_tile(tile_index,
                            [destination_x + first, destination_y, destination_x + end, destination_y + 1]);
                    }
                }
                destination_x = end;
            }
        }
        Ok(())
    }
}

fn list_span_occupies_tile(input: &[u8], depth: u32) -> bool {
    // The overflow atlas stores RGB even at zero alpha. A 16-bit tile
    // discards the low nibble of every channel, including alpha.
    let mask = if depth == 16 { 0xf0u8 } else { u8::MAX };
    let word_mask = u64::from_ne_bytes([mask; 8]);
    let (words, tail) = input.as_chunks::<8>();
    words.iter().any(|&word| u64::from_ne_bytes(word) & word_mask != 0)
        || tail.iter().any(|&byte| byte & mask != 0)
}

fn copy_list_span(target: &mut [u8], source: &[u8], depth: u32) {
    if depth == 16 {
        for (target, source) in target.iter_mut().zip(source) {
            *target = (source >> 4) * 17;
        }
    } else {
        target.copy_from_slice(source);
    }
}

impl LoggingHost<'_> {
    pub(super) fn clear_graphics_canvas_rect(&mut self, rectangle: [i32; 4]) -> Result<()> {
        self.ensure_canvas_state()?;
        if let Some(canvas) = self.scene.canvas.as_deref_mut() {
            self.data_services
                .canvas_native
                .clear_rectangle(canvas, &mut self.data_services.planes.vram_overflow, rectangle)?;
        }
        Ok(())
    }

    pub(super) fn copy_image_to_graphics_canvas(
        &mut self,
        source: &RgbaFrame,
        at: [i32; 2],
        rectangle: [i32; 4],
    ) -> Result<()> {
        self.ensure_canvas_state()?;
        if let Some(canvas) = self.scene.canvas.as_deref_mut() {
            self.data_services
                .canvas_native
                .copy_image(canvas, &mut self.data_services.planes.vram_overflow, source, at, rectangle)?;
        }
        Ok(())
    }

    pub(super) fn ensure_canvas_state(&mut self) -> Result<()> {
        if self.data_services.canvas_native.initialized {
            if let Some(movie) = self.media.movie_host.as_deref() {
                self.data_services.canvas_native.view = Some((
                    movie.planes.projection.clone(),
                    movie.planes.cameras.clone(),
                ));
            }
            return Ok(());
        }
        let Some(canvas) = self.scene.canvas.as_ref() else {
            return Ok(());
        };
        let size = [canvas.width(), canvas.height()];
        let xml = self.resources.startup_configuration()?;
        let (tile, grid) = texture_geometry(xml.as_ref(), size)?;
        let value = |path: &[&[u8]], default: i32| {
            xml.as_ref()
                .map_or(default, |xml| xml.integer(path, default)) as u32
        };
        let count = u64::from(grid[0]) * u64::from(grid[1]);
        let mut areas = [[u32::MAX; 4]; 8];
        for (index, area) in areas.iter_mut().enumerate() {
            let name = format!("area{index:02}");
            for (field, key) in [b"sx".as_slice(), b"sy", b"dx", b"dy"]
                .into_iter()
                .enumerate()
            {
                area[field] = value(&[b"document", b"TEXTURE", name.as_bytes(), key], -1);
            }
        }
        let view = self.media.movie_host.as_deref().map(|movie| {
            (
                movie.planes.projection.clone(),
                movie.planes.cameras.clone(),
            )
        });
        self.data_services.canvas_native = CanvasNativeState {
            initialized: true,
            mode: 0,
            enabled: true,
            active: true,
            size,
            tile,
            grid,
            memory: self.data_services.image_list_memory,
            areas,
            split_row: value(&[b"document", b"TEXTURE", b"bpp16y"], 0),
            tiles: vec![
                Some(Tile {
                    depth: 32,
                    dirty: false
                });
                count as usize
            ],
            view,
            offscreen: None,
        };
        Ok(())
    }

    pub(super) fn canvas_native(
        &mut self,
        index: u32,
        args: &[u8],
        _vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        // The depth wrapper consumes both float DWORDs before context gates.
        let depth = if matches!(index, 568 | 859) {
            let offset = if index == 859 { 4 } else { 0 };
            Some([
                f32::from_bits(read_u32(args, offset)?),
                f32::from_bits(read_u32(args, offset + 4)?),
            ])
        } else {
            None
        };
        let auxiliary = if matches!(index, 858 | 859) {
            Some(read_u32(args, 0)?)
        } else {
            None
        };
        let result = (|| -> Result<()> {
            self.ensure_canvas_state()?;
            let (initialized, mode, enabled, surface_size) = {
                let state = &self.data_services.canvas_native;
                (state.initialized, state.mode, state.enabled, state.size)
            };
            if !initialized || mode != 0 || !enabled || self.scene.canvas.is_none() {
                return Ok(());
            }
            match index {
                858 => {
                    self.ensure_configuration_state()?;
                    if self
                        .data_services
                        .configuration
                        .platform_value("D3D/backbuffer")
                        != Some(0)
                    {
                        let size = self
                            .scene.back_buffer
                            .as_ref()
                            .map_or(self.data_services.canvas_native.size, |buffer| {
                                [buffer.width(), buffer.height()]
                            });
                        let limit = self.data_services.tasks.render.auxiliary_dimension_limit();
                        self.data_services.tasks.render.prepare_auxiliary_targets(
                            auxiliary.unwrap(),
                            size,
                            limit,
                        )?;
                    }
                }
                568 | 859 => {
                    let slot = if index == 568 {
                        // 568 allocates one target and captures into slot zero
                        // through the same depth-range draw as explicit 859.
                        let size = self.scene.back_buffer.as_ref().map_or(surface_size, |buffer| {
                            [buffer.width(), buffer.height()]
                        });
                        let policy = self.frame_effect_capture_policy()?;
                        if !self.data_services.tasks.render.prepare_effect_auxiliary(1, size, policy)? {
                            return Ok(());
                        }
                        0
                    } else {
                        auxiliary.unwrap()
                    };
                    let Some(target) = self.data_services.tasks.render.auxiliary_target(slot)
                    else {
                        return Ok(());
                    };
                    let mut output = Canvas::new(target.width(), target.height())?;
                    let [lower, upper] = depth.unwrap();
                    self.draw_scene_depth_range(&mut output, lower, upper)?;
                    self.data_services
                        .tasks
                        .render
                        .replace_auxiliary_target(slot, output)?;
                }
                541 => {
                    let [x, y, w, h] =
                        [0, 4, 8, 12].map(|at| read_u32(args, at).map(|value| value as i32));
                    let (x, y, w, h) = (x?, y?, w?, h?);
                    let right = x.wrapping_add(w);
                    let bottom = y.wrapping_add(h);
                    if right <= x || bottom <= y {
                        return Ok(());
                    }
                    let state = &mut self.data_services.canvas_native;
                    let canvas = self.scene.canvas.as_mut().unwrap();
                    canvas.try_pixels()?;
                    for at in 0..state.tiles.len() {
                        let column = at as u32 % state.grid[0];
                        let row = at as u32 / state.grid[0];
                        let left = i64::from(column) * i64::from(state.tile[0]);
                        let top = i64::from(row) * i64::from(state.tile[1]);
                        if left >= i64::from(right)
                            || top >= i64::from(bottom)
                            || left + i64::from(state.tile[0]) <= i64::from(x)
                            || top + i64::from(state.tile[1]) <= i64::from(y)
                        {
                            continue;
                        }
                        if state.tiles[at].take().is_some() {
                            zero_tile(canvas, left as u32, top as u32, state.tile)?;
                            if let Some(overflow) = self.data_services.planes.vram_overflow.as_mut() {
                                overflow.remove_tile(at as u32);
                            }
                        }
                    }
                }
                542 => {
                    self.scene.canvas.as_ref().unwrap().try_pixels()?;
                    let state = &mut self.data_services.canvas_native;
                    let mut visits = 0usize;
                    for low in [true, false] {
                        for area in state.areas {
                            if area[0] == u32::MAX {
                                continue;
                            }
                            let end_x = area[0].wrapping_add(area[2]) as i32;
                            let end_y = area[1].wrapping_add(area[3]) as i32;
                            let start_y = if low {
                                (area[1] as i32).max(state.split_row as i32)
                            } else {
                                area[1] as i32
                            };
                            let end_y = if low {
                                end_y
                            } else {
                                end_y.min(state.split_row as i32)
                            };
                            for row in start_y..end_y {
                                for column in area[0] as i32..end_x {
                                    visits += 1;
                                    if visits > 1_000_000 {
                                        bail!("canvas preparation exceeds one million positions");
                                    }
                                    let at = (row as u32)
                                        .wrapping_mul(state.grid[0])
                                        .wrapping_add(column as u32)
                                        as usize;
                                    let tile = state
                                        .tiles
                                        .get_mut(at)
                                        .context("canvas preparation index is outside its grid")?;
                                    if tile.is_none() {
                                        *tile = Some(Tile {
                                            depth: if low { 16 } else { 32 },
                                            dirty: false,
                                        });
                                        zero_tile(
                                            self.scene.canvas.as_mut().unwrap(),
                                            (column as u32).wrapping_mul(state.tile[0]),
                                            (row as u32).wrapping_mul(state.tile[1]),
                                            state.tile,
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                }
                _ => bail!("canvas native {index} has no contract"),
            }
            Ok(())
        })();
        result.map(|()| NativeReturn::Continue).map_err(|error| {
            self.observation.events.push(super::LogicEvent {
                frame: self.observation.frame,
                kind: "canvas-error".into(),
                detail: error.to_string(),
            });
            native_state_error("canvas operation failed; see canvas-error")
        })
    }

    /// Repaints ordinary drawables for 568 and render-task work passes. The
    /// range comparison intentionally preserves unordered NaN comparisons.
    pub(super) fn draw_scene_depth_range(
        &mut self,
        output: &mut Canvas,
        lower: f32,
        upper: f32,
    ) -> Result<()> {
        self.ensure_canvas_state()?;
        let (projection, cameras) = self
            .data_services
            .canvas_native
            .view
            .clone()
            .context("offscreen draw has no saved frame view")?;
        if upper <= 0. {
            return Ok(());
        }
        let source = self
            .scene.canvas
            .as_ref()
            .context("offscreen draw has no source canvas")?;
        let source =
            RgbaFrame::from_rgba8(source.width(), source.height(), source.try_pixels()?.to_vec())?;
        let mut depths = BTreeMap::new();
        if let Some(movie) = self.media.movie_host.as_deref() {
            for node in self.scene.scene_nodes.values() {
                if let Some(mut depth) = movie.movie_plane_depth(node.id) {
                    if let Some(properties) = movie.planes.properties.get(&node.id)
                        && let Some(offset) = properties.parent_offset
                        && let Some(parent) = self.scene.scene_nodes.get(&node.parent)
                    {
                        let base = movie
                            .planes
                            .properties
                            .get(&parent.id)
                            .map_or(5000., |properties| properties.base[2]);
                        depth = base + offset[2];
                    }
                    depths.insert(node.id, depth);
                }
            }
        }
        self.data_services.planes.draw_order_with_depths(
            self.scene.scene_nodes, |id| depths.get(&id).copied(),
        );
        let order = self.data_services.planes.draw_order().to_vec();
        for id in order {
            let Some(node) = self.scene.scene_nodes.get(&id) else {
                continue;
            };
            let depth = self.data_services.planes.current_draw_depth(id);
            if depth < lower {
                continue;
            }
            if depth >= upper {
                break;
            }
            if !node.visible || !node.initialized {
                continue;
            }
            if super::particle_native::draw_ordinary_task(
                id, output, self.scene.particles, &projection, &cameras, lower, upper,
            )? { continue; }
            if self.data_services.css_models.draw(id, output, self.resources, self.execution.text_encoding)? { continue; }
            if self.data_services.particle_external.draw(id, output, self.scene.particles)? { continue; }
            if super::native_tasks::RenderTaskStore::supports_kind(node.kind) {
                // Retained effects submit through the single window callback.
                // Repainting a source range must not recurse into that callback.
                continue;
            }
            if self.data_services.emote.draw_scene_task(node, output)? {
                continue;
            }
            if self
                .data_services
                .tasks
                .javascript
                .render_plane(output, node)?
            {
                continue;
            }
            if let Some(movie) = self.media.movie_host.as_deref_mut()
                && movie.draw_movie_plane(output, node, self.scene.scene_nodes)?
            {
                continue;
            }
            if self.draw_kx_geometry_into(output, node, &source, &cameras, &projection)? {
                continue;
            }
            if super::plane_native::draw_plane_with_view(
                output,
                node,
                &self.data_services.planes,
                Some(&source),
                &cameras,
                &projection,
            )? {
                continue;
            }
            if matches!(node.kind,0|1|6|8|11..=13|15|16|32..=49|55|63) {
                continue;
            }
            bail!(
                "task {id} type {} has no concrete offscreen drawable",
                node.kind
            );
        }
        draw_text_range(self.data_services, self.scene.scene_nodes, output, lower, upper)?;
        Ok(())
    }
}

/// Message owners submit their already prepared surfaces; offscreen capture
/// never advances reveal timing, handlers or the message interpreter.
pub(super) fn draw_text_range(
    services: &mut super::data_services::DataServices,
    nodes: &BTreeMap<u32, super::SceneNode>,
    output: &mut Canvas,
    lower: f32,
    upper: f32,
) -> Result<()> {
    let mut ids: Vec<_> = services.messages.objects().keys().copied().collect();
    ids.sort_by_key(|id| {
        nodes
            .get(id)
            .map(|node| (node.position[2] as i32, *id as i32))
    });
    for id in ids {
        let Some(node) = nodes.get(&id) else {
            continue;
        };
        if node.position[2] < lower
            || node.position[2] >= upper
            || !node.visible
            || !matches!(node.kind, 48 | 63)
        {
            continue;
        }
        if services
            .tasks
            .message_task_state(id)
            .is_none_or(|(kind, deletion, _)| kind != node.kind || deletion != 0)
        {
            continue;
        }
        let Some(object) = services.messages.object(id) else {
            continue;
        };
        services.message_device.sync_object(object)?;
        let Some(view) = services.message_device.surface(id as i32) else {
            continue;
        };
        let Some(configuration) = object.configuration() else {
            continue;
        };
        let Some((size, offset)) = object.registered_geometry() else {
            continue;
        };
        if node
            .position
            .iter()
            .chain(node.scale.iter())
            .any(|value| !value.is_finite())
        {
            bail!("offscreen message plane has nonfinite coordinates");
        }
        let shift = configuration.canvas_offset();
        let dx = i64::from(shift[0]) - i64::from(offset[0]);
        let dy = i64::from(shift[1]) - i64::from(offset[1]);
        let width = view.submitted.width();
        let height = view.submitted.height();
        let mut pixels = vec![0; view.submitted.pixels().len()];
        for y in 0..height {
            for x in 0..width {
                let sx = i64::from(x) - dx;
                let sy = i64::from(y) - dy;
                if sx < 0 || sy < 0 || sx >= i64::from(width) || sy >= i64::from(height) {
                    continue;
                }
                let from = (sy as usize * width as usize + sx as usize) * 4;
                let to = (y as usize * width as usize + x as usize) * 4;
                pixels[to..to + 4].copy_from_slice(&view.submitted.pixels()[from..from + 4]);
            }
        }
        super::message_backend::draw_message_plane(
            output,
            RgbaFrame::from_rgba8(width, height, pixels)?,
            node,
            offset,
            size,
        )?;
    }
    let mut ids: Vec<_> = services.messages.legacy.objects().keys().copied().collect();
    ids.sort_by_key(|id| {
        nodes
            .get(id)
            .map(|node| (node.position[2] as i32, *id as i32))
    });
    for id in ids {
        let Some(node) = nodes.get(&id) else {
            continue;
        };
        if node.position[2] < lower || node.position[2] >= upper {
            continue;
        }
        if services
            .tasks
            .message_task_state(id)
            .is_none_or(|(kind, deletion, _)| {
                kind != super::legacy_text_native::LEGACY_STRING_KIND || deletion != 0
            })
        {
            continue;
        }
        if let Some(object) = services.messages.legacy.object(id) {
            object.draw(output, node)?;
        }
    }
    Ok(())
}

/// Both inputs are XYWH; outputs are clipped, exclusive endpoints.
fn clipped_rectangle(rectangle: [i32; 4], bounds: [i32; 4]) -> Option<[i32; 4]> {
    let right = rectangle[0].wrapping_add(rectangle[2]);
    let bottom = rectangle[1].wrapping_add(rectangle[3]);
    let bounds_right = bounds[0].wrapping_add(bounds[2]);
    let bounds_bottom = bounds[1].wrapping_add(bounds[3]);
    let left = rectangle[0].max(bounds[0]);
    let top = rectangle[1].max(bounds[1]);
    let right = right.min(bounds_right);
    let bottom = bottom.min(bounds_bottom);
    (left < right && top < bottom).then_some([left, top, right, bottom])
}

fn zero_tile(canvas: &mut Canvas, x: u32, y: u32, size: [u32; 2]) -> Result<()> {
    if x >= canvas.width() || y >= canvas.height() {
        return Ok(());
    }
    let right = x.saturating_add(size[0]).min(canvas.width());
    for row in y..y.saturating_add(size[1]).min(canvas.height()) {
        let start = (row as usize * canvas.width() as usize + x as usize) * 4;
        let end = start + (right - x) as usize * 4;
        canvas.try_pixels_mut()?[start..end].fill(0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    #[test]
    fn scene_atlas_adapter_preserves_versions_tiles_and_rows() -> Result<()> {
        use cs2_renderer::SceneAtlas;

        let mut atlas = VramOverflow::new([2, 2], [2, 1]);
        let (id, initial_version) = SceneAtlas::version(&atlas);
        assert_ne!(id, 0);
        assert_eq!(initial_version, 0);
        atlas.set(1, 2, 0, Color::rgba(40, 50, 60, 70), ImageListMemory::default())?;

        let view: &dyn SceneAtlas = &atlas;
        assert_eq!(view.dimensions(), [4, 2]);
        assert_eq!(view.version(), (id, 1));
        assert_eq!(view.row_span(2, 0, 2), (2, Some(&[40, 50, 60, 70, 0, 0, 0, 0][..])));
        assert_eq!(visit_atlas_rectangles(view, Some(0)), [([2, 0], [1, 1])]);
        assert!(visit_atlas_rectangles(view, Some(1)).is_empty());

        let frozen = atlas.snapshot();
        atlas.set(0, 0, 1, Color::rgb(10, 20, 30), ImageListMemory::default())?;
        atlas.set(1, 2, 1, Color::rgb(20, 30, 40), ImageListMemory::default())?;
        atlas.set(1, 3, 1, Color::rgb(30, 40, 50), ImageListMemory::default())?;
        assert_eq!(atlas.gpu_version(), (id, 2));
        assert_eq!(visit_atlas_rectangles(&atlas, Some(1)), [([0, 1], [1, 1]), ([2, 1], [2, 1])]);
        let full = [([0, 0], [2, 2]), ([2, 0], [2, 2])];
        assert_eq!(visit_atlas_rectangles(&atlas, Some(0)), full);
        assert_eq!(visit_atlas_rectangles(&atlas, None), full);

        let restored = VramOverflow::from_snapshot(&frozen);
        assert_eq!(restored.gpu_version(), (id, 1));
        assert_eq!(restored.texture_updates.borrow().versions, frozen.gpu().2);
        assert_eq!(visit_atlas_rectangles(&restored, Some(0)), [([2, 0], [1, 1])]);
        let full_tile_snapshot = SceneOverflowSnapshot::new(
            [2, 2], [2, 1], frozen.pixels().clone(), frozen.gpu().clone(),
        );
        assert_eq!(visit_atlas_rectangles(&VramOverflow::from_snapshot(&full_tile_snapshot), Some(0)),
            [([2, 0], [2, 2])]);

        let cloned = atlas.clone();
        assert_ne!(cloned.gpu_version().0, id);
        assert_eq!(visit_atlas_rectangles(&cloned, None), full);
        atlas.remove_tile(1);
        assert_ne!(atlas.gpu_version().0, id);
        assert_eq!(visit_atlas_rectangles(&atlas, None), [([0, 0], [2, 2])]);
        Ok(())
    }

    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    fn visit_atlas_rectangles(atlas: &dyn cs2_renderer::SceneAtlas, after: Option<u64>) -> Vec<([u32; 2], [u32; 2])> {
        let mut visited = Vec::new();
        atlas.visit_tiles(after, &mut |origin, size| visited.push((origin, size)));
        visited
    }

    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    #[test]
    fn overflow_list_copy_and_clear_only_publish_changed_pixels() -> Result<()> {
        for depth in [16, 32] {
            let mut target = Canvas::new(4, 1)?;
            let mut overflow = Some(VramOverflow::new([4, 4], [2, 1]));
            let mut state = CanvasNativeState {
                initialized: true,
                enabled: true,
                active: true,
                size: [4, 1],
                tile: [4, 4],
                grid: [2, 1],
                tiles: vec![Some(Tile { depth, dirty: false }); 2],
                ..CanvasNativeState::default()
            };
            let (id, revision) = overflow.as_ref().context("initial overflow")?.gpu_version();
            assert_eq!(revision, 0);

            let mut pixels = vec![0; 4 * 4 * 4];
            pixels[20] = 0x30;
            pixels[43] = 0x60;
            let source = RgbaFrame::from_rgba8(4, 4, pixels.clone())?;
            let rect = Rect::new(0, 0, 4, 4);
            state.copy_list_rectangle(&source, &mut target, &mut overflow, rect, [4, 0])?;
            let snapshot = overflow.as_ref().context("copied overflow")?.snapshot();
            let restored = VramOverflow::from_snapshot(&snapshot);
            assert_eq!(restored.gpu_version(), (id, 1));
            assert_eq!(visit_atlas_rectangles(&restored, Some(0)), [([5, 1], [2, 2])]);

            if depth == 16 {
                for byte in &mut pixels { *byte |= 0x0f; }
            }
            let equivalent = RgbaFrame::from_rgba8(4, 4, pixels)?;
            state.copy_list_rectangle(&equivalent, &mut target, &mut overflow, rect, [4, 0])?;
            assert_eq!(overflow.as_ref().context("unchanged overflow")?.gpu_version(), (id, 1));

            state.clear_rectangle(&mut target, &mut overflow, [4, 0, 2, 4])?;
            let cleared = overflow.as_ref().context("partially cleared overflow")?;
            assert_eq!(cleared.gpu_version(), (id, 2));
            assert_eq!(visit_atlas_rectangles(cleared, Some(1)), [([5, 1], [1, 1])]);
            assert_eq!(cleared.pixel(5, 1), Some(Color::TRANSPARENT));
            assert_eq!(cleared.pixel(6, 2), Some(Color::rgba(0, 0, 0, if depth == 16 { 0x66 } else { 0x60 })));

            state.clear_rectangle(&mut target, &mut overflow, [4, 0, 2, 4])?;
            assert_eq!(overflow.as_ref().context("repeated clear")?.gpu_version(), (id, 2));
        }
        Ok(())
    }

    #[test]
    fn immutable_overflow_tiles_use_cow_and_survive_live_tile_removal() -> Result<()> {
        let mut atlas = VramOverflow::new([2, 2], [2, 1]);
        let memory = ImageListMemory::default();
        atlas.set(0, 0, 0, Color::rgb(10, 20, 30), memory)?;
        atlas.set(1, 2, 0, Color::rgb(40, 50, 60), memory)?;
        let frozen = atlas.snapshot();
        assert!(Arc::ptr_eq(&frozen.pixels()[&0], &atlas.pixels[&0]));
        atlas.set(0, 0, 0, Color::rgb(10, 20, 30), memory)?;
        assert!(Arc::ptr_eq(&frozen.pixels()[&0], &atlas.pixels[&0]));
        atlas.set(0, 0, 0, Color::rgb(70, 80, 90), memory)?;
        assert!(!Arc::ptr_eq(&frozen.pixels()[&0], &atlas.pixels[&0]));
        assert!(Arc::ptr_eq(&frozen.pixels()[&1], &atlas.pixels[&1]));
        atlas.remove_tile(1); drop(atlas);
        let observed = std::thread::spawn(move || [frozen.pixel(0, 0), frozen.pixel(2, 0)]).join().unwrap();
        assert_eq!(observed, [Some(Color::rgb(10, 20, 30)), Some(Color::rgb(40, 50, 60))]);
        Ok(())
    }

    #[test]
    fn scene_overflow_snapshot_preserves_16bit_quantization_and_offsets() -> Result<()> {
        let mut target = Canvas::new(1, 1)?;
        let mut overflow = None;
        let mut state = CanvasNativeState {
            initialized: true,
            enabled: true,
            active: true,
            size: [1, 1],
            tile: [2, 2],
            grid: [2, 2],
            tiles: vec![Some(Tile { depth: 16, dirty: false }); 4],
            ..CanvasNativeState::default()
        };
        state.write_pixel(&mut target, &mut overflow, 2, 3, Color::rgba(0x1f, 0x2f, 0x3f, 0x4f))?;
        state.write_pixel(&mut target, &mut overflow, 3, 3, Color::rgba(0xaf, 0xbf, 0xcf, 0xdf))?;

        let frozen = overflow.as_ref().unwrap().snapshot();
        assert_eq!(frozen.pixel(2, 3), Some(Color::rgba(0x11, 0x22, 0x33, 0x44)));
        assert_eq!(frozen.pixel(3, 3), Some(Color::rgba(0xaa, 0xbb, 0xcc, 0xdd)));
        assert_eq!(frozen.pixel(2, 2), Some(Color::TRANSPARENT));
        assert_eq!(frozen.pixel(4, 3), None);
        assert_eq!(VramOverflow::from_snapshot(&frozen).pixel(3, 3), frozen.pixel(3, 3));
        Ok(())
    }

    use super::*;
    use crate::SceneNode;
    use crate::plane_native::{PlaneServices, draw_plane};

    #[test]
    fn ordinary_image_copy_preserves_top_down_rows_in_the_canvas_atlas() -> Result<()> {
        let source = RgbaFrame::from_rgba8(
            1,
            3,
            vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255],
        )?;
        let mut canvas = Canvas::new(1, 2)?;
        let mut overflow = None;
        let mut state = CanvasNativeState {
            initialized: true,
            enabled: true,
            active: true,
            size: [1, 2],
            tile: [1, 2],
            grid: [1, 2],
            tiles: vec![Some(Tile { depth: 32, dirty: false }); 2],
            ..CanvasNativeState::default()
        };
        // Crop off the first source row and copy across the viewport edge.
        state.copy_image(&mut canvas, &mut overflow, &source, [0, 1], [0, 1, 1, 2])?;
        assert_eq!(canvas.pixel(0, 1)?, Color::rgb(0, 255, 0));
        assert_eq!(overflow.unwrap().pixel(0, 2), Some(Color::rgb(0, 0, 255)));
        Ok(())
    }

    #[test]
    fn list_row_copies_match_scalar_writes() -> Result<()> {
        let make_state = || CanvasNativeState {
            initialized: true,
            enabled: true,
            active: true,
            size: [5, 4],
            tile: [4, 3],
            grid: [3, 3],
            tiles: (0..9)
                .map(|index| {
                    (index != 4).then_some(Tile {
                        depth: if index % 2 == 0 { 16 } else { 32 },
                        dirty: false,
                    })
                })
                .collect(),
            ..CanvasNativeState::default()
        };
        let transparent = RgbaFrame::from_rgba8(13, 10, vec![0; 13 * 10 * 4])?;
        let below_quantization = RgbaFrame::from_rgba8(13, 10, vec![15; 13 * 10 * 4])?;
        let pattern = RgbaFrame::from_rgba8(
            13,
            10,
            (0..13 * 10 * 4).map(|index| (index * 37) as u8).collect(),
        )?;
        let test_cases = [
            (&below_quantization, Rect::new(8, 0, 4, 3), [0, 0]),
            (&pattern, Rect::new(-2, -3, 17, 15), [-2, -1]),
            (&pattern, Rect::new(0, 0, 11, 8), [3, 2]),
            (&transparent, Rect::new(1, 2, 11, 10), [1, 1]),
            (&pattern, Rect::new(0, 0, 13, 10), [i32::MAX, i32::MIN]),
        ];

        for (mut expected_state, mut actual_state) in [
            (make_state(), make_state()),
            (CanvasNativeState::default(), CanvasNativeState::default()),
        ] {
            let mut expected = Canvas::new(5, 4)?;
            expected.clear(Color::rgba(12, 34, 56, 78));
            let mut actual = expected.clone();
            let mut expected_overflow = None;
            let mut actual_overflow = None;
            let [_, _, width, height] = expected_state.storage_bounds(&expected);
            for (source, rect, [offset_x, offset_y]) in test_cases {
                for tile in expected_state.tiles.iter_mut().flatten() {
                    tile.dirty = false;
                }
                for tile in actual_state.tiles.iter_mut().flatten() {
                    tile.dirty = false;
                }
                let right = (rect.x + rect.width as i32).min(source.width() as i32);
                let bottom = (rect.y + rect.height as i32).min(source.height() as i32);
                for source_y in rect.y.max(0)..bottom {
                    for source_x in rect.x.max(0)..right {
                        let dest_x = source_x.wrapping_add(offset_x);
                        let dest_y = source_y.wrapping_add(offset_y);
                        if (0..width).contains(&dest_x) && (0..height).contains(&dest_y) {
                            expected_state.write_pixel(
                                &mut expected,
                                &mut expected_overflow,
                                dest_x,
                                dest_y,
                                source.pixel(source_x, source_y)?,
                            )?;
                        }
                    }
                }
                actual_state.copy_list_rectangle(
                    source,
                    &mut actual,
                    &mut actual_overflow,
                    rect,
                    [offset_x, offset_y],
                )?;

                assert_eq!(actual.pixels(), expected.pixels(), "{rect:?}");
                assert_eq!(actual_state.dirty_tiles(), expected_state.dirty_tiles(), "{rect:?}");
                assert_eq!(
                    actual_overflow.as_ref().map(|atlas| &atlas.pixels),
                    expected_overflow.as_ref().map(|atlas| &atlas.pixels),
                    "{rect:?}",
                );
            }
        }
        Ok(())
    }

    #[test]
    fn configured_atlas_extent_is_independent_of_the_screen() {
        let xml = ConfigXml::parse_runtime(
            br#"<?xml version="1.0" encoding="UTF-8"?><document><TEXTURE><size><x>256</x><y>256</y></size><vt><x>10</x><y>14</y></vt></TEXTURE></document>"#,
        )
        .unwrap();
        let (tile, grid) = texture_geometry(Some(&xml), [1024, 576]).unwrap();
        assert_eq!(texture_extent(tile, grid).unwrap(), [2560, 3584]);
        let (tile, grid) = texture_geometry(None, [1024, 576]).unwrap();
        assert_eq!(texture_extent(tile, grid).unwrap(), [1024, 768]);
        assert_eq!(texture_extent([256, 256], [100, 100]).unwrap(), [25_600, 25_600]);
        assert_eq!(texture_extent([8192, 8192], [1, 1]).unwrap(), [8192, 8192]);
        assert!(texture_extent([32768, 1], [65536, 1]).is_err());
        assert!(texture_extent([u32::MAX, 256], [2, 2]).is_err());
    }

    #[test]
    fn large_virtual_canvas_supports_automatic_list_submission_and_slot_reuse() -> Result<()> {
        let root = crate::tests::TempDir::new();
        std::fs::write(root.0.join("startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
            <document><TEXTURE><size><x>256</x><y>256</y></size><vt><x>24</x><y>24</y></vt>
            <area00><sx>23</sx><sy>23</sy><dx>1</dx><dy>1</dy></area00></TEXTURE></document>"#)?;
        let mut player = crate::HeadlessPlayer::open_with_save_root(&root.0, root.0.join("profile"))?;
        player.with_host(|host| {
            let parent = host.execution.current_task_id;
            let id = host.create_task_object(15, parent, b"imglist", b"")?;
            host.list_contract_native(256, &[id, 5888, 4864].map(u32::to_le_bytes).concat())?;
            host.list_contract_native(260, &[id, 0, 0].map(u32::to_le_bytes).concat())?;
            host.list_contract_native(262, &[id, 1].map(u32::to_le_bytes).concat())?;
            assert!(host.update_ordinary_children(parent, 1, 1, 16_384)?);
            assert!(host.data_services.canvas_native.initialized);
            assert!(!host.data_services.tasks.fes.platform.lists[&id].force);
            assert!(host.data_services.planes.vram_overflow.is_none());

            // Clear and recreate a far-offscreen slot on the same virtual canvas.
            let at = 23 * 256u32;
            let args = [at, at, 256, 256].map(u32::to_le_bytes).concat();
            let mut vm = Vm::new();
            host.canvas_native(541, &args, &mut vm)?;
            assert_eq!(host.data_services.canvas_native.tile_bit_depth(575), None);
            host.canvas_native(542, &[], &mut vm)?;
            assert_eq!(host.data_services.canvas_native.tile_bit_depth(575), Some(16));

            let pixel = RgbaFrame::from_rgba8(1, 1, vec![255, 0, 0, 255])?;
            host.copy_image_to_graphics_canvas(&pixel, [at as i32; 2], [0, 0, 1, 1])?;
            let state = &host.data_services.canvas_native;
            let overflow = host.data_services.planes.vram_overflow.as_ref().unwrap();
            assert_eq!(overflow.pixels.len(), 1);
            let snapshot = state.graph_snapshot(Some(overflow))?;
            let (_, restored) = CanvasNativeState::prepare_graph_restore(&snapshot, state.size, state.memory)?;
            assert_eq!(restored.unwrap().pixel(at, at), Some(Color::rgb(255, 0, 0)));
            Ok(())
        })
    }

    #[test]
    fn offscreen_budget_can_reuse_cleared_pixel_storage() -> Result<()> {
        let tile = [4096, 4096];
        let grid = [3, 1];
        texture_extent(tile, grid)?;
        let mut atlas = VramOverflow::new(tile, grid);
        let color = Color::rgb(0, 255, 0);
        let memory = ImageListMemory::default();
        assert_eq!(atlas.max_resident_tiles(memory), 2);
        assert_eq!(atlas.max_resident_tiles(ImageListMemory::new(2 << 30)), 4);
        atlas.set(0, 0, 0, color, memory)?;
        atlas.set(1, 4096, 0, color, memory)?;
        assert!(atlas.set(2, 8192, 0, color, memory).is_err());
        assert_eq!(atlas.pixel(8192, 0), Some(Color::TRANSPARENT));
        atlas.set(0, 0, 0, Color::TRANSPARENT, memory)?;
        atlas.set(2, 8192, 0, color, memory)?;
        assert!(!atlas.pixels.contains_key(&0));
        assert_eq!(atlas.pixel(4096, 0), Some(color));
        assert_eq!(atlas.pixel(8192, 0), Some(color));
        Ok(())
    }

    #[test]
    fn offscreen_fallback_holds_all_576_tiles_with_pixels() -> Result<()> {
        let tile = [256, 256];
        let grid = [24, 24];
        let memory = ImageListMemory::default();
        let mut atlas = VramOverflow::new(tile, grid);
        let color = Color::rgb(91, 127, 231);
        for index in 0..576 {
            atlas.tile_pixels_mut(index, memory)?.as_chunks_mut::<4>().0.fill([color.r, color.g, color.b, color.a]);
        }
        assert_eq!(atlas.pixels.len(), 576);
        assert!(atlas.pixels.values().all(|bytes| bytes.as_chunks::<4>().0
            .iter().all(|pixel| *pixel == [color.r, color.g, color.b, color.a])));
        assert_eq!(atlas.pixel(6143, 6143), Some(color));
        Ok(())
    }

    #[test]
    fn fes_planes_sample_list_pixels_to_the_right_and_below_the_viewport() -> Result<()> {
        let logical = [8, 4];
        let tile = [4, 4];
        let grid = [4, 2];
        let [width, height] = texture_extent(tile, grid)?;
        let mut viewport_storage = Canvas::new(logical[0], logical[1])?;
        let mut overflow = None;
        let mut state = CanvasNativeState {
            initialized: true,
            enabled: true,
            active: true,
            size: logical,
            tile,
            grid,
            tiles: vec![Some(Tile { depth: 32, dirty: false }); 8],
            ..CanvasNativeState::default()
        };
        let red = Color::rgb(255, 0, 0);
        let green = Color::rgb(0, 255, 0);
        let mut list = Canvas::new(width, height)?;
        list.fill_rect(Rect::new(8, 0, 4, 4), red)?;
        list.fill_rect(Rect::new(0, 4, 4, 4), green)?;
        let list = RgbaFrame::from_rgba8(width, height, list.pixels().to_vec())?;
        let region = Rect::new(0, 0, width, height);
        state.copy_list_rectangle(&list, &mut viewport_storage, &mut overflow, region, [0; 2])?;
        let frame = |canvas: &Canvas| {
            RgbaFrame::from_rgba8(canvas.width(), canvas.height(), canvas.pixels().to_vec())
        };
        let legacy_frame = frame(&viewport_storage)?;
        let legacy = state.graph_snapshot(None)?;
        assert!(CanvasNativeState::prepare_graph_restore(&legacy, logical, state.memory)?.1.is_none());
        let saved = state.graph_snapshot(overflow.as_ref())?;
        let (_, restored) = CanvasNativeState::prepare_graph_restore(&saved, logical, state.memory)?;
        let mut node = SceneNode {
            id: 1,
            kind: 2,
            parent: 0,
            name: String::new(),
            size: [0.; 2],
            position: [0.; 3],
            scale: [1.; 3],
            color: u32::MAX,
            overlay_color: 0,
            visible: true,
            initialized: true,
            fes_block_name: Vec::new(),
            fes_object_prefix: Vec::new(),
            fes_bank: 0,
            fes_parameters: SceneNode::empty_fes_parameters(),
        };
        let mut planes = PlaneServices::default();
        let mut words = [0; 36];
        words[9..25].copy_from_slice(&crate::movie_plane::IDENTITY.map(f32::to_bits));
        words[25..28].fill(1f32.to_bits());
        words[28] = u32::MAX;
        words[35] = 1;
        let mut output = Canvas::new(logical[0], logical[1])?;
        let mut restored = restored;
        for (source, expected) in [([8, 0], red), ([0, 4], green)] {
            planes.sync_fes_plane(&mut node, true, [4, 4], source, &words, 5000, true, None);
            output.clear(Color::TRANSPARENT);
            draw_plane(&mut output, &node, &planes, Some(&legacy_frame))?;
            assert_eq!(output.pixel(1, 1)?, Color::TRANSPARENT);
            planes.vram_overflow = restored.take();
            draw_plane(&mut output, &node, &planes, Some(&legacy_frame))?;
            restored = planes.vram_overflow.take();
            assert_eq!(output.pixel(1, 1)?, expected);
        }
        let atlas = restored.as_mut().unwrap();
        atlas.set(2, 9, 2, Color::rgba(80, 120, 160, 123), state.memory)?;
        let mixed_source = [6, 2];
        let clip = Rect::new(1, 0, 6, 4);
        let seed = Color::rgba(20, 40, 60, 145);
        let mut expected = Canvas::new(logical[0], logical[1])?;
        expected.clear(seed);
        for y in 0..logical[1] {
            for x in 1..7 {
                let [sample_x, sample_y] = [mixed_source[0] as u32 + x, mixed_source[1] as u32 + y];
                let pixel = if sample_x < logical[0] && sample_y < logical[1] {
                    Some(viewport_storage.pixel(sample_x as i32, sample_y as i32)?)
                } else {
                    atlas.pixel(sample_x, sample_y)
                };
                if let Some(pixel) = pixel {
                    expected.blend_pixel_with_mode(x as i32, y as i32, pixel, cs2_renderer::BlendMode::SourceOver)?;
                }
            }
        }
        planes.sync_fes_plane(&mut node, true, logical, mixed_source, &words, 5000, true, Some(clip));
        planes.vram_overflow = restored.take();
        output.clear(seed);
        draw_plane(&mut output, &node, &planes, Some(&legacy_frame))?;
        assert_eq!(output.pixels(), expected.pixels());
        restored = planes.vram_overflow.take();
        assert_eq!(output.dimensions(), (8, 4));
        state.clear_rectangle(&mut viewport_storage, &mut restored, [8, 0, 4, 4])?;
        assert_eq!(restored.as_ref().unwrap().pixel(8, 0), Some(Color::TRANSPARENT));
        assert!(!restored.as_ref().unwrap().pixels.contains_key(&2));
        assert_eq!(restored.as_ref().unwrap().pixel(0, 4), Some(green));
        Ok(())
    }
}
