//! Image-list history and ordered dirty tiles. Tile rectangles deliberately
//! use the horizontal extent for their height, retaining overlapping rows.
use super::{Layer, LoggingHost};
use super::readback::{RenderRevision, VersionedFrame};
use crate::fes_task_platform::ImageList;
use anyhow::{Context, Result, bail};
use cs2_renderer::{Canvas, FrameMetadata, ImageDrawOptions, Point, Rect, RgbaFrame};
use std::collections::BTreeMap;

type Key = (u32, String);

use cs2_runtime::graph_serde::{Deserialize, Serialize};
use super::snapshots::{Options, Rectangle, options, rect, unoptions, unrect};

#[derive(Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
pub(super) struct SurfaceSnapshot {
    pub(super) size: [u32; 2],
    tiles: Vec<(Rectangle, Option<Rectangle>)>,
    history: BTreeMap<Key, HistorySnapshot>,
    intermediate: BTreeMap<Key, Option<Rectangle>>,
}

#[derive(Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
struct HistorySnapshot {
    bounds: Option<Rectangle>, frame: cs2_runtime::object_graph::ImageFrameSnapshot,
    options: Options, priority: i32,
}

struct Tile {
    bounds: Rect,
    dirty: Option<Rect>,
}
struct History {
    bounds: Option<Rect>,
    frame: RgbaFrame,
    options: ImageDrawOptions,
    priority: i32,
    affine: Option<super::AffinePlacement>,
}

pub(super) struct ListSurface {
    size: [u32; 2],
    tiles: Vec<Tile>,
    history: BTreeMap<Key, History>,
    intermediate: BTreeMap<Key, Option<Rect>>,
    readback: Option<VersionedFrame>,
}

impl ListSurface {
    pub(super) fn snapshot(&self) -> SurfaceSnapshot {
        SurfaceSnapshot {
            size: self.size,
            tiles: self.tiles.iter().map(|t| (rect(t.bounds), t.dirty.map(rect))).collect(),
            history: self.history.iter().map(|(key, h)| (key.clone(), HistorySnapshot {
                bounds: h.bounds.map(rect), frame: crate::image_manager::capture_frame(&h.frame),
                options: options(&h.options, h.affine), priority: h.priority,
            })).collect(),
            intermediate: self.intermediate.iter().map(|(key, area)| (key.clone(), area.map(rect))).collect(),
        }
    }

    pub(super) fn from_snapshot(s: &SurfaceSnapshot, memory: crate::fes_task_platform::ImageListMemory) -> Result<Self> {
        if s.tiles.len() > 1_000_000 || s.history.len() > 1_000_000
            || s.intermediate.len() > 1_000_000 {
            bail!("saved image-list tile/history count exceeds limit");
        }
        let tiles = s.tiles.iter().map(|(bounds, dirty)| {
            let bounds = unrect(bounds);
            if bounds.x < 0 || bounds.y < 0
                || bounds.x as u64 + u64::from(bounds.width) > u64::from(s.size[0])
                || bounds.y as u64 + u64::from(bounds.height) > u64::from(s.size[1]) {
                bail!("saved image-list tile lies outside its surface");
            }
            let dirty = dirty.as_ref().map(unrect);
            if dirty.is_some_and(|d| intersection(bounds, d) != Some(d)) {
                bail!("saved image-list dirty area lies outside its tile");
            }
            Ok(Tile { bounds, dirty })
        }).collect::<Result<_>>()?;
        let history = s.history.iter().map(|(key, h)| Ok((key.clone(), History {
            bounds: h.bounds.as_ref().map(unrect),
            frame: crate::image_manager::restore_list_frame(&h.frame, memory)?,
            options: unoptions(&h.options)?, priority: h.priority, affine: h.options.affine,
        }))).collect::<Result<_>>()?;
        Ok(Self { size: s.size, tiles, history, intermediate: s.intermediate.iter()
            .map(|(key, area)| (key.clone(), area.as_ref().map(unrect))).collect(), readback: None })
    }

    fn new(size: [u32; 2], tile: [u32; 2]) -> Result<Self> {
        if tile.contains(&0) || size.iter().any(|&axis| axis > i32::MAX as u32) {
            bail!("list tile dimensions must be positive");
        }
        if size.contains(&0) {
            return Ok(Self { size, tiles: Vec::new(), history: BTreeMap::new(),
                intermediate: BTreeMap::new(), readback: None });
        }
        let columns = size[0].div_ceil(tile[0]);
        let rows = size[1].div_ceil(tile[1]);
        if u64::from(columns) * u64::from(rows) > 1_000_000 {
            bail!("list tile count exceeds one million");
        }
        let mut tiles = Vec::new();
        for row in 0..rows {
            for column in 0..columns {
                let x = column * tile[0];
                let y = row * tile[1];
                let bounds = Rect::new(
                    x as i32,
                    y as i32,
                    tile[0].min(size[0] - x),
                    tile[0].min(size[1] - y),
                );
                tiles.push(Tile {
                    bounds,
                    dirty: Some(bounds),
                });
            }
        }
        Ok(Self {
            size,
            tiles,
            history: BTreeMap::new(),
            intermediate: BTreeMap::new(),
            readback: None,
        })
    }

    pub(super) fn invalidate_all(&mut self) {
        for tile in &mut self.tiles {
            tile.dirty = Some(tile.bounds);
        }
    }

    pub(super) fn resize(&mut self, size: [u32; 2], tile: [u32; 2]) -> Result<()> {
        let replacement = Self::new(size, tile)?;
        self.size = replacement.size;
        self.tiles = replacement.tiles;
        self.readback = None;
        Ok(())
    }

    pub(super) fn clear_clip(&mut self, key: u32) {
        if let Some(history) = self
            .history
            .get_mut(&(u32::MAX, format!("\0list-native:{key:08x}")))
        {
            history.options.clip = None;
        }
    }

    pub(super) fn registration(&mut self, key: u32, bounds: Option<Rect>) {
        let key = (u32::MAX, format!("\0list-native:{key:08x}"));
        let previous = self.intermediate.remove(&key).flatten();
        self.intermediate.insert(key, union(previous, bounds));
    }

    fn dirty(&mut self, rectangle: Option<Rect>) {
        let Some(rectangle) = rectangle else {
            return;
        };
        for tile in &mut self.tiles {
            if let Some(area) = intersection(tile.bounds, rectangle) {
                tile.dirty = Some(union(tile.dirty, Some(area)).unwrap());
            }
        }
    }
}

impl History {
    fn matches_layer(&self, layer: &Layer) -> bool {
        self.priority == layer.priority
            && self.affine == layer.affine
            && options_equal(&self.options, &layer.options)
            && same_render_frame(&self.frame, &layer.frame)
    }
}

fn intersection(a: Rect, b: Rect) -> Option<Rect> {
    let left = i64::from(a.x).max(i64::from(b.x));
    let top = i64::from(a.y).max(i64::from(b.y));
    let right = (i64::from(a.x) + i64::from(a.width)).min(i64::from(b.x) + i64::from(b.width));
    let bottom = (i64::from(a.y) + i64::from(a.height)).min(i64::from(b.y) + i64::from(b.height));
    (right > left && bottom > top).then(|| {
        Rect::new(
            left as i32,
            top as i32,
            (right - left) as u32,
            (bottom - top) as u32,
        )
    })
}

fn union(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (None, b) => b,
        (a, None) => a,
        (Some(a), Some(b)) => {
            let x = a.x.min(b.x);
            let y = a.y.min(b.y);
            let right =
                (i64::from(a.x) + i64::from(a.width)).max(i64::from(b.x) + i64::from(b.width));
            let bottom =
                (i64::from(a.y) + i64::from(a.height)).max(i64::from(b.y) + i64::from(b.height));
            Some(Rect::new(
                x,
                y,
                (right - i64::from(x)) as u32,
                (bottom - i64::from(y)) as u32,
            ))
        }
    }
}

pub(crate) fn options_equal(a: &ImageDrawOptions, b: &ImageDrawOptions) -> bool {
    a.position == b.position
        && a.scale_x.to_bits() == b.scale_x.to_bits()
        && a.scale_y.to_bits() == b.scale_y.to_bits()
        && a.opacity == b.opacity
        && a.visible == b.visible
        && a.clip == b.clip
        && a.mask == b.mask
        && a.pivot.map(f32::to_bits) == b.pivot.map(f32::to_bits)
        && a.rotation_radians.to_bits() == b.rotation_radians.to_bits()
        && a.flip_x == b.flip_x
        && a.flip_y == b.flip_y
        && a.blend_mode == b.blend_mode
        && a.filter == b.filter
}

pub(crate) fn same_render_frame(left: &RgbaFrame, right: &RgbaFrame) -> bool {
    left.width() == right.width()
        && left.height() == right.height()
        && std::ptr::eq(left.pixels(), right.pixels())
        && left.metadata() == right.metadata()
        && left.hg_attributes() == right.hg_attributes()
}

fn bounds(
    host: &LoggingHost<'_>,
    id: u32,
    key: &Key,
    layer: &Layer,
    size: [u32; 2],
) -> Result<Option<Rect>> {
    if layer.frame.is_empty() { return Ok(None); }
    if let Some(placement) = layer.affine {
        return super::affine_bounds([layer.frame.width(), layer.frame.height()], placement,
            size, layer.options.clip);
    }
    if key.0 == u32::MAX
        && let Some(number) = key
            .1
            .strip_prefix("\0list-native:")
            .and_then(|text| u32::from_str_radix(text, 16).ok())
        && let Some(entry) = host.data_services.list_native.entries.get(&(id, number))
    {
        return super::entry_bounds(super::source_geometry(host, &entry, &layer.frame)?,
            &entry, entry.base, size, layer.options.clip);
    }
    let area = if layer.options.rotation_radians != 0.
        || layer.options.scale_x != 1.
        || layer.options.scale_y != 1.
    {
        Rect::new(0, 0, size[0], size[1])
    } else {
        Rect::new(
            layer.options.position.x,
            layer.options.position.y,
            layer.frame.width(),
            layer.frame.height(),
        )
    };
    let Some(area) = intersection(area, Rect::new(0, 0, size[0], size[1])) else {
        return Ok(None);
    };
    Ok(match layer.options.clip {
        Some(clip) => intersection(area, clip),
        None => Some(area),
    })
}

pub(crate) fn fes_projection_current(host: &LoggingHost<'_>, id: u32) -> bool {
    let native = &host.data_services.list_native;
    let list = &host.data_services.tasks.fes.platform.lists[&id];
    let Some(surface) = native.surfaces.get(&id) else { return false; };
    if surface.size != list.size
        || list.size.contains(&0)
        || (list.submit && (list.force || host.scene.canvas.is_none()))
        || native.animation_updates.contains_key(&id)
        || native.entries.0.range((id, 0)..=(id, u32::MAX)).next().is_some()
        || native.invalidated.range((id, 0)..=(id, u32::MAX)).next().is_some()
        || !surface.intermediate.is_empty()
        || surface.tiles.iter().any(|tile| tile.dirty.is_some())
        || list.layers.len() != surface.history.len()
    {
        return false;
    }
    // A list can contain projections from several owners. Confirm the entire
    // retained history before skipping preparation and the dirty-tile pass.
    list.layers.iter().zip(&surface.history).all(|((key, layer), (old_key, old))| {
        key == old_key && key.0 != u32::MAX && old.matches_layer(layer)
    }) && host.scene.image_handles.get(&list.output).is_some_and(|frame| {
        is_canonical_output(frame, surface.size) && is_unaliased_output(host, list.output)
    })
}

fn is_canonical_output(frame: &RgbaFrame, size: [u32; 2]) -> bool {
    [frame.width(), frame.height()] == size && frame.metadata() == FrameMetadata::raster(size)
        && frame.hg_attributes() == &Default::default()
}

fn is_unaliased_output(host: &LoggingHost<'_>, handle: u32) -> bool {
    host.data_services.image_wrapper_pixels.get(&handle).is_none_or(|pixel| {
        !host.data_services.image_wrapper_pixels.iter().any(|(&wrapper, candidate)| {
            wrapper != handle && candidate == pixel && host.scene.image_handles.contains_key(&wrapper)
        })
    })
}

pub(crate) fn compose(
    host: &mut LoggingHost<'_>,
    id: u32,
    force: bool,
    clip: Option<Rect>,
) -> Result<()> {
    let _timing = crate::measure_script_detail(crate::HostPhase::ScriptList);
    super::prepare_layers(host, id)?;
    let list = host
        .data_services
        .tasks
        .fes
        .platform
        .lists
        .get(&id)
        .context("image-list target is not initialized")?;
    let size = list.size;
    let mut surface = match host.data_services.list_native.surfaces.remove(&id) {
        Some(surface) if surface.size == size => surface,
        _ => {
            host.ensure_canvas_state()?;
            let tile = host
                .data_services
                .canvas_native
                .tile_size()
                .unwrap_or(size.map(|value| value.max(1)));
            ListSurface::new(size, tile)?
        }
    };
    let result = compose_inner(host, id, force, clip, &mut surface);
    host.data_services.list_native.surfaces.insert(id, surface);
    result
}

fn compose_inner(
    host: &mut LoggingHost<'_>,
    id: u32,
    force: bool,
    clip: Option<Rect>,
    surface: &mut ListSurface,
) -> Result<()> {
    let list = &host.data_services.tasks.fes.platform.lists[&id];
    for (key, layer) in &list.layers {
        let native = key.0 == u32::MAX;
        let number = key
            .1
            .strip_prefix("\0list-native:")
            .and_then(|text| u32::from_str_radix(text, 16).ok());
        let explicit = number.is_some_and(|key| {
            host.data_services
                .list_native
                .invalidated
                .contains(&(id, key))
        });
        let old = surface.history.get(key);
        let changed = explicit
            || old.is_none_or(|old| !native && !old.matches_layer(layer));
        if !changed && !native { continue; }
        let current = bounds(host, id, key, layer, surface.size)?;
        let old = surface.history.remove(key);
        let history = if changed {
            let previous = old.as_ref().and_then(|old| old.bounds);
            if old.as_ref().is_some_and(|old| old.options.visible) {
                surface.dirty(previous);
            }
            let intermediate = surface.intermediate.remove(key).flatten();
            let accumulated = union(union(previous, intermediate), current);
            let accumulated = match layer.options.clip {
                Some(clip) => accumulated.and_then(|area| intersection(area, clip)),
                None => accumulated,
            };
            if layer.options.visible {
                surface.dirty(accumulated);
            }
            accumulated
        } else {
            old.as_ref().and_then(|old| old.bounds)
        };
        surface.history.insert(
            key.clone(),
            History {
                bounds: history,
                frame: layer.frame.clone(),
                options: layer.options.clone(),
                priority: layer.priority,
                affine: layer.affine,
            },
        );
    }
    let removed: Vec<_> = surface
        .history
        .keys()
        .filter(|key| !list.layers.contains_key(*key))
        .cloned()
        .collect();
    for key in removed {
        let intermediate = surface.intermediate.remove(&key).flatten();
        if let Some(old) = surface.history.remove(&key)
            && old.options.visible
        {
            surface.dirty(union(old.bounds, intermediate));
        }
    }
    if force {
        surface.invalidate_all();
    }
    let dirty: Vec<_> = surface.tiles.iter().filter_map(|tile| tile.dirty).collect();
    let areas: Vec<_> = match clip {
        Some(clip) => dirty
            .iter()
            .filter_map(|area| intersection(*area, clip))
            .collect(),
        None => dirty.clone(),
    };
    let old = host
        .scene.image_handles
        .get(&list.output)
        .context("list output wrapper disappeared")?;
    if surface.size.contains(&0) {
        // No Canvas allocation or sampling is needed, but keep the bound
        // output identity, entry histories, owners and animation cursors.
        if [old.width(), old.height()] != surface.size || !old.is_empty() {
            bail!("empty list output dimensions differ from its surface");
        }
        let submit = list.submit || force;
        if clip.is_none() {
            host.data_services.list_native.invalidated.retain(|(list, _)| *list != id);
        }
        if submit {
            host.data_services.tasks.fes.platform.lists.get_mut(&id).unwrap().force = false;
        }
        return Ok(());
    }
    let _raster_timing = crate::measure_script_detail(crate::HostPhase::ScriptListRaster);
    let (handle, offset, submit, forced) = (
        list.output,
        list.offset,
        list.submit || force,
        list.force || force,
    );
    let same_size = [old.width(), old.height()] == surface.size;
    let canonical = is_canonical_output(old, surface.size);
    let unaliased = is_unaliased_output(host, handle);
    if dirty.is_empty()
        && !(submit && forced)
        && (!submit || host.scene.canvas.is_some())
        && canonical && unaliased
    {
        if clip.is_none() {
            host.data_services.list_native.invalidated.retain(|(list, _)| *list != id);
        }
        return Ok(());
    }
    let previous_readback = surface.readback.as_ref().and_then(|snapshot| snapshot.revision(old));
    #[cfg(not(all(feature = "gpu-raster", any(windows, target_os = "android"))))]
    let _ = previous_readback;
    let list_detail = crate::perf_detail::ListRaster::begin(id, surface.size, areas.len());
    if areas.is_empty() && canonical {
        // A forced submit may need existing pixels even when there is nothing to draw.
        if !unaliased {
            host.replace_image_wrapper_pixels(handle, old.clone())?;
        }
        list_detail.end_stage(0);
        list_detail.end_stage(1);
        list_detail.end_stage(2);
    } else {
        surface.readback = None;
        // Keep the authoritative list allocation in place for partial redraws
        // when no other wrapper or retained projection can observe it.
        let dirty_pixels: u64 = areas.iter().map(|r| u64::from(r.width) * u64::from(r.height)).sum();
        let pixels = u64::from(surface.size[0]) * u64::from(surface.size[1]);
        let cleared = covers_surface(&areas, surface.size);
        let clear_only = cleared && list.layers.is_empty();
        let mut rendered_revision = None;
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let local_previous = {
            let exact_submit = !submit || host.scene.canvas.as_deref().is_some_and(|target| {
                let tile = host.data_services.canvas_native.tile_size();
                local_submit_is_32_bit(
                    [target.width(), target.height()], tile, offset, &areas,
                    |index| host.data_services.canvas_native.tile_bit_depth(index),
                )
            });
            previous_readback.filter(|_| {
                !cleared && !forced && clip.is_none() && canonical && unaliased && exact_submit
                    && host.data_services.planes.vram_overflow.is_none()
            })
        };
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let local_completed = if let Some(previous) = local_previous {
            list_detail.end_stage(0);
            let rendered = draw_list_layers_local(host, id, list, &areas, old, previous);
            list_detail.end_stage(1);
            rendered?
        } else {
            None
        };
        #[cfg(not(all(feature = "gpu-raster", any(windows, target_os = "android"))))]
        let local_completed: Option<(RgbaFrame, RenderRevision)> = None;
        if local_completed.is_none() {
            let reused = if canonical && unaliased && (clear_only || (!cleared && dirty_pixels <= pixels / 4)) {
                match host.scene.image_handles.remove(&handle).context("image-list output disappeared")?.try_into_canvas() {
                    Ok(canvas) => Some(canvas),
                    Err(frame) => {
                        host.scene.image_handles.insert(handle, frame);
                        None
                    }
                }
            } else {
                None
            };
            let reused_storage = reused.is_some();
            let mut canvas = match reused {
                Some(mut canvas) => {
                    if clear_only {
                        canvas.try_pixels_mut()?.fill(0);
                    }
                    canvas
                }
                None if cleared => Canvas::new(surface.size[0], surface.size[1])?,
                None => {
                    let old = &host.scene.image_handles[&handle];
                    if same_size {
                        let source = old.pixels();
                        let mut pixels = Vec::new();
                        pixels.try_reserve_exact(source.len()).context("allocate image-list redraw buffer")?;
                        pixels.extend_from_slice(source);
                        Canvas::from_rgba8(surface.size[0], surface.size[1], pixels)?
                    } else {
                        let mut canvas = Canvas::new(surface.size[0], surface.size[1])?;
                        canvas.copy_frame(old, &ImageDrawOptions::new(Point::new(0, 0)))?;
                        canvas
                    }
                }
            };
            let previous = (reused_storage && !clear_only).then(|| save_dirty_pixels(&canvas, &areas)).transpose()?;
            if !cleared {
                for area in &areas {
                    for range in pixel_rows(canvas.width(), *area) {
                        canvas.try_pixels_mut()?[range].fill(0);
                    }
                }
            }
            list_detail.end_stage(0);
            // A fully covered empty list has no draw that could fail after
            // clearing the reclaimed buffer, so it needs no rollback copy.
            let rendered = if clear_only { Ok(false) } else {
                draw_list_layers(host, id, list, &areas, &mut canvas, cleared, &mut rendered_revision)
            };
            list_detail.end_stage(1);
            if reused_storage {
                if rendered.is_err() && let Some(previous) = previous {
                    restore_dirty_pixels(&mut canvas, &areas, &previous)?;
                }
                // List GPU groups explicitly request CpuPixels and complete their
                // readback before committing to this canvas. Reclaimed list data
                // therefore keeps the CPU-only ownership/rollback contract here.
                let frame = canvas.try_into_frame()?;
                let snapshot = if matches!(&rendered, Ok(true)) {
                    rendered_revision.map(|revision| VersionedFrame::new(&frame, revision))
                } else {
                    None
                };
                #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                if matches!(rendered, Ok(true)) { crate::gpu_raster::retain_rasterized_frame(&frame); }
                host.scene.image_handles.insert(handle, frame);
                surface.readback = snapshot;
                rendered?;
            } else {
                let gpu = rendered?;
                let frame = canvas.try_into_frame()?;
                let snapshot = if gpu {
                    rendered_revision.map(|revision| VersionedFrame::new(&frame, revision))
                } else {
                    None
                };
                #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                if gpu { crate::gpu_raster::retain_rasterized_frame(&frame); }
                #[cfg(not(all(feature = "gpu-raster", any(windows, target_os = "android"))))]
                let _ = gpu;
                host.replace_image_wrapper_pixels(handle, frame)?;
                surface.readback = snapshot;
            }
            list_detail.end_stage(2);
        }
        if let Some((frame, revision)) = local_completed {
            let snapshot = VersionedFrame::new(&frame, revision);
            host.replace_image_wrapper_pixels(handle, frame)?;
            surface.readback = Some(snapshot);
            list_detail.end_stage(2);
        }
    }
    if submit {
        let output = &host.scene.image_handles[&handle];
        let canvas = host
            .scene.canvas
            .as_mut()
            .context("list submission needs an actual canvas")?;
        let overflow = &mut host.data_services.planes.vram_overflow;
        if forced {
            host.data_services.canvas_native.copy_list_rectangle(
                output,
                canvas,
                overflow,
                Rect::new(0, 0, output.width(), output.height()),
                offset,
            )?;
        } else {
            for area in &dirty {
                host.data_services
                    .canvas_native
                    .copy_list_rectangle(output, canvas, overflow, *area, offset)?;
            }
        }
    }
    list_detail.end_stage(3);
    if clip.is_none() {
        for tile in &mut surface.tiles {
            tile.dirty = None;
        }
        host.data_services
            .list_native
            .invalidated
            .retain(|(list, _)| *list != id);
    }
    if submit && (!surface.tiles.is_empty() || forced) {
        host.data_services
            .tasks
            .fes
            .platform
            .lists
            .get_mut(&id)
            .unwrap()
            .force = false;
    }
    Ok(())
}

fn local_submit_is_32_bit(
    target: [u32; 2], tile: Option<[u32; 2]>, offset: [i32; 2], areas: &[Rect],
    mut tile_depth: impl FnMut(usize) -> Option<u32>,
) -> bool {
    for area in areas {
        if area.width == 0 || area.height == 0 { return false; }
        let left = i64::from(area.x) + i64::from(offset[0]);
        let top = i64::from(area.y) + i64::from(offset[1]);
        let right = left + i64::from(area.width);
        let bottom = top + i64::from(area.height);
        if left < 0 || top < 0 || right > i64::from(target[0]) || bottom > i64::from(target[1]) {
            return false;
        }
        let Some(tile) = tile else { continue };
        if tile.contains(&0) { return false; }
        let grid = [target[0].div_ceil(tile[0]), target[1].div_ceil(tile[1])];
        for row in top as u32 / tile[1]..=(bottom - 1) as u32 / tile[1] {
            for column in left as u32 / tile[0]..=(right - 1) as u32 / tile[0] {
                if row >= grid[1] || column >= grid[0] { return false; }
                let flat = u64::from(row) * u64::from(grid[0]) + u64::from(column);
                let Some(index) = usize::try_from(flat).ok() else { return false };
                if tile_depth(index) != Some(32) { return false; }
            }
        }
    }
    true
}

/// Consecutive tile rows may overlap vertically. The current clips must
/// still cover every output pixel before the old image can be discarded.
fn covers_surface(areas: &[Rect], size: [u32; 2]) -> bool {
    let (mut x, mut covered_y, mut row_top, mut row_height) = (0, 0, 0, 0);
    for area in areas {
        if x == 0 {
            if area.y < 0 || area.y as u32 > covered_y {
                return false;
            }
            row_top = area.y;
            row_height = area.height;
        }
        if area.x != x as i32 || area.y != row_top || area.height != row_height {
            return false;
        }
        x += area.width;
        if x == size[0] {
            x = 0;
            covered_y = covered_y.max(row_top as u32 + row_height);
        }
    }
    x == 0 && covered_y == size[1]
}

fn pixel_rows(width: u32, rect: Rect) -> impl Iterator<Item = std::ops::Range<usize>> {
    let stride = width as usize * 4;
    let offset = rect.x as usize * 4;
    let bytes = rect.width as usize * 4;
    (rect.y as usize..rect.y as usize + rect.height as usize).map(move |y| {
        let start = y * stride + offset;
        start..start + bytes
    })
}

fn save_dirty_pixels(canvas: &Canvas, areas: &[Rect]) -> Result<Vec<u8>> {
    let mut saved = Vec::new();
    let pixels = canvas.try_pixels()?;
    for range in areas.iter().flat_map(|area| pixel_rows(canvas.width(), *area)) {
        saved.extend_from_slice(&pixels[range]);
    }
    Ok(saved)
}

fn restore_dirty_pixels(canvas: &mut Canvas, areas: &[Rect], mut saved: &[u8]) -> Result<()> {
    let width = canvas.width();
    let pixels = canvas.try_pixels_mut()?;
    for range in areas.iter().flat_map(|area| pixel_rows(width, *area)) {
        let (row, rest) = saved.split_at(range.len());
        pixels[range].copy_from_slice(row);
        saved = rest;
    }
    Ok(())
}

type OrderedLayers<'a> = Vec<(&'a Key, &'a Layer, Vec<Rect>)>;

fn ordered_layers<'a>(list: &'a ImageList, areas: &[Rect]) -> OrderedLayers<'a> {
    let mut layers: Vec<_> = list.layers.iter().collect();
    layers.sort_by(|(ak, a), (bk, b)| {
        a.priority.cmp(&b.priority).then_with(|| super::compare_keys(ak, bk))
    });
    layers.into_iter().map(|(key, layer)| {
        let clips: Vec<_> = areas.iter().filter_map(|area| {
            match layer.options.clip {
                Some(clip) => intersection(*area, clip),
                None => Some(*area),
            }
        }).collect();
        (key, layer, clips)
    }).collect()
}

fn draw_list_layers(
    host: &LoggingHost<'_>, id: u32, list: &ImageList, areas: &[Rect], canvas: &mut Canvas,
    cleared: bool, completed_revision: &mut Option<RenderRevision>,
) -> Result<bool> {
    let layers = ordered_layers(list, areas);
    *completed_revision = None;
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    if crate::gpu_raster::available() {
        let mut jobs = Vec::new();
        let mut start = 0;
        let mut last_revision = None;
        for (index, (key, layer, clips)) in layers.iter().enumerate() {
            let previous_jobs = jobs.len();
            if !super::append_layer_jobs(host, id, key, layer, clips, &mut jobs) {
                jobs.truncate(previous_jobs);
                let (gpu, revision) = draw_list_group(
                    canvas, &jobs, cleared && start == 0, if start == 0 { areas } else { &[] },
                );
                if gpu {
                    last_revision = revision;
                } else {
                    draw_list_layers_fallback(host, id, &layers[start..index], canvas)?;
                }
                draw_list_layers_fallback(host, id, &layers[index..=index], canvas)?;
                jobs.clear();
                start = index + 1;
            }
        }
        let (gpu, revision) = draw_list_group(
            canvas, &jobs, cleared && start == 0, if start == 0 { areas } else { &[] },
        );
        if gpu {
            last_revision = revision;
        } else {
            draw_list_layers_fallback(host, id, &layers[start..], canvas)?;
        }
        if gpu && start == 0 { *completed_revision = last_revision; }
        return Ok(gpu && start == 0);
    }
    let _ = cleared;
    draw_list_layers_fallback(host, id, &layers, canvas)?;
    Ok(false)
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
fn draw_list_group(
    canvas: &mut Canvas, jobs: &[crate::gpu_raster::RasterJob<'_>], cleared: bool, clean_areas: &[Rect],
) -> (bool, Option<RenderRevision>) {
    // A list of bare copies already has a contiguous CPU read/write path.
    // Keep copies in a GPU batch only when it also does actual pixel blending.
    if jobs.iter().any(|job| !matches!(job.operation, crate::gpu_raster::Draw::Copy { .. })) {
        crate::gpu_raster::draw_list_group(canvas, jobs, cleared, clean_areas)
    } else {
        (false, None)
    }
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
fn draw_list_layers_local(
    host: &LoggingHost<'_>, id: u32, list: &ImageList, areas: &[Rect], old: &RgbaFrame,
    previous: RenderRevision,
) -> Result<Option<(RgbaFrame, RenderRevision)>> {
    let layers = ordered_layers(list, areas);
    let mut jobs = Vec::new();
    for (key, layer, clips) in &layers {
        if !super::append_layer_jobs(host, id, key, layer, clips, &mut jobs) {
            return Ok(None);
        }
    }
    if jobs.is_empty() || jobs.iter().all(|job| matches!(job.operation, crate::gpu_raster::Draw::Copy { .. })) {
        return Ok(None);
    }
    if !crate::gpu_raster::can_draw_list_group_local([old.width(), old.height()], areas, &jobs, previous) {
        return Ok(None);
    }
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(old.pixels().len()).context("allocate local image-list snapshot")?;
    pixels.extend_from_slice(old.pixels());
    let mut canvas = Canvas::from_rgba8(old.width(), old.height(), pixels)?;
    let Some(revision) = crate::gpu_raster::draw_list_group_local(&mut canvas, areas, &jobs, previous)? else {
        return Ok(None);
    };
    Ok(Some((canvas.try_into_frame()?, revision)))
}

fn draw_list_layers_fallback(
    host: &LoggingHost<'_>, id: u32, layers: &[(&Key, &Layer, Vec<Rect>)], canvas: &mut Canvas,
) -> Result<()> {
    for (key, layer, clips) in layers {
        let mut options = layer.options.clone();
        let mut opaque = None;
        for clip in clips {
            options.clip = Some(*clip);
            super::draw_layer(host, id, canvas, key, &layer.frame, &options, layer.affine, &mut opaque)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_submit_rejects_16_bit_missing_and_sparse_overflow_tiles() {
        let depths = [Some(32), Some(16), None, Some(32)];
        let allowed = |area, tile| local_submit_is_32_bit(
            [8, 4], tile, [0; 2], &[area], |index| depths[index],
        );
        assert!(allowed(Rect::new(0, 0, 4, 2), Some([4, 2])));
        assert!(!allowed(Rect::new(4, 0, 4, 2), Some([4, 2])), "16-bit quantization stays on the general path");
        assert!(!allowed(Rect::new(0, 2, 4, 2), Some([4, 2])), "missing storage is not provably local");
        assert!(allowed(Rect::new(4, 2, 4, 2), Some([4, 2])));
        assert!(!allowed(Rect::new(7, 3, 2, 1), Some([4, 2])), "outside pixels may allocate sparse overflow");
        assert!(!allowed(Rect::new(0, 0, 1, 1), Some([0, 2])));
        assert!(allowed(Rect::new(0, 0, 8, 4), None));
        assert!(!local_submit_is_32_bit(
            [8, 4], None, [-1, 0], &[Rect::new(0, 0, 1, 1)], |_| Some(32),
        ));
    }

    #[test]
    fn overlapping_tile_rows_cover_the_list_without_gaps() -> Result<()> {
        let size = [8, 6];
        let surface = ListSurface::new(size, [4, 2])?;
        let areas: Vec<_> = surface.tiles.iter().filter_map(|tile| tile.dirty).collect();
        assert!(covers_surface(&areas, size));

        let clipped: Vec<_> = areas.iter().filter_map(|area| {
            intersection(*area, Rect::new(0, 0, 7, 6))
        }).collect();
        assert!(!covers_surface(&clipped, size));

        let mut gap = areas;
        gap[0].height = 1;
        gap[1].height = 1;
        assert!(!covers_surface(&gap, size));
        Ok(())
    }

    #[test]
    fn list_redraw_preserves_overlap_order_and_pixels_outside_the_clip() -> Result<()> {
        let root = crate::tests::TempDir::new();
        let mut player = crate::HeadlessPlayer::open_with_save_root(&root.0, root.0.join("profile"))?;
        player.with_host(|host| {
            let id = host.create_task_object(15, host.execution.current_task_id, b"tile overlap", b"")?;
            host.initialize_fes_image_list(id, 8, 6)?;
            let list = host.data_services.tasks.fes.platform.lists.get_mut(&id).unwrap();
            let handle = list.output;
            let full = Rect::new(0, 0, 8, 6);
            let seed = || RgbaFrame::from_rgba8(8, 6, [66, 92, 53, 255].repeat(48));
            let red = RgbaFrame::from_rgba8(8, 6, [177, 35, 15, 182].repeat(48))?;
            let blue = RgbaFrame::from_rgba8(8, 6, [3, 69, 121, 144].repeat(48))?;
            let options = ImageDrawOptions::new(Point::new(0, 0));
            for (priority, frame) in [(1, red), (2, blue)] {
                list.layers.insert((id, priority.to_string()), Layer {
                    frame, options: options.clone(), priority, affine: None,
                });
            }

            for clip in [None, Some(Rect::new(0, 0, 7, 6))] {
                host.replace_image_wrapper_pixels(handle, seed()?)?;
                let mut surface = ListSurface::new([8, 6], [4, 2])?;
                let areas: Vec<_> = surface.tiles.iter().filter_map(|tile| {
                    intersection(tile.bounds, clip.unwrap_or(full))
                }).collect();
                let mut expected = Canvas::from_rgba8(8, 6, seed()?.pixels().to_vec())?;
                for area in &areas {
                    for range in pixel_rows(8, *area) {
                        expected.pixels_mut()[range].fill(0);
                    }
                }
                let list = &host.data_services.tasks.fes.platform.lists[&id];
                for (key, layer) in &list.layers {
                    let mut opaque = None;
                    for area in &areas {
                        let mut options = layer.options.clone();
                        options.clip = Some(*area);
                        super::super::draw_layer(host, id, &mut expected,
                            key, &layer.frame, &options, None, &mut opaque)?;
                    }
                }
                compose_inner(host, id, false, clip, &mut surface)?;
                assert_eq!(host.scene.image_handles[&handle].pixels(), expected.pixels());
            }
            Ok(())
        })
    }

    #[test]
    fn fes_projection_gate_observes_shared_layers_dirty_tiles_and_force() -> Result<()> {
        let root = crate::tests::TempDir::new();
        let mut player = crate::HeadlessPlayer::open_with_save_root(&root.0, root.0.join("profile"))?;
        player.with_host(|host| {
            let id = host.create_task_object(15, host.execution.current_task_id, b"FES list", b"")?;
            host.initialize_fes_image_list(id, 4, 4)?;
            let list = host.data_services.tasks.fes.platform.lists.get_mut(&id).unwrap();
            list.submit = false;
            let output = list.output;
            let red = RgbaFrame::from_rgba8(1, 1, vec![255, 0, 0, 255])?;
            let blue = RgbaFrame::from_rgba8(1, 1, vec![0, 0, 255, 255])?;
            let layer = |frame, priority| Layer {
                frame, options: ImageDrawOptions::new(Point::new(1, 1)), priority, affine: None,
            };
            list.layers.insert((id, "first".into()), layer(red, 1));
            assert!(!fes_projection_current(host, id));
            compose(host, id, false, None)?;
            assert!(fes_projection_current(host, id));
            let before = host.scene.image_handles[&output].clone();
            assert_eq!(before.pixel(1, 1)?, cs2_renderer::Color::rgba(255, 0, 0, 255));

            let other_owner = id + 1;
            host.data_services.tasks.fes.platform.lists.get_mut(&id).unwrap()
                .layers.insert((other_owner, "second".into()), layer(blue, 2));
            assert!(!fes_projection_current(host, id));
            compose(host, id, false, None)?;
            assert!(fes_projection_current(host, id));
            assert_eq!(host.scene.image_handles[&output].pixel(1, 1)?,
                cs2_renderer::Color::rgba(0, 0, 255, 255));
            assert_eq!(before.pixel(1, 1)?, cs2_renderer::Color::rgba(255, 0, 0, 255));

            host.data_services.list_native.surfaces.get_mut(&id).unwrap().invalidate_all();
            assert!(!fes_projection_current(host, id));
            compose(host, id, false, None)?;
            assert!(fes_projection_current(host, id));
            let list = host.data_services.tasks.fes.platform.lists.get_mut(&id).unwrap();
            list.submit = true;
            list.force = true;
            assert!(!fes_projection_current(host, id));
            Ok(())
        })
    }

    #[test]
    fn remastered_image_list_initializes_and_composes_at_native_size() -> Result<()> {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-list-large-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&root)?;
        let player = crate::HeadlessPlayer::open_with_save_root(&root, root.join("profile"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            let id = host.create_task_object(15, host.execution.current_task_id, b"imglist", b"")?;
            let (width, height) = (5888, 4864);
            let args = [id, width, height].map(u32::to_le_bytes).concat();
            assert!(matches!(host.list_contract_native(256, &args)?, cs2_script::NativeReturn::Continue));
            compose(host, id, true, None)?;

            let handle = host.data_services.tasks.fes.platform.lists[&id].output;
            let frame = &host.scene.image_handles[&handle];
            assert_eq!(frame.dimensions(), (width, height));
            assert_eq!(frame.pixels().len(), 114_556_928);
            assert_eq!(frame.pixel(5887, 4863)?, cs2_renderer::Color::TRANSPARENT);
            assert!(host.initialize_fes_image_list(id, u32::MAX, height).is_err());
            assert_eq!(host.data_services.tasks.fes.platform.lists[&id].output, handle);
            Ok(())
        })
    }

    #[test]
    #[cfg(windows)]
    fn windows_open_samples_memory_for_lists_over_128_mib() -> Result<()> {
        use crate::fes_task_platform::ImageListMemory;

        let root = crate::tests::TempDir::new();
        let mut player = crate::HeadlessPlayer::open_with_save_root(&root.0, root.0.join("profile"))?;
        let bytes = 136 * 1024 * 1024;
        if ImageListMemory::for_windows_host().limit() >= bytes {
            player.with_host(|host| {
                let id = host.create_task_object(15, host.execution.current_task_id, b"windows", b"")?;
                host.list_contract_native(256, &[id, 8192, 4352].map(u32::to_le_bytes).concat())?;
                compose(host, id, true, None)?;
                let handle = host.data_services.tasks.fes.platform.lists[&id].output;
                assert_eq!(host.scene.image_handles[&handle].pixels().len() as u64, bytes);
                Ok(())
            })?;
        } else {
            assert!(player.data_services.image_list_memory.limit() < bytes);
        }
        Ok(())
    }

    #[test]
    fn android_memory_budget_allows_large_list_startup_resize_and_clear() -> Result<()> {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-list-budget-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&root)?;
        let open = |bytes| crate::HeadlessPlayer::open_with_android_memory(
            &root, root.join("profile"), cs2_runtime::resource_router::GameLanguage::Automatic, bytes,
        );
        let baseline = open(0);
        let expanded = open(2 * 1024 * 1024 * 1024);
        std::fs::remove_dir(&root)?;
        let mut baseline = baseline?;
        let mut expanded = expanded?;
        let size = [8192, 4352]; // 136 MiB of RGBA8

        baseline.with_host(|host| {
            let id = host.create_task_object(15, host.execution.current_task_id, b"baseline", b"")?;
            let args = [id, size[0], size[1]].map(u32::to_le_bytes).concat();
            assert!(host.list_contract_native(256, &args).is_err());
            assert!(!host.data_services.tasks.fes.platform.lists.contains_key(&id));
            Ok(())
        })?;
        expanded.with_host(|host| {
            let id = host.create_task_object(15, host.execution.current_task_id, b"expanded", b"")?;
            let args = [id, size[0], size[1]].map(u32::to_le_bytes).concat();
            host.list_contract_native(256, &args).context("initialize above 128 MiB")?;
            compose(host, id, true, None).context("compose above 128 MiB")?;
            let handle = host.data_services.tasks.fes.platform.lists[&id].output;
            assert_eq!(host.scene.image_handles[&handle].pixels().len(), 136 * 1024 * 1024);

            let args = [id, size[0], size[1] + 128].map(u32::to_le_bytes).concat();
            host.list_contract_native(663, &args).context("resize above 128 MiB")?;
            host.list_contract_native(341, &id.to_le_bytes()).context("clear above 128 MiB")?;
            let handle = host.data_services.tasks.fes.platform.lists[&id].output;
            assert_eq!(host.scene.image_handles[&handle].pixels().len(), 140 * 1024 * 1024);
            assert_eq!(host.scene.image_handles[&handle].pixel(8191, 4479)?, cs2_renderer::Color::TRANSPARENT);

            // A failed native call leaves its route in place for the VM.
            let second = host.create_task_object(15, host.execution.current_task_id, b"second", b"")?;
            let args = [second, size[0], size[1]].map(u32::to_le_bytes).concat();
            assert!(host.list_contract_native(256, &args).is_err());
            assert!(!host.data_services.tasks.fes.platform.lists.contains_key(&second));
            Ok(())
        })
    }

    #[test]
    fn empty_list_clear_reuses_only_exclusive_full_storage() -> Result<()> {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-list-clear-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&root)?;
        let player = crate::HeadlessPlayer::open_with_save_root(&root, root.join("profile"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            let id = host.create_task_object(15, host.execution.current_task_id, b"clear test", b"")?;
            host.initialize_fes_image_list(id, 8, 6)?;
            let handle = host.data_services.tasks.fes.platform.lists[&id].output;
            let seed = || RgbaFrame::from_rgba8(8, 6, [192, 124, 56, 0].repeat(48));

            host.replace_image_wrapper_pixels(handle, seed()?)?;
            let allocation = host.scene.image_handles[&handle].pixels().as_ptr();
            compose(host, id, true, None)?;
            let frame = &host.scene.image_handles[&handle];
            assert_eq!(frame.pixels().as_ptr(), allocation);
            assert_eq!(frame.pixels(), &[0; 8 * 6 * 4]);

            host.replace_image_wrapper_pixels(handle, seed()?)?;
            let retained = host.scene.image_handles[&handle].clone();
            let alias = host.share_image_wrapper(handle)?;
            compose(host, id, true, Some(Rect::new(2, 1, 3, 2)))?;
            let frame = &host.scene.image_handles[&alias];
            assert_eq!(frame.pixel(2, 1)?, cs2_renderer::Color::TRANSPARENT);
            assert_eq!(frame.pixel(1, 1)?, cs2_renderer::Color::rgba(192, 124, 56, 0));
            assert_eq!(retained.pixels(), seed()?.pixels());

            let retained = frame.clone();
            compose(host, id, true, None)?;
            assert_eq!(host.scene.image_handles[&handle].pixels(), &[0; 8 * 6 * 4]);
            assert_eq!(host.scene.image_handles[&alias].pixels(), &[0; 8 * 6 * 4]);
            assert_eq!(retained.pixel(1, 1)?, cs2_renderer::Color::rgba(192, 124, 56, 0));
            let snapshot = crate::image_manager::capture_frame(&host.scene.image_handles[&handle]);
            let saved = crate::image_manager::restore_frame(&snapshot)?;
            assert_eq!(saved, host.scene.image_handles[&handle]);
            Ok(())
        })
    }
}
