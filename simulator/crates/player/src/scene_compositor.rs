use anyhow::Result;
use cs2_renderer::{Canvas, Color, ImageDrawOptions, Point, Rect, RgbaFrame};

const TILE_WIDTH: u32 = 128;
const TILE_HEIGHT: u32 = 64;
const CLEAR: Color = Color::rgba(0, 0, 0, 255);

pub(super) use cs2_renderer::SceneImage;

fn same_image(first: &SceneImage, second: &SceneImage) -> bool {
    first.position == second.position
        && first.opacity == second.opacity
        && image_bounds(first) == image_bounds(second)
        && first.frame.pixel_identity().matches(&second.frame)
}

fn image_bounds(image: &SceneImage) -> Rect {
    Rect::new(image.position.x, image.position.y, image.frame.width(), image.frame.height())
}

fn draw_image(image: &SceneImage, target: &mut Canvas, clip: Option<Rect>) -> Result<()> {
    let mut options = ImageDrawOptions::new(image.position);
    options.opacity = image.opacity;
    options.clip = clip;
    target.draw_frame(&image.frame, &options)?;
    Ok(())
}

fn opaque_full_surface(image: &SceneImage, size: [u32; 2]) -> bool {
    image.opacity == 255
        && image.position == Point::new(0, 0)
        && [image.frame.width(), image.frame.height()] == size
        && !image.frame.has_alpha()
}

#[derive(Default)]
pub(super) struct SceneCompositor {
    prefix: Option<ImagePrefix>,
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    legacy_prefix: Option<LegacyPrefix>,
    pub(super) graphics_frame: Option<RgbaFrame>,
    pub(super) graphics_revision: Option<u64>,
    pub(super) revision: Option<u64>,
    #[cfg(all(windows, feature = "gpu-raster"))]
    pub(super) back_buffer: Option<Canvas>,
    revision_counter: u64,
}

#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
struct LegacyPrefix {
    base_revision: Option<u64>,
    layers: super::scene_snapshot::LegacyLayers,
    pixels: Canvas,
    device: Option<Canvas>,
}

struct ImagePrefix {
    pixels: Canvas,
    layers: Vec<SceneImage>,
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    device: Option<Canvas>,
}

#[derive(Clone, Copy)]
pub(super) enum PrefixStorage { Cpu, SharedCpu, Device }

impl ImagePrefix {
    fn install(&mut self, target: &mut Canvas, storage: PrefixStorage) -> Result<()> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        if matches!(storage, PrefixStorage::Device) {
            self.device = super::gpu_raster::seed_scene_prefix(&mut self.pixels, self.device.as_ref());
            if let Some(device) = &self.device {
                *target = device.clone();
                return Ok(());
            }
        }
        if matches!(storage, PrefixStorage::SharedCpu) {
            *target = self.pixels.share_snapshot();
            return Ok(());
        }
        target.copy_from_canvas(&self.pixels)?;
        Ok(())
    }
}

impl SceneCompositor {
    pub(super) fn clear_prefix(&mut self) {
        self.prefix = None;
    }

    pub(super) fn record_static(&mut self, previous: Option<u64>, unchanged: bool) {
        if unchanged && previous.is_some() {
            self.revision = previous;
        } else {
            self.revision_counter = self.revision_counter.wrapping_add(1);
            self.revision = Some(self.revision_counter);
        }
    }

    pub(super) fn compose_legacy_prefix(
        &mut self, target: &mut Canvas, layers: &super::scene_snapshot::LegacyLayers,
        inherited_prefix: bool, use_device: bool,
    ) -> Result<()> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        {
            if layers.is_empty() {
                self.legacy_prefix = None;
                return Ok(());
            }
            let base_revision = inherited_prefix.then(|| target.content_revision());
            let cache = self.legacy_prefix.as_mut().filter(|cache| cache.base_revision == base_revision
                && cache.pixels.dimensions() == target.dimensions() && cache.layers.matches(layers));
            if let Some(cache) = cache {
                if use_device {
                    cache.device = super::gpu_raster::seed_scene_prefix(&mut cache.pixels, cache.device.as_ref());
                    if let Some(device) = &cache.device {
                        *target = device.clone();
                        return Ok(());
                    }
                }
                if cache.pixels.device_pixels().is_none() {
                    *target = cache.pixels.clone();
                    return Ok(());
                }
            }
            if use_device {
                // Bake ordered glyph writes into the actual background so overlapping
                // anti-aliasing keeps the software renderer's integer rounding.
                layers.draw(target)?;
                let pixels = target.share_snapshot();
                self.legacy_prefix = Some(LegacyPrefix { base_revision, layers: layers.clone(), pixels, device: None });
                return Ok(());
            }
            self.legacy_prefix = None;
        }
        let _ = (inherited_prefix, use_device);
        layers.draw(target)
    }

    pub(super) fn compose_prefix(
        &mut self,
        target: &mut Canvas,
        layers: Vec<SceneImage>,
        allow_reuse: bool,
        storage: PrefixStorage,
    ) -> Result<bool> {
        let size = [target.width(), target.height()];
        if self.prefix.as_ref().is_some_and(|cached| {
            [cached.pixels.width(), cached.pixels.height()] != size
        }) {
            self.clear_prefix();
        }
        let mut cached = match self.prefix.take() {
            Some(cached) => cached,
            None => {
                let mut pixels = Canvas::new(size[0], size[1])?;
                draw_full(&mut pixels, &layers, size)?;
                let mut prefix = ImagePrefix { pixels, layers,
                    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                    device: None };
                prefix.install(target, storage)?;
                self.prefix = Some(prefix);
                return Ok(false);
            }
        };

        let columns = size[0].div_ceil(TILE_WIDTH);
        let rows = size[1].div_ceil(TILE_HEIGHT);
        let mut dirty = vec![false; (columns * rows) as usize];
        for index in 0..cached.layers.len().max(layers.len()) {
            let before = cached.layers.get(index);
            let after = layers.get(index);
            if before.zip(after).is_some_and(|(before, after)| same_image(before, after)) {
                continue;
            }
            for layer in before.into_iter().chain(after) {
                mark_tiles(&mut dirty, columns, size, image_bounds(layer));
            }
        }

        let unchanged = !dirty.contains(&true);
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        if !unchanged { cached.device = None; }
        if !unchanged && dirty.iter().all(|tile| *tile) {
            draw_full(&mut cached.pixels, &layers, size)?;
        } else if !unchanged {
            for (index, _) in dirty.into_iter().enumerate().filter(|(_, dirty)| *dirty) {
                let left = index as u32 % columns * TILE_WIDTH;
                let top = index as u32 / columns * TILE_HEIGHT;
                let tile = Rect::new(left as i32, top as i32,
                    TILE_WIDTH.min(size[0] - left), TILE_HEIGHT.min(size[1] - top));
                cached.pixels.fill_rect(tile, CLEAR)?;
                for layer in &layers {
                    draw_image(layer, &mut cached.pixels, Some(tile))?;
                }
            }
        }

        let reused = unchanged && allow_reuse
            && target.content_revision() == cached.pixels.content_revision();
        if !reused {
            cached.install(target, storage)?;
        }
        cached.layers = layers;
        self.prefix = Some(cached);
        Ok(reused)
    }
}

fn draw_full(target: &mut Canvas, layers: &[SceneImage], size: [u32; 2]) -> Result<()> {
    let layers = if let Some(first) = layers.first().filter(|layer| opaque_full_surface(layer, size)) {
        target.try_pixels_mut()?.copy_from_slice(first.frame.pixels());
        &layers[1..]
    } else {
        target.clear(CLEAR);
        layers
    };
    for layer in layers {
        draw_image(layer, target, None)?;
    }
    Ok(())
}

fn mark_tiles(dirty: &mut [bool], columns: u32, size: [u32; 2], rect: Rect) {
    let left = i64::from(rect.x).max(0);
    let top = i64::from(rect.y).max(0);
    let right = (i64::from(rect.x) + i64::from(rect.width)).min(i64::from(size[0]));
    let bottom = (i64::from(rect.y) + i64::from(rect.height)).min(i64::from(size[1]));
    if left >= right || top >= bottom { return; }
    let first_column = left as u32 / TILE_WIDTH;
    let last_column = (right as u32 - 1) / TILE_WIDTH;
    for row in top as u32 / TILE_HEIGHT..=(bottom as u32 - 1) / TILE_HEIGHT {
        let row_start = row * columns;
        dirty[(row_start + first_column) as usize..=(row_start + last_column) as usize].fill(true);
    }
}

pub(super) fn graphics_source<'a>(
    graphics: &Canvas,
    snapshot: &'a mut Option<RgbaFrame>,
) -> Result<&'a RgbaFrame> {
    if snapshot.is_none() {
        *snapshot = Some(RgbaFrame::from_rgba8(
            graphics.width(), graphics.height(), graphics.try_pixels()?.to_vec(),
        )?);
    }
    Ok(snapshot.as_ref().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(size: [u32; 2], pixel: [u8; 4], position: Point, opacity: u8) -> SceneImage {
        SceneImage {
            frame: RgbaFrame::from_rgba8(size[0], size[1], pixel.repeat((size[0] * size[1]) as usize)).unwrap(),
            position,
            opacity,
        }
    }

    #[test]
    fn scene_ir_has_no_reverse_native_type_dependencies() {
        let gpu = include_str!("gpu_raster.rs");
        assert!(!gpu.contains(concat!("canvas_native", "::VramOverflow")));
        assert!(!gpu.contains(concat!("native_tasks", "::WipeStep")));

        let scene = include_str!("../../renderer/src/scene.rs");
        for dependency in ["cs2_runtime::", "cs2_player_core::", "canvas_native::", "native_tasks::"] {
            assert!(!scene.contains(dependency), "scene IR unexpectedly references {dependency}");
        }
    }

    #[test]
    fn report_perf_prefix_pixels_match_full_redraw_across_tile_boundaries() {
        let size = [401, 201];
        let mut target = Canvas::new(size[0], size[1]).unwrap();
        let mut baseline = Canvas::new(size[0], size[1]).unwrap();
        let mut compositor = SceneCompositor::default();
        let background = image(size, [32, 48, 19, 255], Point::new(0, 0), 255);
        let overlap = image([7, 7], [96, 230, 129, 110], Point::new(125, 61), 200);
        let moving = image([8, 8], [198, 33, 113, 127], Point::new(121, 58), 255);
        let mut moved = moving.clone();
        moved.position = Point::new(128, 61);
        moved.opacity = 151;
        let cropped = image([8, 8], [199, 55, 80, 224], Point::new(-5, 199), 255);
        let steps = [
            vec![background.clone(), moving.clone(), overlap.clone()],
            vec![background.clone(), moved, overlap.clone()],
            vec![background.clone(), overlap, moving],
            vec![background, cropped.clone()],
            vec![cropped],
        ];
        for layers in steps {
            baseline.clear(CLEAR);
            for layer in &layers {
                draw_image(layer, &mut baseline, None).unwrap();
            }
            assert!(!compositor.compose_prefix(&mut target, layers.clone(), true, PrefixStorage::Cpu).unwrap());
            assert_eq!(target.pixels(), baseline.pixels());
            assert!(compositor.compose_prefix(&mut target, layers.clone(), true, PrefixStorage::Cpu).unwrap());
            target.clear(Color::rgb(23, 22, 21));
            assert!(!compositor.compose_prefix(&mut target, layers, true, PrefixStorage::Cpu).unwrap());
            assert_eq!(target.pixels(), baseline.pixels());
        }
    }

    #[test]
    fn report_perf_graphics_snapshot_is_frozen_for_one_composition() {
        let mut graphics = Canvas::new(2, 1).unwrap();
        graphics.clear(Color::rgb(17, 27, 37));
        let mut source = None;
        let first = graphics_source(&graphics, &mut source).unwrap().clone();
        graphics.clear(Color::rgb(14, 24, 34));
        let second = graphics_source(&graphics, &mut source).unwrap();
        assert!(std::ptr::eq(first.pixels(), second.pixels()));
        let next_frame = graphics_source(&graphics, &mut None).unwrap().clone();
        assert_ne!(next_frame.pixels(), first.pixels());
    }
}
