//! Preserve each transition's work surface and owned message queue. Preparing
//! never prepares sources, samples a transition, submits pixels or reads a clock.
use super::*;
use cs2_runtime::graph_serde::{Deserialize, Serialize};
use cs2_runtime::object_graph::{self as wire, ImageFrameSnapshot};
use crate::image_manager::{capture_frame, restore_frame};

#[derive(Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
struct Task {
    words: Vec<u32>, duration: u32, started: u32, speed: u32, active: bool,
    size: [u32; 2], pixels: Vec<u8>, output: [i32; 2], local: [u32; 2],
    submitted: bool, rendered: Option<([i32; 2], ImageFrameSnapshot)>,
}

#[derive(Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
struct Snapshot {
    version: u32, tasks: BTreeMap<u32, Task>,
    queued: BTreeMap<u32, VecDeque<(u32, Vec<u8>)>>,
}

impl TransitionStore {
    pub(crate) fn capture_checkpoint(&self, kinds: &BTreeMap<u32, u32>,
        images: &BTreeMap<u32, RgbaFrame>) -> Result<Vec<u8>> {
        self.validate_checkpoint(kinds, images)?;
        Ok(wire::encode_component(&Snapshot { version: 1,
            tasks: self.tasks.iter().map(|(&id, t)| (id, Task {
                words: t.words.clone(), duration: t.duration, started: t.started,
                speed: t.speed.to_bits(), active: t.active, size: t.size,
                pixels: t.pixels.as_ref().clone(), output: [t.output.x, t.output.y], local: t.local,
                submitted: t.submitted, rendered: t.rendered.as_ref()
                    .map(|(at, frame)| ([at.x, at.y], capture_frame(frame))),
            })).collect(), queued: self.queued.clone(),
        })?)
    }

    pub(crate) fn prepare_checkpoint(bytes: &[u8], kinds: &BTreeMap<u32, u32>,
        images: &BTreeMap<u32, RgbaFrame>) -> Result<Self> {
        let saved: Snapshot = wire::decode_component(bytes)?;
        if saved.version != 1 || saved.tasks.len() > 1_000_000 || saved.queued.len() > 1_000_000 {
            bail!("unsupported transition checkpoint version or task count");
        }
        let store = Self { tasks: saved.tasks.into_iter().map(|(id, t)| Ok((id, Transition {
            kind: *kinds.get(&id).context("transition checkpoint has no original task")?,
            words: t.words, duration: t.duration, started: t.started,
            speed: f32::from_bits(t.speed), active: t.active, size: t.size, pixels: Arc::new(t.pixels),
            spare_pixels: Vec::new(),
            output: Point::new(t.output[0], t.output[1]), local: t.local, submitted: t.submitted,
            rendered_sample: None,
            rendered: t.rendered.map(|(at, frame)| Ok::<_, anyhow::Error>((
                Point::new(at[0], at[1]), restore_frame(&frame)?))).transpose()?,
        }))).collect::<Result<_>>()?, queued: saved.queued };
        store.validate_checkpoint(kinds, images)?;
        Ok(store)
    }

    fn validate_checkpoint(&self, kinds: &BTreeMap<u32, u32>,
        images: &BTreeMap<u32, RgbaFrame>) -> Result<()> {
        if self.tasks.len() > 1_000_000 || self.queued.len() > 1_000_000 {
            bail!("transition checkpoint exceeds task bounds");
        }
        let mut bytes = 0usize;
        for (&id, task) in &self.tasks {
            if kinds.get(&id) != Some(&task.kind) || !matches!(task.kind, 26..=31)
                || task.words.len() * 4 != record_size(task.kind)
                || task.duration != transition_duration(task.kind, &task.words)
                || matches!(task.kind, 30 | 31) && task.words.last() == Some(&0)
                || ![1.0f32, 1.5, 2.0, 3.0, 4.0].contains(&task.speed)
                || task.submitted && task.rendered.is_none() {
                bail!("transition checkpoint has no matching fade or wipe receiver/work state");
            }
            let output_index = if task.kind != 27 {
                let (mask_index, local_index, output_index) = if is_mask_pair(task.kind) { (7, 12, 8) } else { (4, 10, 5) };
                let mask = images.get(&task.words[mask_index]).context("wipe checkpoint mask wrapper was released")?;
                validate_local(task, mask)?;
                if task.local != [0; 2] && task.local != [task.words[local_index], task.words[local_index + 1]] {
                    bail!("wipe checkpoint local origin differs from its work record");
                }
                if is_alpha(task.kind) && task.size != [task.words[7], task.words[8]] {
                    bail!("alpha wipe checkpoint work region differs from its retained record");
                }
                output_index
            } else {
                if task.local != [0; 2] || task.words[9..11].iter().any(|word| (*word as i32) < 0)
                    || task.size[0] > task.words[9] || task.size[1] > task.words[10] {
                    bail!("fade checkpoint work region differs from its retained record");
                }
                7
            };
            if task.output != Point::new(task.words[output_index] as i32, task.words[output_index + 1] as i32) {
                bail!("transition checkpoint destination differs from its retained record");
            }
            let expected = (task.size[0] as usize).checked_mul(task.size[1] as usize)
                .and_then(|n| n.checked_mul(4)).context("transition checkpoint pixel count overflow")?;
            if expected != task.pixels.len() || expected > wire::MAX_GRAPH_BYTES {
                bail!("transition checkpoint work pixels differ from its exact dimensions");
            }
            let mut sources = vec![(task.words[1], [task.words[2], task.words[3]])];
            if !is_alpha(task.kind) { sources.push((task.words[4], [task.words[5], task.words[6]])); }
            for (handle, origin) in sources {
                let frame = images.get(&handle).context("transition checkpoint source wrapper was released")?;
                validate_region(frame, origin, task.size)?;
            }
            bytes = bytes.checked_add(expected).context("transition checkpoint pixel accounting overflow")?;
            if let Some((at, frame)) = &task.rendered {
                let full = *at == task.output && frame.dimensions() == (task.size[0], task.size[1]);
                let mut partial = false;
                if task.kind != 27 {
                    let (mask_index, local_index) = if is_mask_pair(task.kind) { (7, 12) } else { (4, 10) };
                    let mask = images.get(&task.words[mask_index]).context("wipe checkpoint mask wrapper was released")?;
                    // Sampling may reset the local origin before a canvas
                    // submission fails, leaving the earlier submitted frame.
                    for [x, y] in [[task.words[local_index], task.words[local_index + 1]], [0, 0]] {
                        let region = (task.size[0].saturating_sub(x).min(mask.width()),
                            task.size[1].saturating_sub(y).min(mask.height()));
                        partial |= *at == Point::new(task.output.x.wrapping_add(x as i32), task.output.y.wrapping_add(y as i32))
                            && frame.dimensions() == region;
                        // Alpha wipe and Wipe2 immediate completion submit
                        // the complete work surface at the current local offset.
                        partial |= matches!(task.kind, 28..=31)
                            && *at == Point::new(task.output.x.wrapping_add(x as i32), task.output.y.wrapping_add(y as i32))
                            && frame.dimensions() == (task.size[0], task.size[1]);
                    }
                }
                if !full && !partial {
                    bail!("transition checkpoint rendered frame differs from its actual output dimensions");
                }
                // A failed canvas copy can leave the last submission older
                // than the newly sampled work pixels. Preserve both buffers.
                bytes = bytes.checked_add(frame.pixels().len()).context("transition checkpoint byte overflow")?;
            }
        }
        for (&id, queue) in &self.queued {
            let kind = kinds.get(&id).copied().filter(|kind| matches!(kind, 26..=31))
                .context("transition checkpoint queue lost its fade or wipe receiver")?;
            if queue.len() > 4096 { bail!("transition checkpoint command queue exceeds 4096 entries"); }
            for (code, record) in queue {
                let size = match code { 263..=267 if *code != 266 => 0,
                    266 => replacement_size(kind),
                    280..=284 if *code == match kind { 27 => 281, 28 => 282, 30 => 283, 31 => 284, _ => 280 }
                        || kind == 28 && *code == 280 => record_size(kind),
                    _ => bail!("transition checkpoint contains an unknown queued command"), };
                if record.len() != size { bail!("transition checkpoint queued owned record is truncated"); }
                bytes = bytes.checked_add(record.len()).context("transition checkpoint queue byte overflow")?;
            }
        }
        if bytes > wire::MAX_GRAPH_BYTES { bail!("transition checkpoint exceeds graph byte limit"); }
        Ok(())
    }

    pub(crate) fn validate_draw_checkpoint(&self,
        links: impl Iterator<Item = (u32, u32, u32)>, kinds: &BTreeMap<u32, u32>,
        parents: &BTreeMap<u32, u32>) -> Result<()> {
        for (owner, id, kind) in links {
            if kinds.get(&owner) != Some(&34) || kinds.get(&id) != Some(&kind)
                || parents.get(&id) != Some(&owner) {
                bail!("DRAW checkpoint native transition lost its original FES parent");
            }
            // The native receiver is independently mutable. A later raw
            // prepare/replace/stop may differ from DRAW's retained initial
            // record, or clear its task. Preserve both states, not a replay.
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HeadlessPlayer;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn alpha_wipe() -> Transition {
        Transition {
            kind: 28, words: vec![100, 1, 0, 0, 3, 4, 8, 3, 2, 1, 1, 1],
            duration: 100, started: 0, speed: 1., active: true,
            size: [3, 2], pixels: Arc::new([20, 40, 60, 0].repeat(6)), spare_pixels: Vec::new(),
            output: Point::new(4, 8), local: [1, 1], submitted: false,
            rendered: None, rendered_sample: None,
        }
    }

    fn alpha_images() -> Result<BTreeMap<u32, RgbaFrame>> {
        Ok(BTreeMap::from([
            (1, RgbaFrame::from_rgba8(3, 2, [20, 40, 60, 64].repeat(6))?),
            (3, RgbaFrame::from_rgba8(2, 1, vec![0, 0, 0, 255, 0, 0, 128, 255])?),
        ]))
    }

    #[test]
    fn alpha_wipe_checkpoint_restores_midpoint_and_completion() -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-alpha-wipe-checkpoint-{nonce}"));
        std::fs::create_dir(&root)?;
        let player = HeadlessPlayer::open_with_save_root(&root, root.join("save"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            host.scene.image_handles.extend(alpha_images()?);
            let mut task = alpha_wipe();
            host.sample_transition(&mut task, 50, false, true)?;
            let (at, frame) = task.rendered.as_ref().context("alpha midpoint was not rendered")?;
            assert_eq!(*at, Point::new(5, 9));
            assert_eq!(frame.dimensions(), (2, 1));
            assert_eq!(frame.pixels(), [20, 40, 60, 64, 20, 40, 60, 32]);
            let kinds = BTreeMap::from([(4, 28)]);
            let store = TransitionStore {
                tasks: BTreeMap::from([(4, task)]),
                queued: BTreeMap::from([(4, VecDeque::from([
                    (265, Vec::new()), (266, [0u32, 1].into_iter().flat_map(u32::to_le_bytes).collect()),
                    (280, vec![0; 48]),
                ]))]),
            };
            let bytes = store.capture_checkpoint(&kinds, host.scene.image_handles)?;
            let mut restored = TransitionStore::prepare_checkpoint(&bytes, &kinds, host.scene.image_handles)?;
            assert_eq!(restored.queued, store.queued);
            let mut original = store.tasks.into_values().next().context("original alpha wipe is absent")?;
            let mut task = restored.tasks.remove(&4).context("restored alpha wipe is absent")?;
            assert_eq!(task.local, [1, 1]);
            assert_eq!(task.pixels, original.pixels);
            assert!(task.active);
            assert_eq!(task.rendered.as_ref().unwrap().1.pixels(), original.rendered.as_ref().unwrap().1.pixels());
            let retained_work = task.pixels.clone();
            host.sample_transition(&mut original, 100, false, true)?;
            host.sample_transition(&mut task, 100, false, true)?;
            assert_eq!(task.local, [0, 0]);
            assert!(!task.active);
            assert_eq!(task.pixels, original.pixels);
            assert_eq!(task.pixels, retained_work);
            assert_eq!(task.rendered.as_ref().unwrap().0, Point::new(4, 8));
            assert_eq!(task.rendered.as_ref().unwrap().1.dimensions(), (3, 2));
            assert_eq!(task.rendered.as_ref().unwrap().1.pixels(), original.rendered.as_ref().unwrap().1.pixels());
            restored.tasks.insert(4, task);
            let completed = restored.capture_checkpoint(&kinds, host.scene.image_handles)?;
            TransitionStore::prepare_checkpoint(&completed, &kinds, host.scene.image_handles)?;
            Ok(())
        })
    }

    #[test]
    fn alpha_wipe_checkpoint_rejects_missing_mask_or_wrong_owned_record() -> Result<()> {
        let kinds = BTreeMap::from([(4, 28)]);
        let mut images = alpha_images()?;
        let mut store = TransitionStore { tasks: BTreeMap::from([(4, alpha_wipe())]), queued: BTreeMap::new() };
        store.capture_checkpoint(&kinds, &images)?;
        let mask = images.remove(&3).unwrap();
        assert!(store.capture_checkpoint(&kinds, &images).is_err());
        images.insert(3, mask);
        store.queued.insert(4, VecDeque::from([(266, vec![0; 20])]));
        assert!(store.capture_checkpoint(&kinds, &images).is_err());
        store.queued.insert(4, VecDeque::from([(266, vec![0; 8])]));
        store.capture_checkpoint(&kinds, &images)?;
        store.tasks.get_mut(&4).unwrap().words[7] = 2;
        assert!(store.capture_checkpoint(&kinds, &images).is_err());
        Ok(())
    }

    #[test]
    fn alpha_wipe_checkpoint_preserves_forced_full_work_at_local_offset() -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-alpha-wipe-force-checkpoint-{nonce}"));
        std::fs::create_dir(&root)?;
        let player = HeadlessPlayer::open_with_save_root(&root, root.join("save"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            host.scene.image_handles.extend(alpha_images()?);
            let mut task = alpha_wipe();
            host.sample_transition(&mut task, 50, false, true)?;
            host.sample_transition(&mut task, 50, true, false)?;
            assert!(!task.active);
            assert_eq!(task.local, [1, 1]);
            let (at, frame) = task.rendered.as_ref().context("forced alpha wipe frame is absent")?;
            assert_eq!(*at, Point::new(5, 9));
            assert_eq!(frame.dimensions(), (3, 2));
            assert_eq!(frame.pixels().chunks_exact(4).map(|pixel| pixel[3]).collect::<Vec<_>>(),
                [0, 0, 0, 0, 64, 64]);
            let kinds = BTreeMap::from([(4, 28)]);
            let store = TransitionStore { tasks: BTreeMap::from([(4, task)]), queued: BTreeMap::new() };
            let bytes = store.capture_checkpoint(&kinds, host.scene.image_handles)?;
            let restored = TransitionStore::prepare_checkpoint(&bytes, &kinds, host.scene.image_handles)?;
            let task = &restored.tasks[&4];
            assert_eq!(task.local, [1, 1]);
            assert_eq!(task.rendered.as_ref().unwrap().0, Point::new(5, 9));
            assert_eq!(task.rendered.as_ref().unwrap().1.pixels(), store.tasks[&4].rendered.as_ref().unwrap().1.pixels());
            Ok(())
        })
    }

    #[test]
    fn wipe2_checkpoint_preserves_immediate_completion_at_local_offset() -> Result<()> {
        let kinds = BTreeMap::from([(4, 29)]);
        let mut images = alpha_images()?;
        images.insert(2, RgbaFrame::from_rgba8(3, 2, [80, 100, 120, 200].repeat(6))?);
        let frame = images[&2].clone();
        let task = Transition {
            kind: 29, words: vec![100, 1, 0, 0, 2, 0, 0, 3, 4, 8, 0, 0, 1, 1],
            duration: 100, started: 37, speed: 2., active: false,
            size: [3, 2], pixels: Arc::new(frame.pixels().to_vec()), spare_pixels: Vec::new(), output: Point::new(4, 8),
            local: [1, 1], submitted: true, rendered: Some((Point::new(5, 9), frame)),
            rendered_sample: None,
        };
        let store = TransitionStore {
            tasks: BTreeMap::from([(4, task)]),
            queued: BTreeMap::from([(4, VecDeque::from([(280, vec![0; 56])]))]),
        };
        let bytes = store.capture_checkpoint(&kinds, &images)?;
        let mut restored = TransitionStore::prepare_checkpoint(&bytes, &kinds, &images)?;
        let task = restored.tasks.get_mut(&4).unwrap();
        assert_eq!(task.kind, 29);
        assert_eq!(task.local, [1, 1]);
        assert_eq!(task.started, 37);
        assert_eq!(task.speed, 2.);
        assert!(!task.active);
        let (at, frame) = task.rendered.as_ref().unwrap();
        assert_eq!(*at, Point::new(5, 9));
        assert_eq!(frame.dimensions(), (3, 2));
        assert_eq!(frame.pixels(), images[&2].pixels());
        task.rendered.as_mut().unwrap().0.x += 1;
        assert!(restored.capture_checkpoint(&kinds, &images).is_err());
        Ok(())
    }

    fn soft_wipe(kind: u32, window: u32) -> Transition {
        let mut task = if is_alpha(kind) { alpha_wipe() } else {
            Transition {
                kind, words: vec![100, 1, 0, 0, 2, 0, 0, 3, 4, 8, 0, 0, 1, 1],
                duration: 100, started: 0, speed: 1., active: true,
                size: [3, 2], pixels: Arc::new([20, 40, 60, 64].repeat(6)), spare_pixels: Vec::new(),
                output: Point::new(4, 8), local: [1, 1], submitted: false,
                rendered: None, rendered_sample: None,
            }
        };
        task.kind = kind;
        task.words.push(window);
        task.duration = transition_duration(kind, &task.words);
        task
    }

    #[test]
    fn soft_wipe_checkpoint_resumes_nondefault_window_and_owned_commands() -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-soft-wipe-checkpoint-{nonce}"));
        std::fs::create_dir(&root)?;
        let player = HeadlessPlayer::open_with_save_root(&root, root.join("save"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            host.scene.image_handles.extend(alpha_images()?);
            host.scene.image_handles.insert(2, RgbaFrame::from_rgba8(3, 2, [80, 100, 120, 200].repeat(6))?);
            for kind in [30, 31] {
                let mut task = soft_wipe(kind, 40);
                host.sample_transition(&mut task, 25, false, true)?;
                let kinds = BTreeMap::from([(4, kind)]);
                let store = TransitionStore {
                    tasks: BTreeMap::from([(4, task)]),
                    queued: BTreeMap::from([(4, VecDeque::from([
                        (if kind == 30 { 283 } else { 284 }, vec![0; record_size(kind)]),
                        (266, vec![0; replacement_size(kind)]),
                    ]))]),
                };
                let bytes = store.capture_checkpoint(&kinds, host.scene.image_handles)?;
                let mut restored = TransitionStore::prepare_checkpoint(&bytes, &kinds, host.scene.image_handles)?;
                assert_eq!(restored.queued, store.queued);
                let mut original = store.tasks.into_values().next().unwrap();
                let mut task = restored.tasks.remove(&4).unwrap();
                assert_eq!(task.words.last(), Some(&40));
                assert_eq!(task.duration, 140);
                for now in [75, 140] {
                    host.sample_transition(&mut original, now, false, true)?;
                    host.sample_transition(&mut task, now, false, true)?;
                    assert_eq!(task.pixels, original.pixels);
                    assert_eq!(task.active, original.active);
                    assert_eq!(task.local, original.local);
                    assert_eq!(task.rendered.as_ref().unwrap().0, original.rendered.as_ref().unwrap().0);
                    assert_eq!(task.rendered.as_ref().unwrap().1.pixels(), original.rendered.as_ref().unwrap().1.pixels());
                    assert_eq!(task.active, now < 140);
                }
                restored.tasks.insert(4, task);
                let bytes = restored.capture_checkpoint(&kinds, host.scene.image_handles)?;
                TransitionStore::prepare_checkpoint(&bytes, &kinds, host.scene.image_handles)?;
            }
            Ok(())
        })
    }

    #[test]
    fn soft_wipe_checkpoint_preserves_forced_completion_and_window_validation() -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-soft-wipe-force-checkpoint-{nonce}"));
        std::fs::create_dir(&root)?;
        let player = HeadlessPlayer::open_with_save_root(&root, root.join("save"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            host.scene.image_handles.extend(alpha_images()?);
            host.scene.image_handles.insert(2, RgbaFrame::from_rgba8(3, 2, [80, 100, 120, 200].repeat(6))?);
            for kind in [30, 31] {
                let mut task = soft_wipe(kind, 40);
                host.sample_transition(&mut task, 25, false, true)?;
                host.sample_transition(&mut task, 25, true, false)?;
                assert!(!task.active);
                assert_eq!(task.local, [1, 1]);
                let (at, frame) = task.rendered.as_ref().unwrap();
                assert_eq!(*at, Point::new(5, 9));
                assert_eq!(frame.dimensions(), (3, 2));
                let kinds = BTreeMap::from([(4, kind)]);
                let mut store = TransitionStore { tasks: BTreeMap::from([(4, task)]), queued: BTreeMap::new() };
                let bytes = store.capture_checkpoint(&kinds, host.scene.image_handles)?;
                let restored = TransitionStore::prepare_checkpoint(&bytes, &kinds, host.scene.image_handles)?;
                assert_eq!(restored.tasks[&4].local, [1, 1]);
                assert_eq!(restored.tasks[&4].rendered.as_ref().unwrap().1.pixels(), store.tasks[&4].rendered.as_ref().unwrap().1.pixels());
                store.tasks.get_mut(&4).unwrap().duration = 100;
                assert!(store.capture_checkpoint(&kinds, host.scene.image_handles).is_err());
                *store.tasks.get_mut(&4).unwrap() = soft_wipe(kind, 0);
                assert!(store.capture_checkpoint(&kinds, host.scene.image_handles).is_err());
                *store.tasks.get_mut(&4).unwrap() = soft_wipe(kind, 40);
                store.queued.insert(4, VecDeque::from([(280, vec![0; record_size(kind)])]));
                assert!(store.capture_checkpoint(&kinds, host.scene.image_handles).is_err());
            }
            Ok(())
        })
    }

    #[test]
    fn alpha_wipe_natural_completion_retains_work_after_sources_are_released() -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-alpha-wipe-released-completion-{nonce}"));
        std::fs::create_dir(&root)?;
        let player = HeadlessPlayer::open_with_save_root(&root, root.join("save"));
        std::fs::remove_dir(&root)?;
        let mut player = player?;
        player.with_host(|host| {
            for kind in [28, 31] {
                host.scene.image_handles.extend(alpha_images()?);
                let mut task = if kind == 28 { alpha_wipe() } else { soft_wipe(kind, 40) };
                // An update can jump straight past the duration. Natural
                // completion publishes retained work without sampling alpha
                // again, so the borrowed sources are no longer required.
                let retained_work = task.pixels.clone();
                host.scene.image_handles.remove(&1);
                host.scene.image_handles.remove(&3);
                let after_end = task.duration + 30;
                host.sample_transition(&mut task, after_end, false, true)?;
                assert_eq!(task.pixels, retained_work);
                assert_eq!(task.local, [0, 0]);
                assert!(!task.active);
                let (at, frame) = task.rendered.as_ref().context("naturally completed alpha work was not submitted")?;
                assert_eq!(*at, Point::new(4, 8));
                assert_eq!(frame.dimensions(), (3, 2));
                assert_eq!(frame.pixels(), retained_work.as_slice());
            }
            Ok(())
        })
    }
}
