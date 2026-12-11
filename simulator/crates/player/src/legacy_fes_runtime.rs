//! Shared FES media state, button hits, and driver-side animations.
use super::*;

impl FesRuntime {
    pub(super) fn new(document: FesDocument) -> Self {
        let (media, planes) = parse_fes_media(&document);
        let mut runtime = Self::from_driver_document(document.into());
        runtime.media = media;
        runtime.planes = planes;
        runtime
    }

    pub(super) fn from_driver_document(document: std::sync::Arc<FesDocument>) -> Self {
        let section = document
            .sections
            .iter()
            .position(|section| section.header.eq_ignore_ascii_case(b"START"))
            .unwrap_or(0);
        Self {
            driver: None,
            document,
            section,
            line: 0,
            wait_frames: 0,
            exit_code: None,
            values: BTreeMap::new(),
            named: BTreeMap::new(),
            input_mode: false,
            continuous_input: false,
            media: BTreeMap::new(),
            planes: BTreeMap::new(),
            animation_random_state: 0,
            focused_object: None,
            event_return: None,
            event_target: None,
            event_bank: None,
        }
    }

    pub(super) fn hit_test_button(&self, point: Point) -> Option<String> {
        if let Some(focused) = self.focused_object.as_deref()
            && let Some(layer) = self.media.get(focused)
            && layer.kind == "BUTTON"
            && layer.visible
            && layer.enabled
            && self.button_contains(layer, point)
        {
            return Some(focused.to_owned());
        }
        self.media
            .values()
            .filter(|layer| layer.kind == "BUTTON" && layer.visible && layer.enabled)
            .filter_map(|layer| {
                let image = layer.image.as_ref()?;
                let plane = layer.plane.as_ref().and_then(|name| self.planes.get(name));
                if plane.is_some_and(|plane| {
                    !plane.visible
                        || point.x < plane.position.x
                        || point.y < plane.position.y
                        || i64::from(point.x)
                            >= i64::from(plane.position.x) + i64::from(plane.size[0])
                        || i64::from(point.y)
                            >= i64::from(plane.position.y) + i64::from(plane.size[1])
                }) {
                    return None;
                }
                let _ = image;
                self.button_contains(layer, point)
                    .then(|| (layer.priority, layer.name.clone()))
            })
            .max_by_key(|(priority, _)| *priority)
            .map(|(_, name)| name)
    }

    fn button_contains(&self, layer: &FesMediaLayer, point: Point) -> bool {
        let Some(image) = layer.image.as_ref() else {
            return false;
        };
        let position = layer.draw_position(&self.planes);
        i64::from(point.x) >= i64::from(position.x)
            && i64::from(point.y) >= i64::from(position.y)
            && i64::from(point.x) < i64::from(position.x) + i64::from(image.width())
            && i64::from(point.y) < i64::from(position.y) + i64::from(image.height())
    }

    pub(super) fn update_driver_animations(
        &mut self,
        frame: u64,
        budget: usize,
        resources: &ResourceIndex,
        events: &mut Vec<LogicEvent>,
    ) {
        let now = frame.min(u64::from(u32::MAX)) as u32;
        let random_state = &mut self.animation_random_state;
        for layer in self.media.values_mut() {
            if let Some((duration, from, to, elapsed)) = layer.fade {
                let elapsed = elapsed.saturating_add(1);
                if duration <= 0 {
                    layer.opacity = to.clamp(0, 255) as u8;
                    layer.fade = None;
                } else {
                    let progress = (elapsed as f32 / duration as f32).clamp(0.0, 1.0);
                    let value = from as f32 + (to - from) as f32 * progress;
                    layer.opacity = value.round().clamp(0.0, 255.0) as u8;
                    layer.fade = (elapsed < duration).then_some((duration, from, to, elapsed));
                }
            }
            // Driver IMAGE/BUTTON timelines run in the object stage. Their
            // fades still advance here, exactly once per completed tick.
            if matches!(layer.kind.as_str(), "IMAGE" | "BUTTON") {
                continue;
            }
            let Some(animation) = layer.animation.as_mut() else {
                continue;
            };
            let mut random = || {
                *random_state = random_state
                    .wrapping_mul(1_664_525)
                    .wrapping_add(1_013_904_223);
                *random_state
            };
            match animation.update_with_random(now, budget, false, &mut random) {
                Ok(_) => {
                    layer.animation_display = Some(animation.display());
                    if layer.source.has_raw_source() {
                        continue;
                    }
                    if animation.frame_change().is_some() {
                        layer.image = None;
                    }
                    if layer.visible && layer.image.is_none() {
                        if let Err(error) = load_fes_media_image(layer, resources) {
                            events.push(LogicEvent {
                                frame,
                                kind: "fes-media-error".into(),
                                detail: format!("object={} animation frame: {error}", layer.name),
                            });
                        }
                    }
                }
                Err(error) => events.push(LogicEvent {
                    frame,
                    kind: "fes-media-error".into(),
                    detail: format!("object={} animation update: {error}", layer.name),
                }),
            }
        }
    }
}
