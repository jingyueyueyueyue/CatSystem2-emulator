//! Software scaling used by retained mosaic images. Independent recovery
//! from the fixed PE's pixel-format dispatch, not a device-scaling guess.
use anyhow::{Context, Result, bail};
use cs2_renderer::RgbaFrame;

use super::super::check_work;
use super::super::pixels::effect_workers;
use super::RenderSurface;

const ONE: u32 = 1 << 15;

#[derive(Clone, Copy)]
pub(super) enum Profile {
    V401,
    Yukikoi,
}

impl Profile {
    pub(super) fn from_abi(abi: cs2_runtime::engine_identity_quirks::FrameEffectAbi) -> Self {
        match abi {
            cs2_runtime::engine_identity_quirks::FrameEffectAbi::Legacy => Self::V401,
            cs2_runtime::engine_identity_quirks::FrameEffectAbi::Current => Self::Yukikoi,
        }
    }
}

/// Coordinates and arithmetic extents are validated without reading pixels.
/// The legacy CPU implementation remains the deterministic software reference.
#[derive(Clone, Copy)]
struct ResizePlan { mode: u32, steps: [u32; 2], block: u32 }

fn resize_plan(from: [u32; 2], size: [u32; 2], profile: Profile) -> Result<ResizePlan> {
    check_work(size)?;
    if from.contains(&0) || size.contains(&0) { bail!("frame effect resampling has a zero extent"); }
    let mut plan = ResizePlan { mode: 0, steps: [0; 2], block: 0 };
    if from == size { return Ok(plan); }
    if (0..2).any(|axis| u64::from(from[axis]) > u64::from(size[axis]) * 4) {
        let mut maximum = [0; 2];
        for axis in 0..2 {
            match profile {
                Profile::V401 => {
                    // Boundaries are monotonic; the last product proves the
                    // signed arithmetic domain for every sample. The largest
                    // adjacent quotient difference is ceil(source / target).
                    let _ = signed_boundary(size[axis], from[axis], size[axis])?;
                    maximum[axis] = from[axis].div_ceil(size[axis]).max(1);
                    plan.mode = 2;
                }
                Profile::Yukikoi => {
                    let ratio = from[axis] as f32 / size[axis] as f32;
                    let kernel = (ratio.trunc() as u32).max(1);
                    let start = ((size[axis] - 1) as f32 * ratio).trunc() as u32;
                    if start.checked_add(kernel).is_none_or(|end| end > from[axis]) {
                        bail!("current frame effect box sample is outside its source");
                    }
                    maximum[axis] = kernel;
                    plan.steps[axis] = ratio.to_bits();
                    plan.mode = 3;
                }
            }
        }
        let count = maximum[0].checked_mul(maximum[1]).context("frame effect box sample count overflow")?;
        if plan.mode == 2 && count > i32::MAX as u32 { bail!("frame effect box sample count exceeds signed division"); }
    } else {
        if from.iter().any(|&value| value > (i32::MAX as u32 >> 15)) {
            bail!("frame effect resampling source exceeds its signed fixed-point extent");
        }
        for axis in 0..2 {
            plan.steps[axis] = fixed_axis_step(from[axis], size[axis])?;
        }
        plan.mode = 1;
    }
    Ok(plan)
}

fn gpu_resample(source: &RenderSurface, size: [u32; 2], previous: Option<&RenderSurface>,
    plan: ResizePlan) -> Result<Option<RenderSurface>> {
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    {
        use crate::gpu_raster::{Draw, RasterRect, draw_surface};
        let mut output = match previous.map(RenderSurface::try_canvas).transpose()?.flatten() {
            Some(canvas) => canvas.clone(),
            None => {
                let mut canvas = cs2_renderer::Canvas::new(size[0], size[1])?;
                if let Some(previous) = previous {
                    canvas.copy_frame(previous.try_frame()?, &cs2_renderer::ImageDrawOptions::new(cs2_renderer::Point::new(0, 0)))?;
                }
                canvas
            }
        };
        if draw_surface(&mut output, source, RasterRect { origin: [0; 2], size },
            Draw::FrameResample { mode: plan.mode, steps: plan.steps, block: plan.block })
        { return Ok(Some(RenderSurface::from_canvas(output))); }
    }
    #[cfg(not(all(feature = "gpu-raster", any(windows, target_os = "android"))))]
    let _ = (source, size, previous, plan);
    Ok(None)
}

pub(super) fn resize_surface(source: &RenderSurface, size: [u32; 2], previous: Option<&RenderSurface>,
    profile: Profile) -> Result<RenderSurface> {
    let from = [source.width(), source.height()];
    let plan = resize_plan(from, size, profile)?;
    if from == size { return Ok(source.clone()); }
    if previous.is_some_and(|previous| [previous.width(), previous.height()] != size) {
        bail!("frame effect previous resampling target has different dimensions");
    }
    if let Some(output) = gpu_resample(source, size, previous, plan)? { return Ok(output); }
    Ok(resize(source.try_frame()?, size, previous.map(RenderSurface::try_frame).transpose()?, profile)?.into())
}

pub(super) fn expand_surface(source: &RenderSurface, size: [u32; 2], block: u32,
    profile: Profile) -> Result<RenderSurface> {
    check_work(size)?;
    if block == 0 || size.contains(&0) { bail!("hard mosaic expansion has a zero block or destination extent"); }
    let _ = block_axis(source.width(), size[0], block, false)?;
    let _ = block_axis(source.height(), size[1], block, true)?;
    let plan = ResizePlan { mode: 4, steps: [0; 2], block };
    if let Some(output) = gpu_resample(source, size, None, plan)? { return Ok(output); }
    Ok(expand_blocks(source.try_frame()?, size, block, profile)?.into())
}

/// The two reviewed format32 hard-expand receivers share this write order.
/// This is deliberately separate from nearest-neighbour resizing: the
/// vertical middle loop tests block*source_row, not the destination cursor.
pub(super) fn expand_blocks(
    source: &RgbaFrame,
    size: [u32; 2],
    block: u32,
    _profile: Profile,
) -> Result<RgbaFrame> {
    check_work(size)?;
    if block == 0 || size.contains(&0) {
        bail!("hard mosaic expansion has a zero block or destination extent");
    }
    let columns = block_axis(source.width(), size[0], block, false)?;
    let rows = block_axis(source.height(), size[1], block, true)?;
    let mut output = vec![0; size[0] as usize * size[1] as usize * 4];
    let stride = source.width() as usize * 4;
    let workers = effect_workers(size[0], size[1], u64::from(size[0]) * u64::from(size[1]));
    cs2_renderer::draw_pixel_rows(&mut output, size[0] as usize * 4, 0, workers, |row, y| {
        let input = &source.pixels()[rows[y as usize] as usize * stride..][..stride];
        let input = input.as_chunks::<4>().0;
        for (out, &x) in row.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
            let [r, g, b, _] = input[x as usize];
            // Both A8R8G8B8 and X8R8G8B8 format32 branches OR 0xff000000.
            *out = [r, g, b, 255];
        }
    });
    Ok(RgbaFrame::from_rgba8(size[0], size[1], output)?)
}

fn block_axis(source: u32, destination: u32, block: u32, vertical: bool) -> Result<Vec<u32>> {
    if source == 0 {
        bail!("hard mosaic expansion has an empty source");
    }
    let mut samples = vec![0; (block / 2).min(destination) as usize];
    // The source pointer advances once before this loop, even when the
    // source has only one pixel. Never replace its unbacked tail by a clamp.
    for sample in 1..source.saturating_sub(1) {
        let remaining = destination as usize - samples.len();
        if remaining == 0 {
            break;
        }
        let count = if vertical {
            let nominal = sample
                .checked_mul(block)
                .context("hard mosaic row guard overflows its DWORD extent")?;
            block.min(destination.saturating_sub(nominal))
        } else {
            block
        };
        let count = (count as usize).min(remaining);
        samples.resize(samples.len() + count, sample);
        if vertical && count == 0 {
            // Later nominal rows cannot write either; the source pointer
            // still reaches the last source row before the tail loop.
            break;
        }
    }
    if samples.len() < destination as usize {
        let tail = source.saturating_sub(1).max(1);
        if tail >= source {
            bail!("hard mosaic tail reads beyond its retained source extent");
        }
        samples.resize(destination as usize, tail);
    }
    Ok(samples)
}

pub(super) fn resize(
    source: &RgbaFrame,
    size: [u32; 2],
    previous: Option<&RgbaFrame>,
    profile: Profile,
) -> Result<RgbaFrame> {
    check_work(size)?;
    let from = [source.width(), source.height()];
    if from.contains(&0) || size.contains(&0) {
        bail!("frame effect resampling has a zero extent");
    }
    if from == size {
        // Equal dimensions select the format4->4 row-copy receiver.
        return Ok(RgbaFrame::from_rgba8(
            size[0],
            size[1],
            source.pixels().to_vec(),
        )?);
    }
    let length = size[0] as usize * size[1] as usize * 4;
    let mut output = match previous {
        Some(previous) => {
            if [previous.width(), previous.height()] != size {
                bail!("frame effect previous resampling target has different dimensions");
            }
            previous.pixels().to_vec()
        }
        None => vec![0; length],
    };
    // The original dispatcher selects the box path when either source axis
    // exceeds four times its destination. All other unequal sizes share the
    // fixed-point sampler, including mixed-axis resize and enlargement.
    if (0..2).any(|axis| u64::from(from[axis]) > u64::from(size[axis]) * 4) {
        match profile {
            Profile::V401 => box_scale_v401(source, size, &mut output)?,
            Profile::Yukikoi => box_scale_yukikoi(source, size, &mut output)?,
        }
    } else {
        bilinear(source, size, &mut output)?;
    }
    Ok(RgbaFrame::from_rgba8(size[0], size[1], output)?)
}

fn pixel(source: &RgbaFrame, x: u32, y: u32) -> [u8; 4] {
    let at = (y as usize * source.width() as usize + x as usize) * 4;
    source.pixels()[at..at + 4].try_into().unwrap()
}

fn bilinear(source: &RgbaFrame, size: [u32; 2], output: &mut [u8]) -> Result<()> {
    let from = [source.width(), source.height()];
    // Native signed SHL/IDIV must have a positive numerator. Report an
    // unsupported arithmetic extent instead of silently widening its ABI.
    if from.iter().any(|&value| value > (i32::MAX as u32 >> 15)) {
        bail!("frame effect resampling source exceeds its signed fixed-point extent");
    }
    let columns = fixed_axis(from[0], size[0])?;
    let rows = fixed_axis(from[1], size[1])?;
    let stride = from[0] as usize;
    let input = source.pixels().as_chunks::<4>().0;
    let workers = effect_workers(size[0], size[1], u64::from(size[0]) * u64::from(size[1]));
    cs2_renderer::draw_pixel_rows(output, size[0] as usize * 4, 0, workers, |row, y| {
        let (iy, fy) = rows[y as usize];
        let top = &input[iy * stride..][..stride];
        let bottom = (iy + 1 < from[1] as usize).then(|| &input[(iy + 1) * stride..][..stride]);
        for (out, &(ix, fx)) in row.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
            let first = top[ix];
            // The fourth sample deliberately repeats first when either axis
            // reaches its last texel; it is not independently clamped XY.
            let samples = [
                first,
                top.get(ix + 1).copied().unwrap_or(first),
                bottom.map_or(first, |line| line[ix]),
                bottom
                    .and_then(|line| line.get(ix + 1))
                    .copied()
                    .unwrap_or(first),
            ];
            let alpha_sum: u32 = samples.iter().map(|sample| u32::from(sample[3])).sum();
            if alpha_sum == 0 {
                // This leaves the actual retained destination unchanged.
                continue;
            }
            // Every product truncates before the channel sum, then the sum
            // truncates again. A floating interpolation changes low bits.
            let weights = [
                ((ONE - fx) * (ONE - fy)) >> 15,
                (fx * (ONE - fy)) >> 15,
                ((ONE - fx) * fy) >> 15,
                (fx * fy) >> 15,
            ];
            for (channel, dest) in out.iter_mut().enumerate() {
                *dest = if channel == 3 && alpha_sum == 4 * 255 {
                    255
                } else {
                    (samples
                        .iter()
                        .zip(weights)
                        .map(|(sample, weight)| u32::from(sample[channel]) * weight)
                        .sum::<u32>()
                        >> 15) as u8
                };
            }
        }
    });
    Ok(())
}

fn fixed_axis_step(source: u32, destination: u32) -> Result<u32> {
    let step = ((u64::from(source) << 15) / u64::from(destination)) as u32;
    let last = (destination - 1)
        .checked_mul(step)
        .context("frame effect fixed-point sample overflow")?;
    if last >> 15 >= source {
        bail!("frame effect fixed-point sample is outside its source");
    }
    Ok(step)
}

fn fixed_axis(source: u32, destination: u32) -> Result<Vec<(usize, u32)>> {
    let step = fixed_axis_step(source, destination)?;
    Ok((0..destination)
        .map(|i| {
            let sample = i * step;
            ((sample >> 15) as usize, sample & (ONE - 1))
        })
        .collect())
}

fn box_scale_v401(source: &RgbaFrame, size: [u32; 2], output: &mut [u8]) -> Result<()> {
    let from = [source.width(), source.height()];
    let mut top = 0;
    for y in 0..size[1] {
        let bottom = signed_boundary(y + 1, from[1], size[1])?;
        let height = bottom.saturating_sub(top).max(1);
        let mut left = 0;
        for x in 0..size[0] {
            let right = signed_boundary(x + 1, from[0], size[0])?;
            let width = right.saturating_sub(left).max(1);
            let count = width
                .checked_mul(height)
                .filter(|&value| value <= i32::MAX as u32)
                .context("frame effect box sample count exceeds signed division")?;
            if left + width > from[0] || top + height > from[1] {
                bail!("frame effect box sample is outside its source");
            }
            let mut sums = [0u32; 4];
            for sy in top..top + height {
                for sx in left..left + width {
                    for (sum, byte) in sums.iter_mut().zip(pixel(source, sx, sy)) {
                        *sum = sum.wrapping_add(u32::from(byte));
                    }
                }
            }
            let at = (y as usize * size[0] as usize + x as usize) * 4;
            for channel in 0..4 {
                output[at + channel] = ((sums[channel] as i32) / count as i32) as u8;
            }
            left = right;
        }
        top = bottom;
    }
    Ok(())
}

fn signed_boundary(index: u32, source: u32, destination: u32) -> Result<u32> {
    let numerator = index
        .checked_mul(source)
        .filter(|&value| value <= i32::MAX as u32)
        .context("legacy frame effect box boundary exceeds signed arithmetic")?;
    Ok(numerator / destination)
}

fn box_scale_yukikoi(source: &RgbaFrame, size: [u32; 2], output: &mut [u8]) -> Result<()> {
    let from = [source.width(), source.height()];
    // SSE CVTDQ2PS/DIVSS, then CVTTSS2SI: unlike the older receiver,
    // this uses a fixed truncated kernel and separately rounded origins.
    let ratio: [f32; 2] = std::array::from_fn(|axis| from[axis] as f32 / size[axis] as f32);
    let kernel: [u32; 2] = std::array::from_fn(|axis| (ratio[axis].trunc() as u32).max(1));
    let count = kernel[0]
        .checked_mul(kernel[1])
        .context("frame effect box sample count overflow")?;
    for y in 0..size[1] {
        let top = (y as f32 * ratio[1]).trunc() as u32;
        for x in 0..size[0] {
            let left = (x as f32 * ratio[0]).trunc() as u32;
            if left.checked_add(kernel[0]).is_none_or(|end| end > from[0])
                || top.checked_add(kernel[1]).is_none_or(|end| end > from[1])
            {
                bail!("current frame effect box sample is outside its source");
            }
            let mut sums = [0u32; 4];
            for sy in top..top + kernel[1] {
                for sx in left..left + kernel[0] {
                    for (sum, byte) in sums.iter_mut().zip(pixel(source, sx, sy)) {
                        *sum = sum.wrapping_add(u32::from(byte));
                    }
                }
            }
            let at = (y as usize * size[0] as usize + x as usize) * 4;
            for channel in 0..4 {
                // Current software receiver uses unsigned DIV, not IDIV.
                output[at + channel] = (sums[channel] / count) as u8;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scalar execution of the portable shader equations, checked against the
    /// independently recovered scanline/box receivers below. No adapter needed.
    fn shader_resize(source: &RgbaFrame, size: [u32; 2], previous: &RgbaFrame,
        plan: ResizePlan) -> Result<RgbaFrame> {
        let from = [source.width(), source.height()];
        let mut output = previous.pixels().to_vec();
        for y in 0..size[1] { for x in 0..size[0] {
            let point = [x, y];
            let value = match plan.mode {
                0 => pixel(source, x, y),
                1 => {
                    let fixed: [u32; 2] = std::array::from_fn(|i| point[i] * plan.steps[i]);
                    let at = fixed.map(|i| i >> 15);
                    let fraction = fixed.map(|i| i & 32767);
                    let inverse = fraction.map(|i| 32768 - i);
                    let a = pixel(source, at[0], at[1]);
                    let b = if at[0] + 1 < from[0] { pixel(source, at[0] + 1, at[1]) } else { a };
                    let c = if at[1] + 1 < from[1] { pixel(source, at[0], at[1] + 1) } else { a };
                    let d = if (0..2).all(|i| at[i] + 1 < from[i]) { pixel(source, at[0] + 1, at[1] + 1) } else { a };
                    let alpha: u32 = [a, b, c, d].iter().map(|p| u32::from(p[3])).sum();
                    if alpha == 0 { continue; }
                    let weights = [inverse[0] * inverse[1], fraction[0] * inverse[1],
                        inverse[0] * fraction[1], fraction[0] * fraction[1]].map(|i| i >> 15);
                    std::array::from_fn(|i| if i == 3 && alpha == 1020 { 255 }
                        else { ([a, b, c, d].iter().zip(weights).map(|(p, w)| u32::from(p[i]) * w).sum::<u32>() >> 15) as u8 })
                }
                mode => {
                    let start: [u32; 2] = std::array::from_fn(|i| if mode == 2 {
                        point[i] * from[i] / size[i]
                    } else { (point[i] as f32 * f32::from_bits(plan.steps[i])) as u32 });
                    let kernel: [u32; 2] = std::array::from_fn(|i| if mode == 2 {
                        ((point[i] + 1) * from[i] / size[i] - start[i]).max(1)
                    } else { (f32::from_bits(plan.steps[i]) as u32).max(1) });
                    let mut sums = [0u32; 4];
                    for sy in start[1]..start[1] + kernel[1] { for sx in start[0]..start[0] + kernel[0] {
                        for (sum, byte) in sums.iter_mut().zip(pixel(source, sx, sy)) { *sum = sum.wrapping_add(u32::from(byte)); }
                    }}
                    let count = kernel[0] * kernel[1];
                    sums.map(|sum| if mode == 2 { ((sum as i32) / count as i32) as u8 } else { (sum / count) as u8 })
                }
            };
            output[((y * size[0] + x) * 4) as usize..][..4].copy_from_slice(&value);
        }}
        Ok(RgbaFrame::from_rgba8(size[0], size[1], output)?)
    }

    #[test]
    fn retained_gpu_equations_match_the_recovered_cpu_receivers() -> Result<()> {
        let mut modes = std::collections::BTreeSet::new();
        for from in [[2, 2], [9, 7], [33, 17], [17, 33]] {
            let source = RgbaFrame::from_rgba8(from[0], from[1], (0..from[0] * from[1])
                .flat_map(|i| [i as u8, (i * 3) as u8, (i * 7) as u8, [0, 0, 255, 255, 93][i as usize % 5]]).collect())?;
            for profile in [Profile::V401, Profile::Yukikoi] {
                for size in [from, [1, 1], [3, 5], [19, 41], [67, 13]] {
                    let previous = RgbaFrame::from_rgba8(size[0], size[1], [11, 22, 33, 44].repeat((size[0] * size[1]) as usize))?;
                    let reference = resize(&source, size, Some(&previous), profile);
                    match (resize_plan(from, size, profile), reference) {
                        (Ok(plan), Ok(reference)) => {
                            modes.insert(plan.mode);
                            assert_eq!(shader_resize(&source, size, &previous, plan)?.pixels(), reference.pixels(),
                                "source={from:?} destination={size:?} mode={}", plan.mode);
                        }
                        (Err(_), Err(_)) => {},
                        _ => panic!("GPU validation changed the receiver's accepted arithmetic domain"),
                    }
                }
            }
        }
        assert_eq!(modes.into_iter().collect::<Vec<_>>(), [0, 1, 2, 3]);
        Ok(())
    }

    #[test]
    fn analytic_gpu_block_coordinates_match_the_recovered_ordered_receiver() -> Result<()> {
        for source in 1..13u32 {
            for destination in 1..75u32 {
                for block in 1..23u32 {
                    for vertical in [false, true] {
                        let Ok(expected) = block_axis(source, destination, block, vertical) else { continue; };
                        let half = (block / 2).min(destination);
                        let actual: Vec<_> = (0..destination).map(|point| {
                            if point < half { return 0; }
                            let sample = (point - half) / block + 1;
                            if sample < source - 1 {
                                if !vertical { return sample; }
                                let nominal = sample * block;
                                if nominal < destination {
                                    let count = block.min(destination - nominal);
                                    let start = half + (sample - 1) * block;
                                    if point - start < count { return sample; }
                                }
                            }
                            source - 1
                        }).collect();
                        assert_eq!(actual, expected, "source={source} destination={destination} block={block} vertical={vertical}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn retained_surface_scaling_preserves_both_legacy_profiles_and_errors() -> Result<()> {
        let frame = RgbaFrame::from_rgba8(9, 7,
            (0..63u32).flat_map(|i| [i as u8, (i * 3) as u8, (i * 7) as u8, if i % 3 == 0 { 0 } else { 255 }]).collect())?;
        let surface: RenderSurface = frame.clone().into();
        for profile in [Profile::V401, Profile::Yukikoi] {
            for size in [[9, 7], [18, 14], [2, 1], [3, 14]] {
                let expected = resize(&frame, size, None, profile);
                let actual = resize_surface(&surface, size, None, profile);
                match (actual, expected) {
                    (Ok(actual), Ok(expected)) => assert_eq!(actual.try_frame()?.pixels(), expected.pixels()),
                    (Err(_), Err(_)) => {},
                    _ => panic!("surface resize changed the recovered receiver contract"),
                }
            }
        }
        Ok(())
    }

    #[test]
    fn bilinear_keeps_transparent_destination_and_original_edge_samples() -> Result<()> {
        let source = RgbaFrame::from_rgba8(
            2,
            2,
            vec![
                55, 60, 65, 0, 80, 90, 100, 255, 120, 130, 140, 0, 160, 170, 180, 0,
            ],
        )?;
        let previous = RgbaFrame::from_rgba8(4, 4, [11, 22, 33, 44].repeat(16))?;
        let actual = resize(&source, [4, 4], Some(&previous), Profile::V401)?;
        let at = |x: usize, y: usize| &actual.pixels()[(y * 4 + x) * 4..][..4];
        assert_eq!(at(1, 1), [103, 112, 121, 63]);
        assert_eq!(at(3, 1), [100, 110, 120, 191]);
        assert_eq!(at(1, 3), [11, 22, 33, 44]);
        Ok(())
    }

    #[test]
    fn large_hard_mosaic_uses_original_block_axes_and_opaque_alpha() -> Result<()> {
        let source = RgbaFrame::from_rgba8(
            3,
            3,
            (0..9).flat_map(|i| [i, i + 10, i + 20, i + 30]).collect(),
        )?;
        let actual = expand_blocks(&source, [1024, 640], 512, Profile::Yukikoi)?;
        let at = |x: usize, y: usize| &actual.pixels()[(y * 1024 + x) * 4..][..4];
        assert_eq!(at(255, 255), [0, 10, 20, 255]);
        assert_eq!(at(256, 256), [4, 14, 24, 255]);
        assert_eq!(at(767, 383), [4, 14, 24, 255]);
        assert_eq!(at(768, 384), [8, 18, 28, 255]);
        Ok(())
    }
}
