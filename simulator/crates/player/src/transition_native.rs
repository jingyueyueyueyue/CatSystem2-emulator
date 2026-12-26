//! Type 26..=31 canvas transitions and ordinary 196/197/198/200/203.
//! Sources are borrowed wrapper handles; work pixels and preparation state
//! belong to the transition. No original executable or graphics API is used.
use std::{borrow::Cow, collections::{BTreeMap, VecDeque}, sync::Arc};

use anyhow::{Context, Result, bail};
use cs2_renderer::{FramePixelIdentity, Point, Rect, RgbaFrame};
use cs2_script::{NativeReturn, Vm};

use super::{LoggingHost, native_state_error, read_u32};
use super::plane_native::native_image_offset;

#[path = "transition_state.rs"]
mod checkpoint;
#[path = "transition_messages.rs"]
mod messages;
#[cfg(test)]
#[path = "transition_reference.rs"]
mod reference;

#[derive(Default)]
pub(super) struct TransitionStore {
    tasks: BTreeMap<u32, Transition>,
    queued: BTreeMap<u32, VecDeque<(u32, Vec<u8>)>>,
}

struct Transition {
    kind: u32,
    words: Vec<u32>,
    duration: u32,
    started: u32,
    speed: f32,
    active: bool,
    size: [u32; 2],
    pixels: Arc<Vec<u8>>,
    spare_pixels: Vec<u8>,
    output: Point,
    local: [u32; 2],
    submitted: bool,
    rendered: Option<(Point, RgbaFrame)>,
    rendered_sample: Option<TransitionSample>,
}

struct TransitionSample {
    inputs: [Option<FramePixelIdentity>; 3],
    region: [u32; 4],
    progress: u32,
    source_top_down: [bool; 2],
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MaskBlendWork {
    first: usize,
    second: usize,
    mixed: usize,
}

#[cfg(test)]
thread_local! {
    static MASK_BLEND_WORK: std::cell::Cell<MaskBlendWork> = const { std::cell::Cell::new(MaskBlendWork { first: 0, second: 0, mixed: 0 }) };
}

#[cfg(test)]
fn record_mask_blend(weight: u32) {
    MASK_BLEND_WORK.with(|work| {
        let mut current = work.get();
        match weight {
            0 => current.first += 1,
            256 => current.second += 1,
            _ => current.mixed += 1,
        }
        work.set(current);
    });
}

#[cfg(not(test))]
#[inline(always)]
fn record_mask_blend(_weight: u32) {}

#[cfg(test)]
fn reset_mask_blend_work() {
    MASK_BLEND_WORK.with(|work| work.set(MaskBlendWork::default()));
}

#[cfg(test)]
fn mask_blend_work() -> MaskBlendWork {
    MASK_BLEND_WORK.with(std::cell::Cell::get)
}

impl TransitionSample {
    fn matches(&self, inputs: [Option<&RgbaFrame>; 3], region: [u32; 4], progress: u32,
        source_top_down: [bool; 2]) -> bool {
        self.region == region && self.progress == progress && self.source_top_down == source_top_down
            && self.inputs.iter().zip(inputs).all(|(old, current)| match (old, current) {
                (Some(old), Some(current)) => old.matches(current),
                (None, None) => true,
                _ => false,
            })
    }
}

impl Transition {
    /// Prepare an independent work surface, retaining only rows that the next
    /// full-frame publication leaves unchanged. The prior frame stays valid
    /// until the canvas accepts the completed sample.
    fn replace_work_pixels(&mut self, [x, y, width, height]: [u32; 4]) -> Result<Arc<Vec<u8>>> {
        let mut next = std::mem::take(&mut self.spare_pixels);
        let count = self.pixels.len();
        next.try_reserve_exact(count.saturating_sub(next.len()))?;
        next.resize(count, 0);
        let stride = self.size[0] as usize * 4;
        let top = y as usize * stride;
        let bottom = (y + height) as usize * stride;
        next[..top].copy_from_slice(&self.pixels[..top]);
        next[bottom..].copy_from_slice(&self.pixels[bottom..]);
        let left = x as usize * 4;
        let right = (x + width) as usize * 4;
        if stride != 0 && (left != 0 || right != stride) {
            for (next, current) in next[top..bottom].chunks_exact_mut(stride)
                .zip(self.pixels[top..bottom].chunks_exact(stride)) {
                next[..left].copy_from_slice(&current[..left]);
                next[right..].copy_from_slice(&current[right..]);
            }
        }
        Ok(std::mem::replace(&mut self.pixels, Arc::new(next)))
    }
}

impl LoggingHost<'_> {
    pub(super) fn transition_command_bytes(
        &mut self, target: u32, code: u32, bytes: Option<&[u8]>, output: &mut u32,
    ) -> Result<()> {
        self.apply_transition_command(target, code, bytes, output)
    }

    pub(super) fn transition_native(
        &mut self, index: u32, args: &[u8], vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        let target = read_u32(args, 0)?;
        let Some(kind) = self.scene.scene_nodes.get(&target).map(|node| node.kind) else {
            return if index == 200 {
                Err(native_state_error("native 200 transition query has no receiver"))
            } else { Ok(NativeReturn::Continue) };
        };
        if self.data_services.tasks.message_task_state(target)
            .is_some_and(|(_, deletion, _)| deletion != 0)
        { return Ok(if index == 200 { NativeReturn::Value(0) } else { NativeReturn::Continue }); }
        if index == 196 && !(17..=31).contains(&kind) { return Ok(NativeReturn::Continue); }
        if !matches!(kind, 26..=31) {
            return Err(native_state_error("transition task type needs its independent record/effect"));
        }
        let code = match index {
            196 => prepare_code(kind),
            197 => 263, 198 => 264, 200 => 265, 203 => 267,
            _ => return Err(cs2_script::ScriptError::UnimplementedNativeCall { index }),
        };
        let input = if index == 196 {
            Some(vm.read(read_u32(args, 4)?, record_size(kind))?)
        } else { None };
        let mut output = 0;
        self.apply_transition_command(target, code, input.as_deref(), &mut output)
            .map_err(|error| self.transition_error(target, error))?;
        Ok(if index == 200 { NativeReturn::Value(output) } else { NativeReturn::Continue })
    }

    pub(super) fn dispatch_transition_message(
        &mut self, target: u32, packet: [u32; 4], queued: bool,
        output: &mut u32, vm: Option<&mut Vm>,
    ) -> cs2_script::Result<bool> {
        let Some(kind) = self.scene.scene_nodes.get(&target).map(|node| node.kind) else { return Ok(false); };
        if !matches!(kind, 26..=31) { return Ok(false); }
        let start = self.data_services.ordinary_native_table.as_ref().and_then(|table| table.raster_messages())
            .or_else(|| self.data_services.startup_companion_natives.as_ref().and_then(|companion| companion.raster_messages))
            .map(|messages| messages.start);
        let Some(code) = messages::normalize(packet[1], start) else { return Ok(false); };
        let size = match code {
            280..=284 => record_size(kind),
            266 => replacement_size(kind),
            _ => 0,
        };
        let input = if size != 0 {
            let vm = vm.ok_or_else(|| native_state_error("transition command needs a VM or owned record"))?;
            vm.read(packet[3], size)?
        } else { Vec::new() };
        if queued {
            let queue = self.data_services.transitions.queued.entry(target).or_default();
            if queue.len() >= 4096 { return Err(native_state_error("transition message queue exceeded")); }
            queue.push_back((code, input));
            return Ok(true);
        }
        self.apply_transition_command(target, code, (!input.is_empty()).then_some(input.as_slice()), output)
            .map_err(|error| self.transition_error(target, error))?;
        Ok(true)
    }

    fn apply_transition_command(
        &mut self, target: u32, code: u32, input: Option<&[u8]>, output: &mut u32,
    ) -> Result<()> {
        let kind = self.scene.scene_nodes.get(&target).context("transition task disappeared")?.kind;
        if self.data_services.tasks.message_task_state(target)
            .is_some_and(|(_, deleted, _)| deleted != 0)
        { return Ok(()); }
        let now = self.data_services.tasks.task_clock(target).map_or(0, |clock| clock.elapsed());
        if matches!(code, 280..=284) {
            if code != prepare_code(kind) && !(kind == 28 && code == 280) {
                bail!("transition prepare command does not match its task type");
            }
            self.data_services.transitions.tasks.remove(&target);
            let input = input.context("transition preparation record is absent")?;
            if input.len() < record_size(kind) { bail!("transition preparation record is truncated"); }
            let mut words: Vec<_> = input[..record_size(kind)].chunks_exact(4)
                .map(|word| u32::from_le_bytes(word.try_into().unwrap())).collect();
            // Wipe3/Alpha3 insert a per-mask transition window after the
            // duration. Keep the common image record indices internally.
            if matches!(kind, 30 | 31) {
                let window = words.remove(1);
                words.push(if window == 0 { 1 } else { window });
            }
            let handles: &[usize] = if is_mask_pair(kind) { &[1, 4, 7] } else { &[1, 4] };
            if handles.iter().any(|&index| words[index] == 0) { return Ok(()); }
            let first = self.scene.image_handles.get(&words[1]).context("transition first source is not an image wrapper")?.clone();
            let size = match kind {
                26 | 29 | 30 => {
                    let second = self.scene.image_handles.get(&words[4]).context("wipe second source disappeared")?;
                    [first.width().min(second.width()), first.height().min(second.height())]
                }
                27 => {
                    let second = self.scene.image_handles.get(&words[4]).context("fade second source disappeared")?;
                    let mut size = [words[9], words[10]];
                    for (axis, limit) in [first.width(), first.height()].into_iter().enumerate() {
                        if (size[axis] as i32) < 0 { bail!("negative fade dimensions"); }
                        let first_at = words[2 + axis] as i32;
                        let second_at = words[5 + axis] as i32;
                        let second_limit = if axis == 0 { second.width() } else { second.height() };
                        if first_at < 0 || second_at < 0 || first_at as u32 > limit || second_at as u32 > second_limit {
                            bail!("fade source origin lies outside its image");
                        }
                        size[axis] = size[axis].min(limit - first_at as u32).min(second_limit - second_at as u32);
                    }
                    size
                }
                28 | 31 => [words[7], words[8]],
                _ => unreachable!(),
            };
            let length = (size[0] as usize).checked_mul(size[1] as usize)
                .and_then(|n| n.checked_mul(4)).filter(|&n| n <= 128 * 1024 * 1024)
                .context("transition work surface exceeds 128 MiB")?;
            let mut pixels = Vec::new();
            pixels.try_reserve_exact(length)?;
            pixels.resize(length, 0);
            let mut task = Transition {
                kind, duration: transition_duration(kind, &words), words,
                started: 0, speed: 1., active: false, size, pixels: Arc::new(pixels), spare_pixels: Vec::new(),
                output: Point::default(), local: [0; 2], submitted: false, rendered: None, rendered_sample: None,
            };
            task.output = match kind {
                26 | 29 | 30 => Point::new(task.words[8] as i32, task.words[9] as i32),
                27 => Point::new(task.words[7] as i32, task.words[8] as i32),
                28 | 31 => Point::new(task.words[5] as i32, task.words[6] as i32),
                _ => unreachable!(),
            };
            task.local = match kind {
                26 | 29 | 30 => [task.words[12], task.words[13]],
                28 | 31 => [task.words[10], task.words[11]],
                _ => [0; 2],
            };
            self.prepare_transition_sources(&mut task)?;
            self.data_services.transitions.tasks.insert(target, task);
            return Ok(());
        }
        if code == 265 {
            *output = self.data_services.transitions.tasks.get(&target).map_or(0, |task| u32::from(task.active));
            return Ok(());
        }
        let Some(mut task) = self.data_services.transitions.tasks.remove(&target) else { return Ok(()); };
        let result = (|| -> Result<()> {
            match code {
                263 => {
                    let mode = self.storage.system_config_blocks[2].get(..4)
                        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap())).unwrap_or(0);
                    task.speed = match mode { 1 => 1.5, 2 => 2., 3 => 3., 4 => 4., _ => 1. };
                    task.started = now;
                    task.active = true;
                    task.submitted = false;
                }
                264 | 267 if code == 264 || task.active => {
                    self.sample_transition(&mut task, now, true, false)?;
                    task.active = false;
                }
                266 => {
                    let input = input.context("transition replacement source record is absent")?;
                    let extra = if matches!(task.kind, 30 | 31) { 4 } else { 0 };
                    task.words[1] = read_u32(input, 4 + extra)?;
                    if !is_alpha(task.kind) { task.words[4] = read_u32(input, 16 + extra)?; }
                    if task.kind == 27 {
                        let first = self.scene.image_handles.get(&task.words[1]).context("fade replacement first source missing")?;
                        let second = self.scene.image_handles.get(&task.words[4]).context("fade replacement second source missing")?;
                        if first.dimensions() != second.dimensions() { bail!("fade replacement sources differ in full dimensions"); }
                    }
                }
                267 => {}
                _ => bail!("transition command has no receiver"),
            }
            Ok(())
        })();
        self.data_services.transitions.tasks.insert(target, task);
        result
    }

    fn prepare_transition_sources(&mut self, task: &mut Transition) -> Result<()> {
        let first_handle = task.words[1];
        let first = self.scene.image_handles.get(&first_handle).context("transition first image missing")?.clone();
        let first_top_down = self.is_list_output_wrapper(first_handle);
        validate_region(&first, [task.words[2], task.words[3]], task.size)?;
        if is_alpha(task.kind) || task.kind == 29 {
            let mask_index = if task.kind == 29 { 7 } else { 4 };
            let mask = self.scene.image_handles.get(&task.words[mask_index]).context("wipe mask missing")?;
            validate_local(task, mask)?;
            if task.kind == 29 {
                let second = self.scene.image_handles.get(&task.words[4]).context("wipe2 second image missing")?;
                validate_region(second, [task.words[5], task.words[6]], task.size)?;
            }
            let row_bytes = task.size[0] as usize * 4;
            for row in 0..task.size[1] {
                let source = native_image_offset(&first, task.words[2], task.words[3] + row, first_top_down);
                let target = row as usize * row_bytes;
                Arc::make_mut(&mut task.pixels)[target..target + row_bytes].copy_from_slice(&first.pixels()[source..source + row_bytes]);
            }
            if is_alpha(task.kind) && task.words[9] != 0 {
                for pixel in Arc::make_mut(&mut task.pixels).chunks_exact_mut(4) { pixel[3] = 0; }
            }
            return Ok(());
        }
        let mut first_pixels = Cow::Borrowed(first.pixels());
        let second_handle = task.words[4];
        let second = self.scene.image_handles.get(&second_handle).context("transition second image missing")?.clone();
        let second_top_down = self.is_list_output_wrapper(second_handle);
        validate_region(&second, [task.words[5], task.words[6]], task.size)?;
        if is_mask_pair(task.kind) {
            validate_local(task, self.scene.image_handles.get(&task.words[7]).context("wipe mask missing")?)?;
        }
        let shared = first_handle == second_handle
            || self.data_services.image_wrapper_pixels.get(&first_handle)
                .is_some_and(|pixel| self.data_services.image_wrapper_pixels.get(&second_handle) == Some(pixel));
        let mut second_pixels = Cow::Borrowed(second.pixels());
        let work_pixels = Arc::make_mut(&mut task.pixels);
        for row in 0..task.size[1] {
            for column in 0..task.size[0] {
                let a = native_image_offset(&first, task.words[2] + column, task.words[3] + row, first_top_down);
                let b = native_image_offset(&second, task.words[5] + column, task.words[6] + row, second_top_down);
                let new_pixel: [u8; 4] = if shared { first_pixels[b..b + 4].try_into().unwrap() }
                    else { second_pixels[b..b + 4].try_into().unwrap() };
                if first_pixels[a + 3] == 0 {
                    if first_pixels[a..a + 3] != new_pixel[..3] {
                        first_pixels.to_mut()[a..a + 3].copy_from_slice(&new_pixel[..3]);
                    }
                } else if task.kind == 27 && new_pixel[3] == 0 {
                    let rgb: [u8; 3] = first_pixels[a..a + 3].try_into().unwrap();
                    if new_pixel[..3] != rgb {
                        let pixels = if shared { &mut first_pixels } else { &mut second_pixels };
                        pixels.to_mut()[b..b + 3].copy_from_slice(&rgb);
                    }
                }
                let target = (row as usize * task.size[0] as usize + column as usize) * 4;
                work_pixels[target..target + 4].copy_from_slice(&first_pixels[a..a + 4]);
            }
        }
        if let Cow::Owned(pixels) = first_pixels {
            self.replace_image_wrapper_pixels(first_handle, rebuild(&first, pixels)?)?;
        }
        if let Cow::Owned(pixels) = second_pixels {
            self.replace_image_wrapper_pixels(second_handle, rebuild(&second, pixels)?)?;
        }
        Ok(())
    }

    pub(super) fn advance_transition_task(&mut self, id: u32) -> cs2_script::Result<()> {
        while let Some((code, bytes)) = self.data_services.transitions.queued.get_mut(&id).and_then(VecDeque::pop_front) {
            if let Err(error) = self.apply_transition_command(id, code, (!bytes.is_empty()).then_some(bytes.as_slice()), &mut 0) {
                self.data_services.transitions.queued.entry(id).or_default().push_front((code, bytes));
                return Err(self.transition_error(id, error));
            }
        }
        let Some(mut task) = self.data_services.transitions.tasks.remove(&id) else { return Ok(()); };
        let now = self.data_services.tasks.task_clock(id).map_or(0, |clock| clock.elapsed());
        let result = if task.active { self.sample_transition(&mut task, now, false, true) } else { Ok(()) };
        self.data_services.transitions.tasks.insert(id, task);
        result.map_err(|error| self.transition_error(id, error))
    }

    fn sample_transition(&mut self, task: &mut Transition, now: u32, force: bool, natural: bool) -> Result<()> {
        let elapsed = if force { task.duration } else {
            ((now.wrapping_sub(task.started) as f32 * task.speed).trunc() as u64) as u32
        };
        let ended = elapsed >= task.duration;
        if ended {
            return self.complete_transition(task, natural);
        }
        let first_top_down = self.is_list_output_wrapper(task.words[1]);
        let second_top_down = !is_alpha(task.kind) && self.is_list_output_wrapper(task.words[4]);
        let first = self.scene.image_handles.get(&task.words[1]).context("transition first source was released")?;
        validate_region(first, [task.words[2], task.words[3]], task.size)?;
        let second = if !is_alpha(task.kind) {
            let second = self.scene.image_handles.get(&task.words[4]).context("transition second source was released")?;
            validate_region(second, [task.words[5], task.words[6]], task.size)?;
            Some(second)
        } else { None };
        let mask = if task.kind != 27 {
            Some(self.scene.image_handles.get(&task.words[if is_mask_pair(task.kind) { 7 } else { 4 }])
                .context("transition mask was released")?)
        } else { None };
        let region = if let Some(mask) = mask {
                validate_local(task, mask)?;
                [task.local[0], task.local[1],
                    (task.size[0] - task.local[0]).min(mask.width()),
                    (task.size[1] - task.local[1]).min(mask.height())]
            } else { [0, 0, task.size[0], task.size[1]] };
        let progress = if matches!(task.kind, 30 | 31) { elapsed }
            else { elapsed.wrapping_shl(if matches!(task.kind, 27 | 29) { 8 } else { 9 }) / task.duration };
        let inputs = [Some(first), second, mask];
        let source_top_down = [first_top_down, second_top_down];
        if let Some((at, frame)) = &task.rendered
            && task.rendered_sample.as_ref().is_some_and(|sample| sample.matches(inputs, region, progress, source_top_down))
        {
            self.submit_transition_frame(*at, frame)?;
            task.submitted = true;
            return Ok(());
        }
        task.rendered_sample = None;
        let weights = match task.kind {
            30 | 31 => {
                let duration = (task.words[0] as i32).max(1);
                let window = task.words[if task.kind == 30 { 14 } else { 12 }];
                Some(std::array::from_fn::<_, 256, _>(|blue| soft_mask_weight(duration, window, elapsed, blue as u8)))
            }
            26 | 28 => Some(std::array::from_fn(|blue| mask_weight(progress, blue as u8))),
            _ => None,
        };
        let full_frame = matches!(task.kind, 26 | 27);
        let previous_work = if full_frame && Arc::strong_count(&task.pixels) > 1 {
            Some(task.replace_work_pixels(region)?)
        } else { None };
        let work_pixels = Arc::make_mut(&mut task.pixels);
        let row_bytes = region[2] as usize * 4;
        for row in 0..region[3] {
            let [x, y] = [region[0], region[1] + row];
            let target = (y as usize * task.size[0] as usize + x as usize) * 4;
            let output = &mut work_pixels[target..target + row_bytes];
            let a = native_image_offset(first, task.words[2] + x, task.words[3] + y, first_top_down);
            let first = &first.pixels()[a..a + row_bytes];
            let mask_row = mask.map(|mask| {
                let start = native_image_offset(mask, 0, row, false);
                &mask.pixels()[start..start + row_bytes]
            });
            if let Some(second) = second {
                let b = native_image_offset(second, task.words[5] + x, task.words[6] + y, second_top_down);
                let second = &second.pixels()[b..b + row_bytes];
                if let Some(mask) = mask_row {
                    for (((output, first), second), mask) in output.chunks_exact_mut(4)
                        .zip(first.chunks_exact(4)).zip(second.chunks_exact(4)).zip(mask.chunks_exact(4))
                    {
                        if task.kind == 29 {
                            // Wipe2 selects an entire source pixel. Its mask
                            // threshold is independent of Wipe's soft blend.
                            output.copy_from_slice(if u32::from(mask[2]) >= 256 - progress { second } else { first });
                        } else {
                            let weight = weights.as_ref().map_or_else(|| mask_weight(progress, mask[2]), |weights| weights[mask[2] as usize]);
                            blend_masked_pixel(output, first, second, weight);
                        }
                    }
                } else {
                    blend_crossfade_row(output, first, second, progress.min(256) as u16);
                }
            } else {
                for (column, (output, first)) in output.chunks_exact_mut(4).zip(first.chunks_exact(4)).enumerate() {
                    let weight = mask_row.map_or(256, |mask| weights.as_ref().map_or_else(
                        || mask_weight(progress, mask[column * 4 + 2]), |weights| weights[mask[column * 4 + 2] as usize]));
                    let alpha = ((u32::from(first[3]) * weight) >> 8) as u8;
                    output[3] = if task.words[9] != 0 { alpha } else { !alpha };
                }
            }
        }
        let (at, frame) = if full_frame {
            (task.output, RgbaFrame::from_shared_vec_rgba8(task.size[0], task.size[1], task.pixels.clone())?)
        } else {
            let mut pixels = Vec::with_capacity(region[2] as usize * region[3] as usize * 4);
            for row in 0..region[3] {
                let start = ((region[1] + row) as usize * task.size[0] as usize + region[0] as usize) * 4;
                pixels.extend_from_slice(&task.pixels[start..start + region[2] as usize * 4]);
            }
            (Point::new(task.output.x.wrapping_add(region[0] as i32), task.output.y.wrapping_add(region[1] as i32)),
                RgbaFrame::from_rgba8(region[2], region[3], pixels)?)
        };
        let sample = TransitionSample {
            inputs: inputs.map(|frame| frame.map(RgbaFrame::pixel_identity)), region, progress, source_top_down,
        };
        self.submit_transition_frame(at, &frame)?;
        task.rendered = Some((at, frame));
        if let Some(pixels) = previous_work.and_then(Arc::into_inner) {
            task.spare_pixels = pixels;
        }
        task.rendered_sample = Some(sample);
        task.submitted = true;
        Ok(())
    }

    fn complete_transition(&mut self, task: &mut Transition, natural: bool) -> Result<()> {
        if is_alpha(task.kind) {
            if !natural {
                let first = self.scene.image_handles.get(&task.words[1]).context("alpha wipe source was released")?;
                let mask = self.scene.image_handles.get(&task.words[4]).context("alpha wipe mask was released")?;
                validate_region(first, [task.words[2], task.words[3]], task.size)?;
                validate_local(task, mask)?;
                let top_down = self.is_list_output_wrapper(task.words[1]);
                let width = (task.size[0] - task.local[0]).min(mask.width());
                let height = (task.size[1] - task.local[1]).min(mask.height());
                let work_pixels = Arc::make_mut(&mut task.pixels);
                for row in 0..height {
                    for column in 0..width {
                        let x = task.local[0] + column;
                        let y = task.local[1] + row;
                        let source = native_image_offset(first, task.words[2] + x, task.words[3] + y, top_down);
                        let blue = mask.pixels()[native_image_offset(mask, column, row, false) + 2];
                        let weight = if task.kind == 31 {
                            soft_mask_weight((task.words[0] as i32).max(1), task.words[12], task.duration, blue)
                        } else { mask_weight(512, blue) };
                        let alpha = ((u32::from(first.pixels()[source + 3]) * weight) >> 8) as u8;
                        let target = (y as usize * task.size[0] as usize + x as usize) * 4 + 3;
                        work_pixels[target] = if task.words[9] != 0 { alpha } else { !alpha };
                    }
                }
            }
            // Natural expiry publishes the last sampled alpha work surface.
            // It does not take an additional sample or access borrowed sources.
        } else {
            let second = self.scene.image_handles.get(&task.words[4]).context("transition destination was released")?;
            validate_region(second, [task.words[5], task.words[6]], task.size)?;
            let top_down = self.is_list_output_wrapper(task.words[4]);
            let row_bytes = task.size[0] as usize * 4;
            if Arc::strong_count(&task.pixels) > 1 {
                task.replace_work_pixels([0, 0, task.size[0], task.size[1]])?;
            }
            let work_pixels = Arc::make_mut(&mut task.pixels);
            for row in 0..task.size[1] {
                let source = native_image_offset(second, task.words[5], task.words[6] + row, top_down);
                let target = row as usize * row_bytes;
                work_pixels[target..target + row_bytes].copy_from_slice(&second.pixels()[source..source + row_bytes]);
            }
        }
        task.active = false;
        if natural { task.local = [0; 2]; }
        let at = if !natural && matches!(task.kind, 28..=31) {
            Point::new(task.output.x.wrapping_add(task.local[0] as i32), task.output.y.wrapping_add(task.local[1] as i32))
        } else { task.output };
        let frame = RgbaFrame::from_shared_vec_rgba8(task.size[0], task.size[1], task.pixels.clone())?;
        task.rendered_sample = None;
        self.submit_transition_frame(at, &frame)?;
        task.rendered = Some((at, frame));
        task.submitted = true;
        Ok(())
    }

    fn submit_transition_frame(&mut self, at: Point, frame: &RgbaFrame) -> Result<()> {
        if let Some(canvas) = self.scene.canvas.as_mut() {
            // The canvas planes also sample the part of the VRAM atlas outside the viewport.
            self.data_services.canvas_native.copy_list_rectangle(
                frame, canvas, &mut self.data_services.planes.vram_overflow,
                Rect::new(0, 0, frame.width(), frame.height()), [at.x, at.y],
            )?;
        }
        Ok(())
    }

    fn transition_error(&mut self, id: u32, error: anyhow::Error) -> cs2_script::ScriptError {
        self.observation.events.push(super::LogicEvent {
            frame: self.observation.frame, kind: "transition-error".into(), detail: format!("task={id}: {error}"),
        });
        native_state_error("transition operation failed; see transition-error")
    }
}

pub(super) fn release(store: &mut TransitionStore, id: u32) {
    store.tasks.remove(&id);
    store.queued.remove(&id);
}

fn mask_weight(progress: u32, blue: u8) -> u32 {
    progress.saturating_sub(u32::from(blue)).min(256)
}

fn blend_channel(first: u8, second: u8, weight: u32) -> u8 {
    ((u32::from(first) * (256 - weight) + u32::from(second) * weight) >> 8) as u8
}

fn blend_masked_pixel(output: &mut [u8], first: &[u8], second: &[u8], weight: u32) {
    record_mask_blend(weight);
    match weight {
        0 => output.copy_from_slice(first),
        256 => output.copy_from_slice(second),
        _ => for i in 0..4 {
            output[i] = blend_channel(first[i], second[i], weight);
        },
    }
}

fn blend_crossfade_row(output: &mut [u8], first: &[u8], second: &[u8], weight: u16) {
    if weight == 0 {
        output.copy_from_slice(first);
        return;
    }
    if weight == 256 {
        output.copy_from_slice(second);
        return;
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let offset = {
        let length = output.len() / 16 * 16;
        for ((output, first), second) in output[..length].chunks_exact_mut(16)
            .zip(first[..length].chunks_exact(16)).zip(second[..length].chunks_exact(16))
        {
            // Both targets have these instructions in their baseline ISA.
            // The two products sum to at most 255 * 256, so u16 lanes are exact.
            #[cfg(target_arch = "x86_64")]
            unsafe {
                use std::arch::x86_64::*;

                let a = _mm_loadu_si128(first.as_ptr().cast());
                let b = _mm_loadu_si128(second.as_ptr().cast());
                let zero = _mm_setzero_si128();
                let left = _mm_set1_epi16((256 - weight) as i16);
                let right = _mm_set1_epi16(weight as i16);
                let blend = |a, b| _mm_srli_epi16::<8>(_mm_add_epi16(
                    _mm_mullo_epi16(a, left), _mm_mullo_epi16(b, right),
                ));
                let low = blend(_mm_unpacklo_epi8(a, zero), _mm_unpacklo_epi8(b, zero));
                let high = blend(_mm_unpackhi_epi8(a, zero), _mm_unpackhi_epi8(b, zero));
                _mm_storeu_si128(output.as_mut_ptr().cast(), _mm_packus_epi16(low, high));
            }
            #[cfg(target_arch = "aarch64")]
            unsafe {
                use std::arch::aarch64::*;

                let a = vld1q_u8(first.as_ptr());
                let b = vld1q_u8(second.as_ptr());
                let blend = |a, b| vshrn_n_u16::<8>(vaddq_u16(
                    vmulq_n_u16(vmovl_u8(a), 256 - weight), vmulq_n_u16(vmovl_u8(b), weight),
                ));
                let low = blend(vget_low_u8(a), vget_low_u8(b));
                let high = blend(vget_high_u8(a), vget_high_u8(b));
                vst1q_u8(output.as_mut_ptr(), vcombine_u8(low, high));
            }
        }
        length
    };
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let offset = 0;
    for ((output, &first), &second) in output[offset..].iter_mut()
        .zip(&first[offset..]).zip(&second[offset..])
    {
        *output = blend_channel(first, second, u32::from(weight));
    }
}

fn is_alpha(kind: u32) -> bool { matches!(kind, 28 | 31) }
fn is_mask_pair(kind: u32) -> bool { matches!(kind, 26 | 29 | 30) }
fn prepare_code(kind: u32) -> u32 { match kind { 27 => 281, 28 => 282, 30 => 283, 31 => 284, _ => 280 } }
fn record_size(kind: u32) -> usize { match kind { 26 | 29 => 56, 27 => 44, 28 => 48, 30 => 60, 31 => 52, _ => 0 } }
fn replacement_size(kind: u32) -> usize { match kind { 28 => 8, 30 => 24, 31 => 12, _ => 20 } }
fn transition_duration(kind: u32, words: &[u32]) -> u32 {
    let duration = (words[0] as i32).max(1) as u32;
    if matches!(kind, 30 | 31) { duration.wrapping_add(words[if kind == 30 { 14 } else { 12 }]) } else { duration }
}
fn soft_mask_weight(duration: i32, window: u32, elapsed: u32, blue: u8) -> u32 {
    let start = (duration as u32).wrapping_sub((duration.wrapping_mul(i32::from(blue)) / 255) as u32);
    if elapsed < start { 0 }
    else if elapsed > start.wrapping_add(window) { 256 }
    else { elapsed.wrapping_sub(start).wrapping_shl(8) / window }
}
fn validate_region(image: &RgbaFrame, origin: [u32; 2], size: [u32; 2]) -> Result<()> {
    if origin[0] > image.width() || origin[1] > image.height()
        || size[0] > image.width() - origin[0] || size[1] > image.height() - origin[1]
    { bail!("transition source rectangle exceeds its image"); }
    Ok(())
}
fn validate_local(task: &Transition, _mask: &RgbaFrame) -> Result<()> {
    if task.local[0] > task.size[0] || task.local[1] > task.size[1] {
        bail!("transition local region begins outside the work surface");
    }
    Ok(())
}
fn rebuild(frame: &RgbaFrame, pixels: Vec<u8>) -> Result<RgbaFrame> {
    Ok(RgbaFrame::from_rgba8(frame.width(), frame.height(), pixels)?
        .with_raw_metadata(frame.metadata()).with_hg_attributes(frame.hg_attributes().clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HeadlessPlayer;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn wipe2_native_prepare_hard_threshold_and_immediate_completion() -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-wipe2-{nonce}"));
        std::fs::create_dir(&root)?;
        let player = HeadlessPlayer::open_with_save_root(&root, root.join("save"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            // Transparent source RGB must remain untouched for Wipe2.
            let first = [20, 40, 60, 0].repeat(6);
            let second = [80, 100, 120, 200].repeat(6);
            host.scene.image_handles.insert(101, RgbaFrame::from_rgba8(3, 2, first.clone())?);
            host.scene.image_handles.insert(102, RgbaFrame::from_rgba8(3, 2, second.clone())?);
            host.scene.image_handles.insert(103, RgbaFrame::from_rgba8(2, 1,
                vec![0, 0, 127, 255, 0, 0, 128, 255])?);
            let id = host.create_task_object(29, 0, b"wipe2", b"")?;
            let mut vm = Vm::new();
            vm.load_program(cs2_script::KcsProgram::from_code(&[0x3b], Vec::new(), 64)?, Vec::new())?;
            let record: [u32; 14] = [100, 101, 0, 0, 102, 0, 0, 103, 4, 8, 99, 99, 1, 1];
            let address = vm.allocate_region(&record.map(u32::to_le_bytes).concat())?;
            let args = [id, address].map(u32::to_le_bytes).concat();
            assert_eq!(host.transition_native(196, &args, &mut vm)?, NativeReturn::Continue);
            assert_eq!(host.scene.image_handles[&101].pixels(), first);
            let query = id.to_le_bytes();
            assert_eq!(host.transition_native(200, &query, &mut vm)?, NativeReturn::Value(0));
            host.transition_native(197, &query, &mut vm)?;
            assert_eq!(host.transition_native(200, &query, &mut vm)?, NativeReturn::Value(1));
            let mut task = host.data_services.transitions.tasks.remove(&id).unwrap();
            host.sample_transition(&mut task, 50, false, true)?;
            let (at, frame) = task.rendered.as_ref().unwrap();
            assert_eq!(*at, Point::new(5, 9));
            assert_eq!(frame.dimensions(), (2, 1));
            assert_eq!(frame.pixels(), [20, 40, 60, 0, 80, 100, 120, 200]);
            host.data_services.transitions.tasks.insert(id, task);
            host.transition_native(203, &query, &mut vm)?;
            assert_eq!(host.transition_native(200, &query, &mut vm)?, NativeReturn::Value(0));
            let mut task = host.data_services.transitions.tasks.remove(&id).unwrap();
            let (at, frame) = task.rendered.as_ref().unwrap();
            assert_eq!(*at, Point::new(5, 9));
            assert_eq!(frame.dimensions(), (3, 2));
            assert_eq!(frame.pixels(), second);
            assert_eq!(task.local, [1, 1]);
            // The cached forced frame cannot substitute for natural completion.
            host.sample_transition(&mut task, 100, false, true)?;
            assert_eq!(task.rendered.as_ref().unwrap().0, Point::new(4, 8));
            assert_eq!(task.local, [0, 0]);
            Ok(())
        })
    }

    #[test]
    fn wipe2_queued_prepare_owns_record_and_release_discards_work() -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-wipe2-queue-{nonce}"));
        std::fs::create_dir(&root)?;
        let player = HeadlessPlayer::open_with_save_root(&root, root.join("save"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            host.scene.image_handles.insert(101, RgbaFrame::from_rgba8(1, 1, vec![1, 2, 3, 4])?);
            host.scene.image_handles.insert(102, RgbaFrame::from_rgba8(1, 1, vec![5, 6, 7, 8])?);
            host.scene.image_handles.insert(103, RgbaFrame::from_rgba8(1, 1, vec![0, 0, 255, 255])?);
            let id = host.create_task_object(29, 0, b"wipe2", b"")?;
            let mut vm = Vm::new();
            vm.load_program(cs2_script::KcsProgram::from_code(&[0x3b], Vec::new(), 64)?, Vec::new())?;
            let record: [u32; 14] = [10, 101, 0, 0, 102, 0, 0, 103, 0, 0, 1, 1, 0, 0];
            let bytes = record.map(u32::to_le_bytes).concat();
            let address = vm.allocate_region(&bytes)?;
            assert!(host.dispatch_transition_message(id, [id, 280, 0, address], true, &mut 0, Some(&mut vm))?);
            vm.write(address, &vec![0; bytes.len()])?;
            assert!(host.dispatch_transition_message(id, [id, 263, 0, 0], true, &mut 0, None)?);
            host.advance_transition_task(id)?;
            let task = &host.data_services.transitions.tasks[&id];
            assert!(task.active);
            assert_eq!(task.words[1], 101);
            assert_eq!(task.rendered.as_ref().unwrap().1.pixels(), [1, 2, 3, 4]);
            release(&mut host.data_services.transitions, id);
            assert!(!host.data_services.transitions.tasks.contains_key(&id));
            assert!(!host.data_services.transitions.queued.contains_key(&id));
            Ok(())
        })
    }

    #[test]
    fn soft_wipe_queued_replacement_uses_its_independent_record_offsets() -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-soft-wipe-replace-{nonce}"));
        std::fs::create_dir(&root)?;
        let player = HeadlessPlayer::open_with_save_root(&root, root.join("save"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            for handle in 101..=105 {
                host.scene.image_handles.insert(handle, RgbaFrame::from_rgba8(1, 1, vec![10, 20, 30, 40])?);
            }
            let mut vm = Vm::new();
            vm.load_program(cs2_script::KcsProgram::from_code(&[0x3b], Vec::new(), 64)?, Vec::new())?;
            for kind in [30, 31] {
                let id = host.create_task_object(kind, 0, b"soft wipe", b"")?;
                let mut record: Vec<u32> = if kind == 30 {
                    vec![100, 101, 0, 0, 102, 0, 0, 103, 0, 0, 1, 1, 0, 0]
                } else { vec![100, 101, 0, 0, 103, 0, 0, 1, 1, 1, 0, 0] };
                record.insert(1, 0);
                let bytes: Vec<_> = record.into_iter().flat_map(u32::to_le_bytes).collect();
                host.apply_transition_command(id, prepare_code(kind), Some(&bytes), &mut 0)?;
                assert_eq!(host.data_services.transitions.tasks[&id].duration, 101);
                let replacement: Vec<u32> = if kind == 30 { vec![0, 999, 104, 0, 999, 105] } else { vec![0, 999, 104] };
                let bytes: Vec<_> = replacement.into_iter().flat_map(u32::to_le_bytes).collect();
                assert_eq!(bytes.len(), replacement_size(kind));
                let address = vm.allocate_region(&bytes)?;
                assert!(host.dispatch_transition_message(id, [id, 266, 0, address], true, &mut 0, Some(&mut vm))?);
                let kinds = BTreeMap::from([(id, kind)]);
                let checkpoint = host.data_services.transitions.capture_checkpoint(&kinds, host.scene.image_handles)?;
                host.data_services.transitions = TransitionStore::prepare_checkpoint(&checkpoint, &kinds, host.scene.image_handles)?;
                vm.write(address, &vec![0; bytes.len()])?;
                host.advance_transition_task(id)?;
                assert_eq!(host.data_services.transitions.tasks[&id].words[1], 104);
                if kind == 30 { assert_eq!(host.data_services.transitions.tasks[&id].words[4], 105); }
                release(&mut host.data_services.transitions, id);
            }
            Ok(())
        })
    }

    #[test]
    fn wipe_completes_full_canvas_after_sampling_smaller_mask() -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-wipe-{nonce}"));
        std::fs::create_dir(&root)?;
        let player = HeadlessPlayer::open_with_save_root(&root, root.join("save"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            let first = [20, 40, 60, 64].repeat(6);
            let second = [80, 100, 120, 200].repeat(6);
            host.scene.image_handles.insert(1, RgbaFrame::from_rgba8(3, 2, first.clone())?);
            host.scene.image_handles.insert(2, RgbaFrame::from_rgba8(3, 2, second.clone())?);
            host.scene.image_handles.insert(3, RgbaFrame::from_rgba8(2, 1, vec![0, 0, 0, 255, 0, 0, 128, 255])?);
            let mut task = Transition {
                kind: 26, words: vec![100, 1, 0, 0, 2, 0, 0, 3, 4, 8, 0, 0, 1, 1],
                duration: 100, started: 0, speed: 1., active: true,
                size: [3, 2], pixels: Arc::new(first), spare_pixels: Vec::new(), output: Point::new(4, 8),
                local: [1, 1], submitted: false, rendered: None, rendered_sample: None,
            };

            host.sample_transition(&mut task, 50, false, true)?;
            let (at, frame) = task.rendered.as_ref().unwrap();
            assert_eq!(*at, Point::new(4, 8));
            assert_eq!(frame.dimensions(), (3, 2));
            let mut midpoint = [20, 40, 60, 64].repeat(4);
            midpoint.extend_from_slice(&[80, 100, 120, 200, 50, 70, 90, 132]);
            assert_eq!(frame.pixels(), midpoint);
            assert!(task.active);

            let kinds = BTreeMap::from([(4, 26)]);
            let store = TransitionStore {
                tasks: BTreeMap::from([(4, task)]),
                queued: BTreeMap::from([(4, VecDeque::from([(265, Vec::new())]))]),
            };
            let checkpoint = store.capture_checkpoint(&kinds, host.scene.image_handles)?;
            let mut restored = TransitionStore::prepare_checkpoint(&checkpoint, &kinds, host.scene.image_handles)?;
            assert_eq!(restored.queued, store.queued);
            let mut task = restored.tasks.remove(&4).context("wipe task missing after checkpoint restore")?;
            assert_eq!(task.local, [1, 1]);
            let (at, frame) = task.rendered.as_ref().context("submitted wipe pixels missing after restore")?;
            assert_eq!(*at, Point::new(4, 8));
            assert_eq!(frame.pixels(), midpoint);

            host.sample_transition(&mut task, 100, false, true)?;
            let (at, frame) = task.rendered.as_ref().unwrap();
            assert_eq!(*at, Point::new(4, 8));
            assert_eq!(frame.dimensions(), (3, 2));
            assert_eq!(frame.pixels(), second.as_slice());
            assert_eq!(task.local, [0, 0]);
            assert!(!task.active);
            Ok(())
        })
    }

    #[test]
    fn masked_wipe_copies_exact_endpoints_without_changing_pixels_or_savepoints() -> Result<()> {
        let root = crate::tests::TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&root.0, root.0.join("save"))?;
        player.with_host(|host| {
            let first = [60, 40, 20, 64].repeat(256);
            let second = [120, 100, 80, 200].repeat(256);
            host.scene.image_handles.insert(101, RgbaFrame::from_rgba8(256, 1, first.clone())?);
            host.scene.image_handles.insert(102, RgbaFrame::from_rgba8(256, 1, second.clone())?);
            host.scene.image_handles.insert(103, RgbaFrame::from_rgba8(256, 1,
                (0..=255u8).flat_map(|blue| [0, 0, blue, 255]).collect())?);
            let id = host.create_task_object(26, 0, b"mask work", b"")?;
            let record = [100, 101, 0, 0, 102, 0, 0, 103, 0, 0, 256, 1, 0, 0]
                .into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>();
            host.apply_transition_command(id, 280, Some(&record), &mut 0)?;
            let mut task = host.data_services.transitions.tasks.remove(&id).context("mask work task is absent")?;
            task.active = true;
            let mut total = MaskBlendWork::default();
            for (now, expected_work) in [
                (25, MaskBlendWork { first: 128, second: 0, mixed: 128 }),
                (50, MaskBlendWork { first: 0, second: 1, mixed: 255 }),
                (75, MaskBlendWork { first: 0, second: 129, mixed: 127 }),
            ] {
                reset_mask_blend_work();
                host.sample_transition(&mut task, now, false, true)?;
                let progress = (now << 9) / task.duration;
                let mut expected = Vec::with_capacity(256 * 4);
                for blue in 0..=255u8 {
                    let weight = mask_weight(progress, blue);
                    for channel in 0..4 {
                        let offset = blue as usize * 4 + channel;
                        expected.push(blend_channel(first[offset], second[offset], weight));
                    }
                }
                assert_eq!(task.rendered.as_ref().unwrap().1.pixels(), expected, "elapsed={now}");
                let actual_work = mask_blend_work();
                assert_eq!(actual_work, expected_work, "elapsed={now}");
                total.first += actual_work.first;
                total.second += actual_work.second;
                total.mixed += actual_work.mixed;
            }
            let copied = total.first + total.second;
            assert_eq!((total.first, total.second, total.mixed, copied), (128, 130, 510, 258));
            println!("transition_mask_work pixels=768 endpoint_copies={copied} mixed={} avoided_channel_blends={}", total.mixed, copied * 4);
            let kinds = BTreeMap::from([(id, 26)]);
            let store = TransitionStore { tasks: BTreeMap::from([(id, task)]), queued: BTreeMap::new() };
            let checkpoint = store.capture_checkpoint(&kinds, host.scene.image_handles)?;
            TransitionStore::prepare_checkpoint(&checkpoint, &kinds, host.scene.image_handles)?;
            Ok(())
        })
    }

    #[test]
    fn crossfade_vectors_and_tail_match_scalar_weights() {
        let first: [u8; 52] = std::array::from_fn(|index| (index * 39) as u8);
        let second: [u8; 52] = std::array::from_fn(|index| 255 - (index * 7) as u8);
        let mut output = [0; 52];
        for weight in 0..=256 {
            blend_crossfade_row(&mut output, &first, &second, weight);
            let expected: [u8; 52] = std::array::from_fn(|index| {
                blend_channel(first[index], second[index], u32::from(weight))
            });
            assert_eq!(output, expected);
        }
    }
}
