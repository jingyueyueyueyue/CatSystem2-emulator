//! Reuse the Windows DIB conversion while the logical canvas is unchanged.

#[derive(Default)]
pub(super) struct BgraFrame {
    key: Option<([u32; 2], u64)>,
    pixels: Vec<u8>,
}

impl BgraFrame {
    pub(super) fn prepare(
        &mut self, rgba: &[u8], size: [u32; 2], revision: u64,
    ) -> Result<&[u8], &'static str> {
        let expected = (size[0] as usize).checked_mul(size[1] as usize)
            .and_then(|pixels| pixels.checked_mul(4));
        if expected != Some(rgba.len()) {
            return Err("frame pixel count does not match logical canvas dimensions");
        }
        if self.key != Some((size, revision)) {
            self.pixels.resize(rgba.len(), 0);
            for (target, pixel) in self.pixels.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
                target.copy_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
            }
            self.key = Some((size, revision));
        }
        Ok(&self.pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_conversion_tracks_revision_and_dimensions_and_forces_opaque_alpha() {
        let mut frame = BgraFrame::default();
        let pixels = [1, 2, 3, 4, 10, 20, 30, 40];
        let first = frame.prepare(&pixels, [2, 1], 1).unwrap();
        assert_eq!(first, [3, 2, 1, 255, 30, 20, 10, 255]);
        let pointer = first.as_ptr();
        assert_eq!(frame.prepare(&pixels, [2, 1], 1).unwrap().as_ptr(), pointer);
        let next = [9; 8];
        assert_eq!(frame.prepare(&next, [2, 1], 2).unwrap(), [9, 9, 9, 255, 9, 9, 9, 255]);
        assert_eq!(frame.prepare(&pixels, [1, 2], 2).unwrap(), [3, 2, 1, 255, 30, 20, 10, 255]);
        assert!(frame.prepare(&pixels[..4], [2, 1], 3).is_err());
        assert_eq!(frame.prepare(&pixels, [1, 2], 2).unwrap(), [3, 2, 1, 255, 30, 20, 10, 255]);
    }
}
