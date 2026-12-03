//! Focused player implementation; platform adapters depend on the public facade.
use super::*;

impl FesRuntime {
    pub(super) fn new(document: FesDocument) -> Self {
        let section = document
            .sections
            .iter()
            .position(|section| section.header.eq_ignore_ascii_case(b"START"))
            .unwrap_or(0);
        let (media, planes) = parse_fes_media(&document);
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
            media,
            planes,
            animation_random_state: 0,
            focused_object: None,
            event_return: None,
            event_target: None,
            event_bank: None,
        }
    }

    pub(super) fn record_input(&mut self, event: u32, pointer: Option<Point>) {
        let (name, value) = match event {
            2 | 19 => ("_CLICK_L_", -1),
            3 => ("_CLICK_R_", -1),
            4 => ("_CLICK_L_", 0),
            5 => ("_CLICK_R_", 0),
            6 => ("_SCRL_U_", -1),
            7 => ("_SCRL_D_", -1),
            8 => ("_SCRL_P_", -1),
            9 => ("_PAGE_U_", -1),
            10 => ("_PAGE_D_", -1),
            11 => ("_PUSH_UP_", -1),
            12 => ("_PUSH_DOWN_", -1),
            13 => ("_PUSH_LEFT_", -1),
            14 => ("_PUSH_RIGHT_", -1),
            15 => ("_RELEASE_UP_", -1),
            16 => ("_RELEASE_DOWN_", -1),
            17 => ("_RELEASE_LEFT_", -1),
            18 => ("_RELEASE_RIGHT_", -1),
            20 => ("_CLICK_L_", 0),
            21 => ("_TOUCH_", -1),
            _ => return,
        };
        self.named.insert(name.to_string(), value);
        match event {
            19 => self.input_mode = true,
            20 => self.input_mode = false,
            _ => {}
        }
        if matches!(event, 2..=5 | 11..=18) {
            if event == 2
                && let Some(target) = pointer.and_then(|point| self.hit_test_button(point))
            {
                if self.focused_object.as_deref() != Some(target.as_str()) {
                    self.focused_object = Some(target.clone());
                    self.start_object_event("FOCUS");
                    return;
                }
                self.focused_object = Some(target);
            }
            let name = match event {
                2 => "PUSH_L",
                3 => "PUSH_R",
                4 => "RELEASE_L",
                5 => "RELEASE_R",
                11 => "PUSH_UP",
                12 => "PUSH_DOWN",
                13 => "PUSH_LEFT",
                14 => "PUSH_RIGHT",
                15 => "RELEASE_UP",
                16 => "RELEASE_DOWN",
                17 => "RELEASE_LEFT",
                18 => "RELEASE_RIGHT",
                _ => return,
            };
            self.start_object_event(name);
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

    pub(super) fn button_contains(&self, layer: &FesMediaLayer, point: Point) -> bool {
        let Some(image) = layer.image.as_ref() else {
            return false;
        };
        let position = layer.draw_position(&self.planes);
        i64::from(point.x) >= i64::from(position.x)
            && i64::from(point.y) >= i64::from(position.y)
            && i64::from(point.x) < i64::from(position.x) + i64::from(image.width())
            && i64::from(point.y) < i64::from(position.y) + i64::from(image.height())
    }

    pub(super) fn start_object_event(&mut self, event: &str) {
        let Some(target) = self.focused_object.clone() else {
            return;
        };
        if self.event_return.is_some() {
            return;
        }
        let (base, bank) = split_fes_object_bank(&target);
        let header = format!("{base}.{event}");
        let Some(section) = self
            .document
            .sections
            .iter()
            .position(|section| section.header.eq_ignore_ascii_case(header.as_bytes()))
        else {
            return;
        };
        self.event_return = Some((self.section, self.line, self.wait_frames));
        self.event_target = Some(target);
        self.event_bank = Some(bank);
        self.section = section;
        self.line = 0;
        self.wait_frames = 0;
    }

    pub(super) fn finish_input(&mut self) {
        if !self.input_mode && !self.continuous_input {
            self.named.insert("_CLICK_L_".to_string(), 0);
        }
        for name in [
            "_CLICK_R_",
            "_SCRL_U_",
            "_SCRL_D_",
            "_SCRL_P_",
            "_PAGE_U_",
            "_PAGE_D_",
            "_PUSH_UP_",
            "_PUSH_DOWN_",
            "_PUSH_LEFT_",
            "_PUSH_RIGHT_",
            "_RELEASE_UP_",
            "_RELEASE_DOWN_",
            "_RELEASE_LEFT_",
            "_RELEASE_RIGHT_",
            "_TOUCH_",
        ] {
            self.named.insert(name.to_string(), 0);
        }
    }

    pub(super) fn advance(
        &mut self,
        frame: u64,
        resources: &ResourceIndex,
        events: &mut Vec<LogicEvent>,
        nodes: &mut BTreeMap<u32, SceneNode>,
    ) {
        if self.exit_code.is_some() {
            return;
        }
        if self.wait_frames > 0 {
            self.wait_frames -= 1;
            return;
        }
        for _ in 0..256 {
            let Some(section) = self.document.sections.get(self.section) else {
                if let Some((section, line, wait_frames)) = self.event_return.take() {
                    self.section = section;
                    self.line = line;
                    self.wait_frames = wait_frames;
                    self.event_target = None;
                    self.event_bank = None;
                    return;
                }
                self.exit_code = Some(0);
                return;
            };
            let Some(line) = section.lines.get(self.line) else {
                if let Some((section, line, wait_frames)) = self.event_return.take() {
                    self.section = section;
                    self.line = line;
                    self.wait_frames = wait_frames;
                    self.event_target = None;
                    self.event_bank = None;
                    return;
                }
                self.line = 0;
                self.wait_frames = 1;
                return;
            };
            self.line += 1;
            let text = String::from_utf8_lossy(&line.bytes).trim().to_string();
            if text.is_empty() {
                continue;
            }
            let mut parts = text.split_whitespace();
            let command = parts.next().unwrap_or_default();
            match command.to_ascii_lowercase().as_str() {
                "if" => {
                    let condition = text
                        .strip_prefix(command)
                        .map(str::trim)
                        .unwrap_or_default();
                    if !self.eval_condition(condition) {
                        self.skip_to_endif();
                    }
                    continue;
                }
                "endif" => continue,
                "wait" => {
                    self.wait_frames = parts
                        .next()
                        .and_then(|value| value.parse::<u32>().ok())
                        .unwrap_or(1);
                    return;
                }
                "next" => {
                    let target = parts.next().unwrap_or_default().as_bytes();
                    if let Some(index) = self
                        .document
                        .sections
                        .iter()
                        .position(|section| section.header.eq_ignore_ascii_case(target))
                    {
                        self.event_return = None;
                        self.event_target = None;
                        self.event_bank = None;
                        self.section = index;
                        self.line = 0;
                    } else {
                        self.exit_code = Some(-1);
                    }
                    return;
                }
                "exit" => {
                    self.exit_code = Some(
                        parts
                            .next()
                            .and_then(|value| value.parse::<i32>().ok())
                            .unwrap_or(0),
                    );
                    return;
                }
                _ if command.starts_with('$') => {
                    if let Some((name, value)) = text.split_once('=') {
                        let name = name.trim().trim_start_matches('$');
                        if let Ok(value) = value.trim().parse::<i32>() {
                            if let Ok(index) = name.parse::<i32>() {
                                self.values.insert(index, value);
                            }
                        }
                    }
                    continue;
                }
                "@" if self.event_target.is_some() => {
                    if let Some(event_target) = self.event_target.clone() {
                        let target_command = parts.next().unwrap_or_default();
                        let banked_target = format!(
                            "{event_target} {target_command} {}",
                            parts.collect::<Vec<_>>().join(" ")
                        );
                        self.apply_media_command(
                            &event_target,
                            &banked_target,
                            resources,
                            frame,
                            events,
                        );
                    }
                    events.push(LogicEvent {
                        frame,
                        kind: "fes-event-command".into(),
                        detail: text,
                    });
                }
                _ => {
                    let object_name = command
                        .split_once('[')
                        .map(|(name, _)| name)
                        .unwrap_or(command);
                    if command.eq_ignore_ascii_case("automove") {
                        if let Some(target) = parts.next() {
                            self.focused_object = Some(target.to_owned());
                            self.start_object_event("FOCUS");
                        }
                    }
                    self.apply_media_command(command, &text, resources, frame, events);
                    let node_id = 0x4000_0000_u32
                        | object_name.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
                            (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
                        });
                    let node = nodes
                        .entry(node_id)
                        .or_insert_with(|| SceneNode::new(node_id, 0, 0, object_name.to_string()));
                    if text.to_ascii_lowercase().contains("disp 0")
                        || text.to_ascii_lowercase().contains("noact")
                    {
                        node.visible = false;
                    } else if text.to_ascii_lowercase().contains("disp 1")
                        || text.to_ascii_lowercase().contains("enable 1")
                    {
                        node.visible = true;
                        node.initialized = true;
                        if let Some(layer) = self.media.get(command) {
                            if let Some(image) = &layer.image {
                                node.size = [image.width() as f32, image.height() as f32];
                            }
                            node.position[0] = layer.position.x as f32;
                            node.position[1] = layer.position.y as f32;
                            node.color = (u32::from(layer.color.a) << 24)
                                | (u32::from(layer.color.r) << 16)
                                | (u32::from(layer.color.g) << 8)
                                | u32::from(layer.color.b);
                        }
                    }
                    events.push(LogicEvent {
                        frame,
                        kind: "fes-command".into(),
                        detail: text,
                    });
                }
            }
        }
    }

    pub(super) fn apply_media_command(
        &mut self,
        command: &str,
        text: &str,
        resources: &ResourceIndex,
        frame: u64,
        events: &mut Vec<LogicEvent>,
    ) {
        let args = text.split_ascii_whitespace().collect::<Vec<_>>();
        let subcommand = args
            .get(1)
            .copied()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if command.eq_ignore_ascii_case("keywait") {
            self.apply_keywait_command(&args, text, resources, frame, events);
            return;
        }
        if command.eq_ignore_ascii_case("baseimg") {
            let Some(source) = args.get(1) else {
                return;
            };
            for layer in self.media.values_mut() {
                if layer.name == *source {
                    layer.visible = true;
                }
            }
            return;
        }

        if let Some(plane) = self.planes.get_mut(command) {
            match subcommand.as_str() {
                "disp" => {
                    plane.visible = args
                        .get(2)
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(1)
                        != 0;
                }
                "pos" => {
                    let previous = plane.position;
                    plane.position = Point::new(
                        parse_fes_position(args.get(2), previous.x),
                        parse_fes_position(args.get(3), previous.y),
                    );
                }
                "fade" => {
                    plane.visible = true;
                    plane.opacity = args
                        .get(4)
                        .and_then(|value| value.parse::<i32>().ok())
                        .unwrap_or(255)
                        .clamp(0, 255) as u8;
                }
                _ => {}
            }
            events.push(LogicEvent {
                frame,
                kind: "fes-media".into(),
                detail: format!("plane={command} command={subcommand}"),
            });
            return;
        }

        let targets = self
            .media
            .keys()
            .filter(|name| *name == command || name.starts_with(&format!("{command}[")))
            .cloned()
            .collect::<Vec<_>>();
        let has_targets = !targets.is_empty();
        for target in targets {
            let Some(layer) = self.media.get_mut(&target) else {
                continue;
            };
            match subcommand.as_str() {
                "disp" => {
                    layer.visible = args
                        .get(2)
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(1)
                        != 0;
                    if layer.visible && layer.image.is_none() {
                        if layer.file.is_some() {
                            if let Err(error) = load_fes_media_image(layer, resources) {
                                events.push(LogicEvent {
                                    frame,
                                    kind: "fes-media-error".into(),
                                    detail: format!("object={target} {error:#}"),
                                });
                            }
                        } else if layer.color.a != 0 && layer.image.is_none() {
                            let size = layer
                                .clip
                                .map(|clip| [clip.width, clip.height])
                                .unwrap_or([800, 600]);
                            layer.image = solid_frame(size[0], size[1], layer.color);
                        }
                    }
                }
                "setid" => {
                    if let Some(id) = args.get(2).and_then(|value| value.parse::<usize>().ok()) {
                        layer.selected_id = id;
                        layer.image = None;
                        if layer.visible && layer.file.is_some() {
                            if let Err(error) = load_fes_media_image(layer, resources) {
                                events.push(LogicEvent {
                                    frame,
                                    kind: "fes-media-error".into(),
                                    detail: format!("object={target} {error:#}"),
                                });
                            }
                        }
                    }
                }
                "fade" => {
                    layer.opacity = args
                        .get(4)
                        .and_then(|value| value.parse::<i32>().ok())
                        .unwrap_or(255)
                        .clamp(0, 255) as u8;
                    layer.visible = true;
                }
                "pos" => {
                    let previous = layer.position;
                    layer.position = Point::new(
                        parse_fes_position(args.get(2), previous.x),
                        parse_fes_position(args.get(3), previous.y),
                    );
                }
                "enable" => {
                    layer.enabled = args
                        .get(2)
                        .and_then(|value| value.parse::<i32>().ok())
                        .unwrap_or(1)
                        != 0;
                }
                "noact" => {}
                _ => {}
            }
        }
        if has_targets {
            events.push(LogicEvent {
                frame,
                kind: "fes-media".into(),
                detail: format!("object={command} command={subcommand}"),
            });
        }
    }

    pub(super) fn apply_keywait_command(
        &mut self,
        args: &[&str],
        text: &str,
        resources: &ResourceIndex,
        frame: u64,
        events: &mut Vec<LogicEvent>,
    ) {
        let error = |events: &mut Vec<LogicEvent>, detail: String| {
            events.push(LogicEvent {
                frame,
                kind: "fes-media-error".into(),
                detail: format!("object=keywait command={text:?} {detail}"),
            });
        };
        let Some(subcommand) = args.get(1).map(|value| value.to_ascii_lowercase()) else {
            error(events, "missing subcommand".into());
            return;
        };
        let Some(layer) = self.media.get("keywait") else {
            error(events, "object is not defined".into());
            return;
        };

        match subcommand.as_str() {
            "setanm" => {
                if args.len() != 3 || args[2].is_empty() {
                    error(
                        events,
                        "setanm requires exactly one animation resource".into(),
                    );
                    return;
                }
                let Some(image_resource) = layer.file.clone() else {
                    error(events, "setanm has no companion FILE image".into());
                    return;
                };
                match load_fes_animation(resources, args[2], &image_resource) {
                    Ok(animation) => {
                        let display = animation.display();
                        if let Some(layer) = self.media.get_mut("keywait") {
                            layer.animation = Some(animation);
                            layer.animation_display = Some(display);
                            layer.image = None;
                        }
                        events.push(LogicEvent {
                            frame,
                            kind: "fes-media".into(),
                            detail: format!("object=keywait command=setanm resource={:?}", args[2]),
                        });
                    }
                    Err(load_error) => error(events, load_error.to_string()),
                }
            }
            "anm" => {
                if args.len() != 3 {
                    error(events, "anm requires exactly one numeric state".into());
                    return;
                }
                let Ok(value) = args[2].parse::<i32>() else {
                    error(
                        events,
                        format!("anm state is not an integer: {:?}", args[2]),
                    );
                    return;
                };
                let Some(layer) = self.media.get_mut("keywait") else {
                    return;
                };
                let Some(animation) = layer.animation.as_mut() else {
                    error(events, "anm has no loaded animation".into());
                    return;
                };
                animation.playing = i32::from(value != 0);
                events.push(LogicEvent {
                    frame,
                    kind: "fes-media".into(),
                    detail: format!("object=keywait command=anm value={}", animation.playing),
                });
            }
            "disp" => {
                if args.len() != 3 {
                    error(events, "disp requires exactly one numeric state".into());
                    return;
                }
                let Ok(value) = args[2].parse::<i32>() else {
                    error(
                        events,
                        format!("disp state is not an integer: {:?}", args[2]),
                    );
                    return;
                };
                let Some(layer) = self.media.get_mut("keywait") else {
                    return;
                };
                layer.visible = value != 0;
                if layer.visible && layer.image.is_none() {
                    if let Err(load_error) = load_fes_media_image(layer, resources) {
                        error(events, load_error.to_string());
                    }
                }
                events.push(LogicEvent {
                    frame,
                    kind: "fes-media".into(),
                    detail: format!(
                        "object=keywait command=disp value={}",
                        i32::from(layer.visible)
                    ),
                });
            }
            "fade" => {
                if args.len() != 5 {
                    error(
                        events,
                        "fade requires duration, start, and end values".into(),
                    );
                    return;
                }
                let Ok(duration) = args[2].parse::<i32>() else {
                    error(
                        events,
                        format!("fade duration is not an integer: {:?}", args[2]),
                    );
                    return;
                };
                let Ok(from) = args[3].parse::<i32>() else {
                    error(
                        events,
                        format!("fade start is not an integer: {:?}", args[3]),
                    );
                    return;
                };
                let Ok(to) = args[4].parse::<i32>() else {
                    error(events, format!("fade end is not an integer: {:?}", args[4]));
                    return;
                };
                let Some(layer) = self.media.get_mut("keywait") else {
                    return;
                };
                let from = from.clamp(0, 255);
                let to = to.clamp(0, 255);
                layer.fade = Some((duration.max(0), from, to, 0));
                layer.opacity = from as u8;
                layer.visible = true;
                events.push(LogicEvent {
                    frame,
                    kind: "fes-media".into(),
                    detail: format!(
                        "object=keywait command=fade duration={duration} from={from} to={to}"
                    ),
                });
            }
            _ => error(
                events,
                format!("unsupported keywait subcommand {:?}", args[1]),
            ),
        }
    }

    pub(super) fn update_animations(
        &mut self,
        frame: u64,
        budget: usize,
        resources: &ResourceIndex,
        events: &mut Vec<LogicEvent>,
    ) {
        self.update_animations_inner(frame, budget, resources, events, false);
    }

    pub(super) fn update_driver_animations(
        &mut self,
        frame: u64,
        budget: usize,
        resources: &ResourceIndex,
        events: &mut Vec<LogicEvent>,
    ) {
        self.update_animations_inner(frame, budget, resources, events, true);
    }

    pub(super) fn update_animations_inner(
        &mut self,
        frame: u64,
        budget: usize,
        resources: &ResourceIndex,
        events: &mut Vec<LogicEvent>,
        driver_owned: bool,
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
            if driver_owned && matches!(layer.kind.as_str(), "IMAGE" | "BUTTON") {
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

    pub(super) fn eval_condition(&self, condition: &str) -> bool {
        let condition = condition
            .trim()
            .trim_start_matches('(')
            .trim_end_matches(')');
        if let Some((left, right)) = condition.split_once("||") {
            return self.eval_condition(left) || self.eval_condition(right);
        }
        if let Some((left, right)) = condition.split_once("&&") {
            return self.eval_condition(left) && self.eval_condition(right);
        }
        for operator in ["!=", "=="] {
            if let Some((left, right)) = condition.split_once(operator) {
                let left = self.eval_value(left.trim());
                let right = self.eval_value(right.trim());
                return if operator == "==" {
                    left == right
                } else {
                    left != right
                };
            }
        }
        self.eval_value(condition) != 0
    }

    pub(super) fn eval_value(&self, value: &str) -> i32 {
        let value = value.trim().trim_start_matches('(').trim_end_matches(')');
        if value == "@" {
            return self.event_bank.unwrap_or_default();
        }
        if let Some(index) = value.strip_prefix('$').and_then(|value| value.parse().ok()) {
            return *self.values.get(&index).unwrap_or(&0);
        }
        if let Some(value) = self.named.get(value) {
            return *value;
        }
        value.parse::<i32>().unwrap_or(0)
    }

    pub(super) fn skip_to_endif(&mut self) {
        let mut depth = 1usize;
        while let Some(section) = self.document.sections.get(self.section) {
            let Some(line) = section.lines.get(self.line) else {
                self.exit_code = Some(-1);
                return;
            };
            self.line += 1;
            let text = String::from_utf8_lossy(&line.bytes);
            let command = text.split_whitespace().next().unwrap_or_default();
            if command.eq_ignore_ascii_case("if") {
                depth += 1;
            } else if command.eq_ignore_ascii_case("endif") {
                depth -= 1;
                if depth == 0 {
                    return;
                }
            }
        }
        self.exit_code = Some(-1);
    }
}
