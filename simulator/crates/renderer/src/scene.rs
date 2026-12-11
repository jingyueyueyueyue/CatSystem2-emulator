use std::{collections::BTreeMap, sync::Arc};

use crate::{BlendMode, Color, Point, Rect, RgbaFrame};

#[derive(Clone, Copy)]
pub enum WipeStep {
    Hard(u32),
    Soft(i32),
}

#[derive(Clone)]
pub struct SceneImage {
    pub frame: RgbaFrame,
    pub position: Point,
    pub opacity: u8,
}

pub struct SceneDrawable {
    pub id: u32,
    pub kind: u32,
    pub depth: f32,
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    pub foreign_depth: bool,
}

pub trait SceneAtlas {
    fn dimensions(&self) -> [u32; 2];
    fn version(&self) -> (u64, u64);
    fn visit_tiles(&self, after: Option<u64>, visitor: &mut dyn FnMut([u32; 2], [u32; 2]));
    fn row_span(&self, x: u32, y: u32, width: u32) -> (u32, Option<&[u8]>);
}

/// A read-only logical overflow lease. Cloning shares each tile's RGBA bytes;
/// the owning canvas remains responsible for copy-on-write replacement.
#[derive(Clone, Debug)]
pub struct SceneOverflowSnapshot {
    tile: [u32; 2],
    grid: [u32; 2],
    pixels: BTreeMap<u32, Arc<Vec<u8>>>,
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    gpu: (u64, u64, BTreeMap<u32, u64>),
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    gpu_dirty_rectangles: Option<Arc<BTreeMap<u32, [u32; 4]>>>,
}

impl SceneOverflowSnapshot {
    pub fn new(
        tile: [u32; 2],
        grid: [u32; 2],
        pixels: BTreeMap<u32, Arc<Vec<u8>>>,
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))] gpu: (
            u64,
            u64,
            BTreeMap<u32, u64>,
        ),
    ) -> Self {
        Self {
            tile,
            grid,
            pixels,
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            gpu,
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            gpu_dirty_rectangles: None,
        }
    }

    pub fn dimensions(&self) -> [u32; 2] {
        [self.tile[0] * self.grid[0], self.tile[1] * self.grid[1]]
    }

    pub fn pixel(&self, x: u32, y: u32) -> Option<Color> {
        let column = x / self.tile[0];
        let row = y / self.tile[1];
        if column >= self.grid[0] || row >= self.grid[1] {
            return None;
        }
        Some(
            self.pixels
                .get(&(row * self.grid[0] + column))
                .map_or(Color::TRANSPARENT, |bytes| {
                    let at = ((y % self.tile[1]) as usize * self.tile[0] as usize
                        + (x % self.tile[0]) as usize)
                        * 4;
                    Color::rgba(bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3])
                }),
        )
    }

    pub fn layout(&self) -> ([u32; 2], [u32; 2]) {
        (self.tile, self.grid)
    }

    pub fn pixels(&self) -> &BTreeMap<u32, Arc<Vec<u8>>> {
        &self.pixels
    }

    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    pub fn gpu(&self) -> &(u64, u64, BTreeMap<u32, u64>) {
        &self.gpu
    }

    /// Rectangles in atlas coordinates, with exclusive right and bottom edges.
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    pub fn with_gpu_dirty_rectangles(mut self, rectangles: Arc<BTreeMap<u32, [u32; 4]>>) -> Self {
        self.gpu_dirty_rectangles = Some(rectangles);
        self
    }

    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    pub fn gpu_dirty_rectangles(&self) -> Option<&Arc<BTreeMap<u32, [u32; 4]>>> {
        self.gpu_dirty_rectangles.as_ref()
    }
}

/// Geometry and immutable source retained at the logic/render boundary. No
/// task table, mutable plane service, camera or VM is consulted when drawing.
#[derive(Clone, Debug)]
pub struct ScenePlane {
    overflow: Option<SceneOverflowSnapshot>,
    vertices: [[f64; 6]; 4],
    source: Option<RgbaFrame>,
    argb: u32,
    clip: Option<Rect>,
    blend: BlendMode,
}

impl ScenePlane {
    pub fn new(
        vertices: [[f64; 6]; 4],
        source: Option<RgbaFrame>,
        argb: u32,
        clip: Option<Rect>,
        blend: BlendMode,
        overflow: Option<SceneOverflowSnapshot>,
    ) -> Self {
        Self {
            overflow,
            vertices,
            source,
            argb,
            clip,
            blend,
        }
    }

    pub fn vertices(&self) -> &[[f64; 6]; 4] {
        &self.vertices
    }

    pub fn source(&self) -> Option<&RgbaFrame> {
        self.source.as_ref()
    }

    pub fn argb(&self) -> u32 {
        self.argb
    }

    pub fn clip(&self) -> Option<Rect> {
        self.clip
    }

    pub fn blend(&self) -> BlendMode {
        self.blend
    }

    pub fn overflow(&self) -> Option<&SceneOverflowSnapshot> {
        self.overflow.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overflow_snapshot(
        tile: [u32; 2],
        grid: [u32; 2],
        pixels: BTreeMap<u32, Arc<Vec<u8>>>,
    ) -> SceneOverflowSnapshot {
        SceneOverflowSnapshot::new(
            tile,
            grid,
            pixels,
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            (73, 19, [(3, 11)].into()),
        )
    }

    #[test]
    fn wipe_steps_keep_their_raw_signed_and_unsigned_values() {
        let hard = WipeStep::Hard(u32::MAX);
        assert!(matches!(hard, WipeStep::Hard(u32::MAX)));
        let copied = hard;
        assert!(matches!(copied, WipeStep::Hard(u32::MAX)));
        assert!(matches!(WipeStep::Soft(-512), WipeStep::Soft(-512)));
    }

    #[test]
    fn scene_descriptors_retain_values_and_shared_frame_storage() -> crate::Result<()> {
        let image = SceneImage {
            frame: RgbaFrame::from_rgba8(1, 1, vec![17, 31, 47, 255])?,
            position: Point::new(-3, 9),
            opacity: 173,
        };
        let cloned = image.clone();
        assert_eq!(cloned.position, Point::new(-3, 9));
        assert_eq!(cloned.opacity, 173);
        assert!(image.frame.pixel_identity().matches(&cloned.frame));

        let drawable = SceneDrawable {
            id: 71,
            kind: 2,
            depth: 5000.5,
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            foreign_depth: true,
        };
        assert_eq!((drawable.id, drawable.kind), (71, 2));
        assert_eq!(drawable.depth.to_bits(), 5000.5f32.to_bits());
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        assert!(drawable.foreign_depth);

        let _: Option<&dyn SceneAtlas> = None;
        Ok(())
    }

    #[test]
    fn overflow_snapshot_retains_tile_leases_and_samples_logical_pixels() {
        let first = Arc::new(vec![17, 34, 51, 68, 85, 102, 119, 136]);
        let last = Arc::new(vec![153, 170, 187, 204, 221, 238, 255, 17]);
        let snapshot = overflow_snapshot([2, 1], [2, 2], [(0, first), (3, last)].into());

        assert_eq!(snapshot.layout(), ([2, 1], [2, 2]));
        assert_eq!(snapshot.dimensions(), [4, 2]);
        assert_eq!(snapshot.pixel(0, 0), Some(Color::rgba(17, 34, 51, 68)));
        assert_eq!(snapshot.pixel(1, 0), Some(Color::rgba(85, 102, 119, 136)));
        assert_eq!(snapshot.pixel(2, 0), Some(Color::TRANSPARENT));
        assert_eq!(snapshot.pixel(2, 1), Some(Color::rgba(153, 170, 187, 204)));
        assert_eq!(snapshot.pixel(3, 1), Some(Color::rgba(221, 238, 255, 17)));
        assert_eq!(snapshot.pixel(4, 0), None);
        assert_eq!(snapshot.pixel(0, 2), None);

        let cloned = snapshot.clone();
        assert!(Arc::ptr_eq(&snapshot.pixels()[&0], &cloned.pixels()[&0]));
        assert!(Arc::ptr_eq(&snapshot.pixels()[&3], &cloned.pixels()[&3]));
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        assert_eq!(snapshot.gpu(), &(73, 19, [(3, 11)].into()));
    }

    #[test]
    fn scene_plane_retains_geometry_color_clip_and_shared_sources() -> crate::Result<()> {
        fn assert_render_worker_value<T: Send + Sync>() {}
        assert_render_worker_value::<ScenePlane>();
        assert_render_worker_value::<SceneOverflowSnapshot>();

        let vertices: [[f64; 6]; 4] = std::array::from_fn(|row| {
            std::array::from_fn(|column| (row * 6 + column) as f64 + 0.5)
        });
        let source = RgbaFrame::from_rgba8(1, 1, vec![9, 29, 49, 69])?;
        let overflow =
            overflow_snapshot([1, 1], [1, 1], [(0, Arc::new(vec![17, 34, 51, 68]))].into());
        let clip = Some(Rect::new(-4, 7, 11, 13));
        let plane = ScenePlane::new(
            vertices,
            Some(source.clone()),
            0x7f12_3456,
            clip,
            BlendMode::AddMultiply,
            Some(overflow),
        );

        assert_eq!(plane.vertices(), &vertices);
        assert_eq!(plane.argb(), 0x7f12_3456);
        assert_eq!(plane.clip(), clip);
        assert_eq!(plane.blend(), BlendMode::AddMultiply);
        let retained = plane.source().expect("scene plane source");
        assert!(retained.pixel_identity().matches(&source));
        assert_eq!(retained.pixels(), [9, 29, 49, 69]);
        let overflow = plane.overflow().expect("scene plane overflow");
        assert_eq!(overflow.pixel(0, 0), Some(Color::rgba(17, 34, 51, 68)));
        Ok(())
    }
}
