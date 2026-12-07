use anyhow::{Context, Result, bail};
use cs2_renderer::{Canvas, FramePixelIdentity, Rect, RgbaFrame};
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RenderRevision {
    pub(crate) gpu: u64,
    pub(crate) device: u64,
}

pub(crate) struct VersionedFrame {
    identity: FramePixelIdentity,
    revision: RenderRevision,
}

impl VersionedFrame {
    pub(crate) fn new(frame: &RgbaFrame, revision: RenderRevision) -> Self {
        Self { identity: frame.pixel_identity(), revision }
    }

    pub(crate) fn revision(&self, frame: &RgbaFrame) -> Option<RenderRevision> {
        self.identity.matches(frame).then_some(self.revision)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReadbackStats {
    pub(crate) rectangles: usize,
    pub(crate) pixels: u64,
    pub(crate) bytes: u64,
    pub(crate) full_pixels: u64,
    pub(crate) full_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CompletedReadback {
    pub(crate) revision: RenderRevision,
    pub(crate) stats: ReadbackStats,
}

#[derive(Debug)]
struct RowPatch {
    target: Range<usize>,
    source: Range<usize>,
}

/// A complete packed transfer is validated before the live CPU frame changes.
/// The previous revision identifies the full snapshot from which the canvas was
/// made; a successful commit publishes the GPU revision for that same snapshot.
pub(crate) struct DirtyReadback {
    revision: RenderRevision,
    cpu_revision: u64,
    size: [u32; 2],
    rows: Vec<RowPatch>,
    stats: ReadbackStats,
}

impl DirtyReadback {
    pub(crate) fn new(
        canvas: &Canvas,
        regions: &[Rect],
        previous: RenderRevision,
        revision: RenderRevision,
    ) -> Result<Self> {
        if previous.device != revision.device || previous.gpu == revision.gpu {
            bail!("list readback revision does not advance on one device");
        }
        if canvas.device_pixels().is_some() {
            bail!("dirty list readback requires a real CPU snapshot");
        }
        let size = [canvas.width(), canvas.height()];
        let full_pixels = u64::from(size[0]).checked_mul(u64::from(size[1]))
            .context("list readback canvas area overflow")?;
        let full_bytes = full_pixels.checked_mul(4).context("list readback canvas byte overflow")?;
        let pixels = canvas.try_pixels()?;
        if pixels.len() as u64 != full_bytes || regions.is_empty() {
            bail!("dirty list readback has no complete CPU snapshot");
        }

        let stride = usize::try_from(size[0])?.checked_mul(4)
            .context("list readback stride overflow")?;
        let mut rows = Vec::new();
        let mut packed_bytes = 0usize;
        let mut area = 0u64;
        for (index, region) in regions.iter().copied().enumerate() {
            if region.x < 0 || region.y < 0 || region.width == 0 || region.height == 0 {
                bail!("dirty list region is empty or outside the canvas");
            }
            let left = i64::from(region.x);
            let top = i64::from(region.y);
            let right = left + i64::from(region.width);
            let bottom = top + i64::from(region.height);
            if right > i64::from(size[0]) || bottom > i64::from(size[1]) {
                bail!("dirty list region exceeds the canvas");
            }
            if regions[..index].iter().any(|other| overlaps(region, *other)) {
                bail!("overlapping dirty list regions require the full path");
            }
            area = area.checked_add(u64::from(region.width) * u64::from(region.height))
                .context("dirty list area overflow")?;
            let row_bytes = usize::try_from(region.width)?.checked_mul(4)
                .context("dirty list row byte overflow")?;
            let region_bytes = row_bytes.checked_mul(usize::try_from(region.height)?)
                .context("dirty list region byte overflow")?;
            let source_start = packed_bytes;
            packed_bytes = packed_bytes.checked_add(region_bytes)
                .context("dirty list packed byte overflow")?;
            for y in top..bottom {
                let row = usize::try_from(y)?;
                let x = usize::try_from(region.x)?;
                let start = row.checked_mul(stride).and_then(|at| at.checked_add(x * 4))
                    .context("dirty list target offset overflow")?;
                let source = source_start + (row - usize::try_from(region.y)?) * row_bytes;
                rows.push(RowPatch {
                    target: start..start + row_bytes,
                    source: source..source + row_bytes,
                });
            }
        }
        if area >= full_pixels {
            bail!("full-canvas list output requires the full readback path");
        }
        let stats = ReadbackStats {
            rectangles: regions.len(), pixels: area, bytes: packed_bytes as u64,
            full_pixels, full_bytes,
        };
        Ok(Self {
            revision, cpu_revision: canvas.content_revision(), size, rows, stats,
        })
    }

    pub(crate) fn commit(
        self,
        canvas: &mut Canvas,
        revision: RenderRevision,
        packed: &[u8],
    ) -> Result<CompletedReadback> {
        if revision != self.revision {
            bail!("list GPU/CPU revision mismatch");
        }
        if [canvas.width(), canvas.height()] != self.size
            || canvas.device_pixels().is_some()
            || canvas.content_revision() != self.cpu_revision
        {
            bail!("list CPU snapshot changed before dirty readback commit");
        }
        if packed.len() as u64 != self.stats.bytes {
            bail!("dirty list packed length differs from its validated layout");
        }
        let previous = canvas.try_pixels()?;
        for row in &self.rows {
            previous.get(row.target.clone()).context("dirty list target range changed")?;
            packed.get(row.source.clone()).context("dirty list source range is truncated")?;
        }
        let output = canvas.try_pixels_mut()?;
        for row in &self.rows {
            output[row.target.clone()].copy_from_slice(&packed[row.source.clone()]);
        }
        Ok(CompletedReadback { revision, stats: self.stats })
    }

    #[cfg(test)]
    fn read(
        self,
        canvas: &mut Canvas,
        transfer: impl FnOnce(&mut [u8]) -> Result<RenderRevision>,
    ) -> Result<CompletedReadback> {
        let bytes = usize::try_from(self.stats.bytes)?;
        let mut packed = Vec::new();
        packed.try_reserve_exact(bytes).context("allocate dirty list staging")?;
        packed.resize(bytes, 0);
        let revision = transfer(&mut packed)?;
        self.commit(canvas, revision, &packed)
    }
}

fn overlaps(a: Rect, b: Rect) -> bool {
    let [a_right, a_bottom] = [i64::from(a.x) + i64::from(a.width), i64::from(a.y) + i64::from(a.height)];
    let [b_right, b_bottom] = [i64::from(b.x) + i64::from(b.width), i64::from(b.y) + i64::from(b.height)];
    i64::from(a.x) < b_right && i64::from(b.x) < a_right
        && i64::from(a.y) < b_bottom && i64::from(b.y) < a_bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision(gpu: u64) -> RenderRevision {
        RenderRevision { gpu, device: 7 }
    }

    fn canvas(width: u32, height: u32) -> Result<Canvas> {
        Ok(Canvas::from_rgba8(width, height, (0..width * height).flat_map(|pixel| {
            [pixel as u8, (pixel * 3) as u8, (pixel * 7) as u8, 255]
        }).collect())?)
    }

    #[test]
    fn type_15_dirty_readback_matches_the_full_reference_for_every_pixel() -> Result<()> {
        let size = [9, 7];
        let regions = [Rect::new(1, 1, 3, 2), Rect::new(6, 4, 2, 2)];
        let old = canvas(size[0], size[1])?;
        let mut reference = old.clone();
        for (index, pixel) in reference.try_pixels_mut()?.chunks_exact_mut(4).enumerate() {
            let x = index as i32 % size[0] as i32;
            let y = index as i32 / size[0] as i32;
            if regions.iter().any(|region| {
                x >= region.x && y >= region.y
                    && i64::from(x) < i64::from(region.x) + i64::from(region.width)
                    && i64::from(y) < i64::from(region.y) + i64::from(region.height)
            }) {
                pixel.copy_from_slice(&[0; 4]);
                for (source, opacity) in [([19, 81, 173, 97], 211), ([201, 43, 91, 156], 0x1234)] {
                    super::super::blend_list_pixel(pixel, source, opacity);
                }
            }
        }
        let mut packed = Vec::new();
        for region in regions {
            for range in (region.y..region.y + region.height as i32).map(|y| {
                let start = (y as usize * size[0] as usize + region.x as usize) * 4;
                start..start + region.width as usize * 4
            }) {
                packed.extend_from_slice(&reference.try_pixels()?[range]);
            }
        }

        let mut actual = old.clone();
        let transaction = DirtyReadback::new(&actual, &regions, revision(40), revision(41))?;
        let completed = transaction.read(&mut actual, |staging| {
            staging.copy_from_slice(&packed);
            Ok(revision(41))
        })?;
        assert_eq!(actual.try_pixels()?, reference.try_pixels()?);
        assert_eq!(completed.revision, revision(41));
        assert_eq!(completed.stats.rectangles, 2);
        assert_eq!(completed.stats.pixels, 10);
        assert_eq!(completed.stats.bytes, 40);
        assert_eq!(completed.stats.full_pixels, 63);
        assert_eq!(completed.stats.full_bytes, 252);
        Ok(())
    }

    #[test]
    fn failed_transfer_never_publishes_a_partially_written_frame() -> Result<()> {
        let regions = [Rect::new(0, 0, 2, 1), Rect::new(4, 2, 2, 1)];
        let old = canvas(7, 4)?;
        let before = old.try_pixels()?.to_vec();
        let mut published = old;
        let transaction = DirtyReadback::new(&published, &regions, revision(8), revision(9))?;
        let result = transaction.read(&mut published, |staging| {
            staging[..8].fill(0xef);
            bail!("synthetic transfer failure after the first region")
        });
        assert!(result.is_err());
        assert_eq!(published.try_pixels()?, before);
        Ok(())
    }

    #[test]
    fn stale_gpu_revision_and_cpu_snapshot_both_reject_publication() -> Result<()> {
        let region = [Rect::new(2, 1, 2, 2)];
        let old = canvas(6, 5)?;
        let before = old.try_pixels()?.to_vec();
        let mut published = old.clone();
        let transaction = DirtyReadback::new(&published, &region, revision(10), revision(11))?;
        assert!(transaction.read(&mut published, |staging| {
            staging.fill(0xab);
            Ok(revision(12))
        }).is_err());
        assert_eq!(published.try_pixels()?, before);

        let transaction = DirtyReadback::new(&published, &region, revision(11), revision(12))?;
        published.try_pixels_mut()?[0] ^= 0xff;
        let changed = published.try_pixels()?.to_vec();
        assert!(transaction.commit(&mut published, revision(12), &vec![0xab; 16]).is_err());
        assert_eq!(published.try_pixels()?, changed);
        Ok(())
    }

    #[test]
    fn full_overlap_and_out_of_bounds_regions_are_not_partial() -> Result<()> {
        let target = canvas(8, 8)?;
        let previous = revision(20);
        let next = revision(21);
        let full = [Rect::new(0, 0, 8, 8)];
        assert!(DirtyReadback::new(&target, &full, previous, next).is_err());
        let overlap = [Rect::new(1, 1, 4, 3), Rect::new(4, 2, 2, 2)];
        assert!(DirtyReadback::new(&target, &overlap, previous, next).is_err());
        let overflow = [Rect::new(7, 6, 2, 2)];
        assert!(DirtyReadback::new(&target, &overflow, previous, next).is_err());
        assert_eq!(target.try_pixels()?, canvas(8, 8)?.try_pixels()?);
        Ok(())
    }

    #[test]
    fn device_recovery_and_revision_reuse_require_the_full_path() -> Result<()> {
        let target = canvas(4, 4)?;
        let area = [Rect::new(1, 1, 2, 2)];
        assert!(DirtyReadback::new(&target, &area, revision(30), RenderRevision { gpu: 31, device: 8 }).is_err());
        assert!(DirtyReadback::new(&target, &area, revision(30), revision(30)).is_err());
        Ok(())
    }
}
