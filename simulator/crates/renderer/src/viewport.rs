use super::{Canvas, Color, Point, RendererError, Result, RgbaFrame, sample_linear};

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum ViewportMode {
    #[default]
    Stretch,
    Fit,
    Fill,
    IntegerFit,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum ScaleFilter {
    #[default]
    Nearest,
    Linear,
}

/// Maps a physical window position to the logical canvas using the same
/// independent-axis stretch used by the desktop presenters.
pub fn map_viewport_point(
    position: [f64; 2],
    window_width: u32,
    window_height: u32,
    logical_width: u32,
    logical_height: u32,
) -> Option<Point> {
    let [x, y] = position;
    if window_width == 0
        || window_height == 0
        || logical_width == 0
        || logical_height == 0
        || !x.is_finite()
        || !y.is_finite()
        || x < 0.0
        || y < 0.0
        || x >= f64::from(window_width)
        || y >= f64::from(window_height)
    {
        return None;
    }

    Some(Point::new(
        (x * f64::from(logical_width) / f64::from(window_width)).floor() as i32,
        (y * f64::from(logical_height) / f64::from(window_height)).floor() as i32,
    ))
}

/// Logical-to-window mapping shared by frame presentation and pointer input.
/// `Fill` keeps the logical aspect ratio and crops equally on opposite sides.
#[derive(Debug, Copy, Clone, PartialEq)]
pub struct Viewport {
    window_width: u32,
    window_height: u32,
    logical_width: u32,
    logical_height: u32,
    left: f64,
    top: f64,
    width: f64,
    height: f64,
    scale_x: f64,
    scale_y: f64,
}

impl Viewport {
    pub fn new(
        window_width: u32,
        window_height: u32,
        logical_width: u32,
        logical_height: u32,
        mode: ViewportMode,
    ) -> Result<Self> {
        for (width, height) in [
            (window_width, window_height),
            (logical_width, logical_height),
        ] {
            if width == 0 || height == 0 {
                return Err(RendererError::InvalidDimensions { width, height });
            }
        }

        let window_width_f = f64::from(window_width);
        let window_height_f = f64::from(window_height);
        let logical_width_f = f64::from(logical_width);
        let logical_height_f = f64::from(logical_height);
        let (width, height) = match mode {
            ViewportMode::Stretch => (window_width_f, window_height_f),
            ViewportMode::Fit | ViewportMode::IntegerFit | ViewportMode::Fill => {
                let fit =
                    (window_width_f / logical_width_f).min(window_height_f / logical_height_f);
                let scale = match mode {
                    ViewportMode::Fill => {
                        (window_width_f / logical_width_f).max(window_height_f / logical_height_f)
                    }
                    ViewportMode::IntegerFit if fit >= 1.0 => fit.floor(),
                    _ => fit,
                };
                (logical_width_f * scale, logical_height_f * scale)
            }
        };
        let left = (window_width_f - width) * 0.5;
        let top = (window_height_f - height) * 0.5;
        Ok(Self {
            window_width,
            window_height,
            logical_width,
            logical_height,
            left,
            top,
            width,
            height,
            scale_x: width / logical_width_f,
            scale_y: height / logical_height_f,
        })
    }

    pub fn window_size(&self) -> (u32, u32) {
        (self.window_width, self.window_height)
    }

    pub fn logical_size(&self) -> (u32, u32) {
        (self.logical_width, self.logical_height)
    }

    /// Returns the possibly letterboxed or cropped destination rectangle in
    /// physical window coordinates.
    pub fn destination(&self) -> [f64; 4] {
        [self.left, self.top, self.width, self.height]
    }

    pub fn scale(&self) -> [f64; 2] {
        [self.scale_x, self.scale_y]
    }

    pub fn map_point(&self, position: [f64; 2]) -> Option<Point> {
        let [x, y] = position;
        if !x.is_finite()
            || !y.is_finite()
            || x < 0.0
            || y < 0.0
            || x >= f64::from(self.window_width)
            || y >= f64::from(self.window_height)
            || x < self.left
            || y < self.top
            || x >= self.left + self.width
            || y >= self.top + self.height
        {
            return None;
        }
        let logical_x = ((x - self.left) / self.scale_x).floor();
        let logical_y = ((y - self.top) / self.scale_y).floor();
        let x = i32::try_from(logical_x as i64).ok()?;
        let y = i32::try_from(logical_y as i64).ok()?;
        (x >= 0 && y >= 0 && (x as u32) < self.logical_width && (y as u32) < self.logical_height)
            .then_some(Point::new(x, y))
    }

    /// Scales a logical frame into the physical window, clearing any Fit-mode
    /// bars to `background`.
    pub fn present(
        &self,
        source: &RgbaFrame,
        background: Color,
        filter: ScaleFilter,
    ) -> Result<Canvas> {
        if source.dimensions() != (self.logical_width, self.logical_height) {
            return Err(RendererError::ViewportSourceDimensions {
                source_width: source.width,
                source_height: source.height,
                logical_width: self.logical_width,
                logical_height: self.logical_height,
            });
        }

        let mut output = Canvas::new(self.window_width, self.window_height)?;
        output.clear(background);
        let left = self.left.floor().max(0.0).min(f64::from(self.window_width)) as u32;
        let top = self.top.floor().max(0.0).min(f64::from(self.window_height)) as u32;
        let right = (self.left + self.width)
            .ceil()
            .max(0.0)
            .min(f64::from(self.window_width)) as u32;
        let bottom = (self.top + self.height)
            .ceil()
            .max(0.0)
            .min(f64::from(self.window_height)) as u32;

        for y in top..bottom {
            for x in left..right {
                let window_x = f64::from(x) + 0.5;
                let window_y = f64::from(y) + 0.5;
                if window_x < self.left
                    || window_y < self.top
                    || window_x >= self.left + self.width
                    || window_y >= self.top + self.height
                {
                    continue;
                }
                let source_x = (window_x - self.left) / self.scale_x;
                let source_y = (window_y - self.top) / self.scale_y;
                let color = match filter {
                    ScaleFilter::Nearest => source.pixel_unchecked(
                        (source_x.floor() as u32).min(source.width - 1),
                        (source_y.floor() as u32).min(source.height - 1),
                    ),
                    ScaleFilter::Linear => sample_linear(source, source_x - 0.5, source_y - 0.5),
                };
                let index = ((y as usize) * (self.window_width as usize) + x as usize) * 4;
                output.pixels[index..index + 4]
                    .copy_from_slice(&[color.r, color.g, color.b, color.a]);
            }
        }
        Ok(output)
    }
}
