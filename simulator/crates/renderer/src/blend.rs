#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Hash)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Self = Self::rgba(0, 0, 0, 0);
    pub const BLACK: Self = Self::rgba(0, 0, 0, 255);
    pub const WHITE: Self = Self::rgba(255, 255, 255, 255);

    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self::rgba(r, g, b, 255)
    }

    pub(super) fn with_alpha(self, alpha: u8) -> Self {
        Self { a: alpha, ..self }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum BlendMode {
    #[default]
    SourceOver = 0,
    AddSource = 1,
    AddDestination = 2,
    Multiply = 3,
    InvertDestination = 4,
    AddMultiply = 5,
    ListAlphaFromBlue = 6,
    ListAlphaFromGreen = 7,
    ListAlphaFromRed = 8,
    ListAlphaFromAlpha = 9,
}

impl BlendMode {
    pub const fn from_raw(value: u32) -> Self {
        match value {
            1 => Self::AddSource,
            2 => Self::AddDestination,
            3 => Self::Multiply,
            4 => Self::InvertDestination,
            5 => Self::AddMultiply,
            _ => Self::SourceOver,
        }
    }

    pub const fn raw(self) -> u32 {
        self as u32
    }

    pub const fn list_alpha_mask(channel: u32) -> Option<Self> {
        match channel {
            1 => Some(Self::ListAlphaFromBlue),
            2 => Some(Self::ListAlphaFromGreen),
            3 => Some(Self::ListAlphaFromRed),
            4 => Some(Self::ListAlphaFromAlpha),
            _ => None,
        }
    }

    pub const fn is_list_alpha_mask(self) -> bool {
        matches!(self, Self::ListAlphaFromBlue | Self::ListAlphaFromGreen
            | Self::ListAlphaFromRed | Self::ListAlphaFromAlpha)
    }

    pub(super) const fn list_alpha_mask_channel(self) -> Option<usize> {
        match self {
            Self::ListAlphaFromBlue => Some(2),
            Self::ListAlphaFromGreen => Some(1),
            Self::ListAlphaFromRed => Some(0),
            Self::ListAlphaFromAlpha => Some(3),
            _ => None,
        }
    }
}

pub(super) fn modulate_alpha(left: u8, right: u8) -> u8 {
    ((u16::from(left) * u16::from(right) + 127) / 255) as u8
}

pub(super) fn blend_rgba(dst: Color, src: Color) -> Color {
    let source_alpha = u32::from(src.a);
    let destination_alpha = u32::from(dst.a);
    if source_alpha == 0 {
        return dst;
    }
    if source_alpha == 255 {
        return src;
    }

    let inverse_source_alpha = 255 - source_alpha;
    let output_alpha = source_alpha + ((destination_alpha * inverse_source_alpha + 127) / 255);
    if output_alpha == 0 {
        return Color::TRANSPARENT;
    }

    const RECIPROCAL: [u64; 256] = {
        let mut table = [0; 256];
        let mut alpha = 1;
        while alpha < table.len() {
            table[alpha] = (1_u64 << 32) / (alpha as u64 * 255);
            alpha += 1;
        }
        table
    };
    let denominator = output_alpha * 255;
    let reciprocal = RECIPROCAL[output_alpha as usize];
    let channel = |source: u8, destination: u8| -> u8 {
        let numerator = u32::from(source) * source_alpha * 255
            + u32::from(destination) * destination_alpha * inverse_source_alpha;
        let rounded = numerator + denominator / 2;
        let quotient = ((u64::from(rounded) * reciprocal) >> 32) as u32;
        // The reciprocal is rounded down, so the estimate is at most one short.
        (quotient + u32::from(rounded - quotient * denominator >= denominator)) as u8
    };

    Color::rgba(
        channel(src.r, dst.r),
        channel(src.g, dst.g),
        channel(src.b, dst.b),
        output_alpha as u8,
    )
}

pub(super) fn blend_with_mode(dst: Color, src: Color, mode: BlendMode) -> Color {
    let mut target = [dst.r, dst.g, dst.b, dst.a];
    blend_into(&mut target, src, mode);
    Color::rgba(target[0], target[1], target[2], target[3])
}

#[inline]
pub fn blend_into(target: &mut [u8; 4], src: Color, mode: BlendMode) {
    let source = [src.r, src.g, src.b, src.a];
    if let Some(channel) = mode.list_alpha_mask_channel() {
        apply_list_alpha_mask(target, source[channel]);
        return;
    }
    if mode == BlendMode::SourceOver {
        blend_source_over(target, &source);
    } else {
        blend_special(target, &source, mode);
    }
}

#[inline]
pub(super) fn apply_list_alpha_mask(target: &mut [u8; 4], mask: u8) {
    target[3] = (((u32::from(target[3]) + 1) * (u32::from(mask) + 1) - 1) >> 8) as u8;
}

#[inline]
pub(super) fn blend_source_over(target: &mut [u8; 4], source: &[u8; 4]) {
    let alpha = u32::from(source[3]);
    if alpha == 0 {
        return;
    }
    if alpha == 255 || target[3] == 0 {
        target[..3].copy_from_slice(&source[..3]);
        target[3] = alpha as u8;
        return;
    }
    if target[3] == 255 {
        for (destination, value) in target[..3].iter_mut().zip(&source[..3]) {
            let difference = i32::from(*value) - i32::from(*destination);
            *destination = (i32::from(*destination) + ((difference * alpha as i32) >> 8)) as u8;
        }
        return;
    }

    let destination_alpha = u32::from(target[3]);
    let overlap = (alpha * destination_alpha) >> 8;
    let destination_weight = ((256 - alpha) * destination_alpha) >> 8;
    let source_weight = (((256 - destination_alpha) * alpha) >> 8) + overlap;
    let output_alpha = (source_weight + destination_weight) | 1;
    const RECIPROCAL: [u32; 256] = {
        let mut table = [0; 256];
        let mut alpha = 1;
        while alpha < table.len() {
            table[alpha] = 65536 / alpha as u32;
            alpha += 1;
        }
        table
    };
    let reciprocal = RECIPROCAL[output_alpha as usize];
    for (destination, value) in target[..3].iter_mut().zip(&source[..3]) {
        let sum = u32::from(*value) * source_weight + u32::from(*destination) * destination_weight;
        *destination = ((sum * reciprocal) >> 16).min(255) as u8;
    }
    target[3] = output_alpha as u8;
}

#[inline]
pub(super) fn blend_special(target: &mut [u8; 4], source: &[u8; 4], mode: BlendMode) {
    if source[3] == 0 {
        return;
    }
    let alpha = u32::from(source[3]);
    match mode {
        BlendMode::AddSource => {
            blend_channels(target, source, |src, dst| src * alpha + dst * 255)
        }
        BlendMode::AddDestination => {
            blend_channels(target, source, |src, dst| src * 255 + dst * (255 - alpha))
        }
        BlendMode::Multiply => blend_channels(target, source, |src, dst| src * dst),
        BlendMode::InvertDestination => blend_channels(target, source, |src, dst| src * (255 - dst)),
        BlendMode::AddMultiply => blend_channels(target, source, |src, dst| dst * (src + 255)),
        _ => unreachable!(),
    }
}

#[inline]
fn blend_channels(target: &mut [u8; 4], source: &[u8; 4], numerator: impl Fn(u32, u32) -> u32) {
    for (destination, value) in target.iter_mut().zip(source) {
        *destination = ((numerator(u32::from(*value), u32::from(*destination)) + 127) / 255)
            .min(255) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reciprocal_blend_matches_rounded_division() {
        for source_alpha in 1..255_u8 {
            for destination_alpha in 0..=255_u8 {
                let a = u32::from(source_alpha);
                let b = u32::from(destination_alpha) * (255 - a);
                let output_alpha = a + (b + 127) / 255;
                let denominator = output_alpha * 255;
                for (source, destination) in [(0_u8, 255_u8), (255, 0), (255, 255), (112, 39)] {
                    let numerator = u32::from(source) * a * 255 + u32::from(destination) * b;
                    let expected = ((numerator + denominator / 2) / denominator) as u8;
                    assert_eq!(
                        blend_rgba(Color::rgba(destination, 0, 0, destination_alpha),
                                   Color::rgba(source, 0, 0, source_alpha)).r,
                        expected,
                    );
                }
            }
        }
    }
}
