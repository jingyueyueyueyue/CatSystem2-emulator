//! Focused player implementation; platform adapters depend on the public facade.
use super::*;

impl CstRuntime {
    pub(super) fn new(
        document: CstDocument,
        scene_name: String,
        encoding: ScriptTextEncoding,
        localization: Option<CstlTable>,
    ) -> Self {
        let record = document.inputs.first().map_or(0, |range| range.start);
        Self {
            document,
            scene_name,
            input: 0,
            record,
            waiting: false,
            advance_input_on_resume: false,
            finished: false,
            wait_frames: 0,
            choices: None,
            pending_choice: None,
            pending_scene: None,
            speaker: Vec::new(),
            text: Vec::new(),
            encoding,
            call_stack: Vec::new(),
            strings: BTreeMap::new(),
            language: localization
                .as_ref()
                .and_then(|table| table.languages.first())
                .cloned()
                .unwrap_or_default(),
            localization,
            message_fragment: 0,
        }
    }

    pub(super) fn resume(&mut self) {
        if self.waiting {
            self.waiting = false;
            if let Some(choice) = self.pending_choice.take() {
                if let Some(choices) = self.choices.take() {
                    if let Some(choice) = choices.get(choice) {
                        self.pending_scene = Some(choice.target.clone());
                    }
                }
            }
            if self.advance_input_on_resume {
                self.input = self.input.saturating_add(1);
                self.record = self
                    .document
                    .inputs
                    .get(self.input)
                    .map_or(self.document.records.len(), |range| range.start);
            }
            self.advance_input_on_resume = false;
            self.message_fragment = 0;
        }
    }

    pub(super) fn advance(
        &mut self,
        frame: u64,
        resources: &ResourceIndex,
        shared_values: &mut Vec<u32>,
        images: &mut BTreeMap<(CstImageKind, i32), Vec<CstImageLayer>>,
        events: &mut Vec<LogicEvent>,
    ) -> Result<()> {
        if self.waiting || self.finished {
            return Ok(());
        }
        if self.wait_frames > 0 {
            self.wait_frames -= 1;
            return Ok(());
        }
        loop {
            if let Some(target) = self.pending_scene.take() {
                let target = self.resolve_scene_target(&target, resources)?;
                let bytes = read_entry_with_fallback(resources, &target)?;
                self.document = measure_host_operation(HostPhase::ScriptParse, || CstDocument::parse(&bytes))?;
                self.scene_name = target.clone();
                self.input = 0;
                self.record = self.document.inputs.first().map_or(0, |range| range.start);
                self.finished = false;
                self.speaker.clear();
                self.text.clear();
                events.push(LogicEvent {
                    frame,
                    kind: "cst-choice-transfer".into(),
                    detail: target,
                });
            }
            let Some(range) = self.document.inputs.get(self.input) else {
                if self.restore_call() {
                    continue;
                }
                self.finished = true;
                events.push(LogicEvent {
                    frame,
                    kind: "cst-finished".into(),
                    detail: format!("inputs={}", self.document.inputs.len()),
                });
                return Ok(());
            };
            if self.record >= range.end {
                if self.input + 1 < self.document.inputs.len() {
                    self.waiting = true;
                    self.advance_input_on_resume = true;
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-wait".into(),
                        detail: format!("input={}", self.input),
                    });
                } else {
                    if self.restore_call() {
                        continue;
                    }
                    self.finished = true;
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-finished".into(),
                        detail: format!("inputs={}", self.document.inputs.len()),
                    });
                }
                return Ok(());
            }
            let record = self.document.records[self.record].clone();
            self.record += 1;
            match record.kind {
                0x02 | 0x03 => {
                    self.waiting = true;
                    self.advance_input_on_resume = true;
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-wait".into(),
                        detail: format!("input={} kind={:#04x}", self.input, record.kind),
                    });
                    return Ok(());
                }
                0x20 => {
                    self.text = self.expand_strings(&record.text);
                    self.message_fragment = self.message_fragment.saturating_add(1);
                    let (speaker, text) = self.display_text();
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-message".into(),
                        detail: format!(
                            "speaker={:?} text={:?}",
                            speaker,
                            text
                        ),
                    });
                }
                0x21 => {
                    self.speaker = self.expand_strings(&record.text);
                    let (speaker, _) = self.display_text();
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-speaker".into(),
                        detail: format!(
                            "{:?}",
                            speaker
                        ),
                    });
                }
                0x30 => {
                    let command = self.expand_strings(&record.text);
                    if self.execute_command(
                        &command,
                        resources,
                        shared_values,
                        images,
                        frame,
                        events,
                    )? {
                        continue;
                    }
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-command".into(),
                        detail: self.encoding.decode(&command),
                    });
                }
                0xf0 | 0xf1 => {
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-debug".into(),
                        detail: format!(
                            "kind={:#04x} text={:?}",
                            record.kind,
                            String::from_utf8_lossy(&record.text)
                        ),
                    });
                }
                kind => {
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-record".into(),
                        detail: format!(
                            "kind={kind:#04x} text={:?}",
                            self.encoding.decode(&record.text)
                        ),
                    });
                }
            }
        }
    }

    pub(super) fn display_text(&self) -> (String, String) {
        if let Some(table) = self.bound_display_localization() {
            // A bound row/fragment which is empty or absent stays empty. Only
            // an absent language binding falls back to original scene bytes.
            let speaker = table.message(&self.language, self.input)
                .map_or("", |message| message.name.as_str()).to_owned();
            let text = if self.message_fragment == 0 {
                self.encoding.decode(&self.text)
            } else {
                table.segment(&self.language, self.input, self.message_fragment - 1)
                    .unwrap_or("").to_owned()
            };
            return (speaker, text);
        }
        (
            self.encoding.decode(&self.speaker),
            self.encoding.decode(&self.text),
        )
    }

    pub(super) fn bound_display_localization(&self) -> Option<&CstlTable> {
        self.localization.as_ref().filter(|table|
            table.languages.iter().any(|language| language == &self.language))
    }

    pub(super) fn display_encoding(&self) -> ScriptTextEncoding {
        if self.bound_display_localization().is_some() { ScriptTextEncoding::Utf8 }
        else { self.encoding }
    }

    pub(super) fn execute_command(
        &mut self,
        bytes: &[u8],
        resources: &ResourceIndex,
        shared_values: &mut Vec<u32>,
        images: &mut BTreeMap<(CstImageKind, i32), Vec<CstImageLayer>>,
        frame: u64,
        events: &mut Vec<LogicEvent>,
    ) -> Result<bool> {
        let bytes = trim_ascii(bytes);
        if bytes.starts_with(b"if") {
            if let Some((condition, command)) = split_cst_condition(bytes)? {
                if eval_cst_condition(condition, shared_values)? {
                    return self.execute_command(
                        command,
                        resources,
                        shared_values,
                        images,
                        frame,
                        events,
                    );
                }
                events.push(LogicEvent {
                    frame,
                    kind: "cst-condition".into(),
                    detail: format!("false: {}", self.encoding.decode(condition)),
                });
                return Ok(true);
            }
        }
        if bytes.first() == Some(&b'#') {
            let equal = bytes
                .iter()
                .position(|&byte| byte == b'=')
                .context("CST assignment is missing '='")?;
            let variable = &bytes[..equal];
            let value = &bytes[equal + 1..];
            let index = parse_cst_integer(trim_ascii(variable).get(1..).unwrap_or_default())
                .context("CST assignment has an invalid shared variable index")?;
            if index < 0 || index as usize >= 1_000_000 {
                bail!("CST shared variable index is out of range: {index}");
            }
            let value = parse_cst_integer(trim_ascii(value))
                .context("CST assignment has an invalid integer value")?;
            let index = index as usize;
            if shared_values.len() <= index {
                shared_values.resize(index + 1, 0);
            }
            shared_values[index] = value as u32;
            events.push(LogicEvent {
                frame,
                kind: "cst-assignment".into(),
                detail: format!("#{index}={value}"),
            });
            return Ok(true);
        }
        let command = String::from_utf8_lossy(bytes);
        let mut parts = command.split_ascii_whitespace();
        let head = parts.next().unwrap_or_default();
        match head.to_ascii_lowercase().as_str() {
            "bg" | "cg" | "fg" | "eg" | "fw" | "pl" => {
                let kind = CstImageKind::parse(head).expect("matched CST image command");
                let arguments = parts.collect::<Vec<_>>();
                let Some(bank) = arguments
                    .first()
                    .and_then(|value| value.parse::<i32>().ok())
                else {
                    images.retain(|(image_kind, _), _| *image_kind != kind);
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-image-clear".into(),
                        detail: format!("type={} all", kind.as_str()),
                    });
                    return Ok(true);
                };
                let key = (kind, bank);
                let asset = arguments.get(1).copied().unwrap_or_default();
                if asset.is_empty() || asset == "0" || asset.eq_ignore_ascii_case("clear") {
                    images.remove(&key);
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-image-clear".into(),
                        detail: format!("type={} bank={bank}", kind.as_str()),
                    });
                    return Ok(true);
                }
                if asset.eq_ignore_ascii_case("blend") {
                    let opacity = arguments
                        .get(2)
                        .and_then(|value| parse_cst_integer(value.as_bytes()))
                        .context("CST image blend has an invalid opacity")?
                        .clamp(0, 255) as u8;
                    if let Some(image_layers) = images.get_mut(&key) {
                        for image in image_layers {
                            image.opacity = opacity;
                        }
                    }
                    return Ok(true);
                }
                if kind == CstImageKind::Particle {
                    let previous_position = images
                        .get(&key)
                        .and_then(|layers| layers.first())
                        .map(|image| image.position)
                        .unwrap_or_default();
                    let position = Point::new(
                        parse_cst_position(arguments.get(2).copied(), previous_position.x)?,
                        parse_cst_position(arguments.get(3).copied(), previous_position.y)?,
                    );
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-particle-snapshot".into(),
                        detail: format!(
                            "bank={bank} resource={asset:?} position={position:?} opacity=255 points=0"
                        ),
                    });
                    return Ok(true);
                }
                let previous_position = images
                    .get(&key)
                    .and_then(|layers| layers.first())
                    .map(|image| image.position)
                    .unwrap_or_default();
                let position = Point::new(
                    parse_cst_position(arguments.get(2).copied(), previous_position.x)?,
                    parse_cst_position(arguments.get(3).copied(), previous_position.y)?,
                );
                let (resource_names, image_layers) =
                    load_cst_images(resources, kind, asset, position, self.encoding)?;
                let layer_count = image_layers.len();
                let geometry = image_layers
                    .iter()
                    .map(|image| {
                        format!(
                            "{}x{} canvas={:?} pos={:?} offset={:?} base={:?}",
                            image.image.width(),
                            image.image.height(),
                            image.canvas_size,
                            image.position,
                            image.offset,
                            image.base,
                        )
                    })
                    .collect::<Vec<_>>();
                images.insert(key, image_layers);
                events.push(LogicEvent {
                    frame,
                    kind: "cst-image".into(),
                    detail: format!(
                        "type={} bank={bank} resources={resource_names:?} layers={layer_count} geometry={geometry:?}",
                        kind.as_str(),
                    ),
                });
                return Ok(true);
            }
            "next" | "call" => {
                let target = parts
                    .next()
                    .context("CST scene transfer is missing a target")?;
                let target = self.resolve_scene_target(target, resources)?;
                let bytes = read_entry_with_fallback(resources, &target)
                    .with_context(|| format!("read CST scene target {target}"))?;
                let document = measure_host_operation(HostPhase::ScriptParse, || CstDocument::parse(&bytes))
                    .with_context(|| format!("parse CST scene target {target}"))?;
                if head.eq_ignore_ascii_case("call") {
                    if self.call_stack.len() >= 128 {
                        bail!("CST scene call depth exceeds 128");
                    }
                    self.call_stack.push(CstCallFrame {
                        document: self.document.clone(),
                        scene_name: self.scene_name.clone(),
                        input: self.input,
                        record: self.record,
                        speaker: self.speaker.clone(),
                        text: self.text.clone(),
                        localization: self.localization.clone(),
                        language: self.language.clone(),
                        message_fragment: self.message_fragment,
                    });
                } else {
                    self.call_stack.clear();
                }
                let record = document.inputs.first().map_or(0, |range| range.start);
                self.document = document;
                self.scene_name = target.clone();
                self.localization = load_cstl(resources, &target);
                self.language = self
                    .localization
                    .as_ref()
                    .and_then(|table| table.languages.first())
                    .cloned()
                    .unwrap_or_default();
                self.input = 0;
                self.record = record;
                self.waiting = false;
                self.advance_input_on_resume = false;
                self.finished = false;
                self.speaker.clear();
                self.text.clear();
                self.message_fragment = 0;
                events.push(LogicEvent {
                    frame,
                    kind: "cst-scene-transfer".into(),
                    detail: format!("command={} target={target}", head.to_ascii_lowercase()),
                });
                Ok(true)
            }
            "wait" => {
                let argument = parts.next();
                match argument {
                    Some(value) if value.bytes().all(|byte| byte.is_ascii_digit()) => {
                        self.wait_frames = value
                            .parse::<u32>()
                            .context("invalid CST wait frame count")?;
                        events.push(LogicEvent {
                            frame,
                            kind: "cst-time-wait".into(),
                            detail: format!("frames={}", self.wait_frames),
                        });
                    }
                    Some("key") | None => {
                        self.waiting = true;
                        self.advance_input_on_resume = false;
                        events.push(LogicEvent {
                            frame,
                            kind: "cst-wait".into(),
                            detail: "command=wait key".into(),
                        });
                    }
                    Some(kind) => bail!("unsupported CST wait kind: {kind}"),
                }
                Ok(true)
            }
            "str" | "strn" => {
                let index = parts
                    .next()
                    .and_then(|value| value.parse::<i32>().ok())
                    .context("CST string command has an invalid index")?;
                let value_start = bytes
                    .iter()
                    .enumerate()
                    .filter(|(_, byte)| byte.is_ascii_whitespace())
                    .nth(1)
                    .map(|(index, _)| index + 1)
                    .unwrap_or(bytes.len());
                let value = trim_ascii(&bytes[value_start..]);
                let value = if head.eq_ignore_ascii_case("strn") {
                    parse_cst_integer(value)
                        .context("CST strn value is not an integer")?
                        .to_string()
                        .into_bytes()
                } else {
                    value.to_vec()
                };
                self.strings.insert(index, value.clone());
                events.push(LogicEvent {
                    frame,
                    kind: "cst-string".into(),
                    detail: format!("index={index} value={:?}", self.encoding.decode(&value)),
                });
                Ok(true)
            }
            "fselect" => {
                let interface = parts.next().unwrap_or_default();
                let choices = self.collect_choices(interface, shared_values)?;
                if choices.is_empty() {
                    return Ok(true);
                }
                self.choices = Some(choices.clone());
                self.waiting = true;
                self.advance_input_on_resume = false;
                events.push(LogicEvent {
                    frame,
                    kind: "cst-choices".into(),
                    detail: choices
                        .iter()
                        .map(|choice| format!("{}:{}:{}", choice.id, choice.target, choice.text))
                        .collect::<Vec<_>>()
                        .join("|"),
                });
                Ok(true)
            }
            "return" => {
                if !self.restore_call() {
                    self.finished = true;
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-finished".into(),
                        detail: "return at root scene".into(),
                    });
                } else {
                    events.push(LogicEvent {
                        frame,
                        kind: "cst-return".into(),
                        detail: self.scene_name.clone(),
                    });
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(super) fn resolve_scene_target(&self, target: &str, resources: &ResourceIndex) -> Result<String> {
        let target = target.replace('\\', "/");
        let mut candidates = vec![target.clone()];
        if !Path::new(&target).extension().is_some() {
            candidates.push(format!("{target}.cst"));
        }
        if let Some(parent) = Path::new(&self.scene_name).parent() {
            candidates.push(parent.join(&target).to_string_lossy().replace('\\', "/"));
            if !Path::new(&target).extension().is_some() {
                candidates.push(
                    parent
                        .join(format!("{target}.cst"))
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
        candidates.push(format!("scene/{target}"));
        if !Path::new(&target).extension().is_some() {
            candidates.push(format!("scene/{target}.cst"));
        }
        candidates
            .into_iter()
            .find(|candidate| read_entry_with_fallback(resources, candidate).is_ok())
            .context("CST scene target was not found")
    }

    pub(super) fn restore_call(&mut self) -> bool {
        let Some(frame) = self.call_stack.pop() else {
            return false;
        };
        self.document = frame.document;
        self.scene_name = frame.scene_name;
        self.input = frame.input;
        self.record = frame.record;
        self.speaker = frame.speaker;
        self.text = frame.text;
        self.localization = frame.localization;
        self.language = frame.language;
        self.message_fragment = frame.message_fragment;
        self.waiting = false;
        self.advance_input_on_resume = false;
        self.finished = false;
        true
    }

    pub(super) fn collect_choices(
        &mut self,
        _interface: &str,
        shared_values: &[u32],
    ) -> Result<Vec<CstChoice>> {
        let mut choices = Vec::new();
        let mut cursor = self.record;
        while let Some(record) = self.document.records.get(cursor) {
            if record.kind != 0x30 {
                break;
            }
            if choices.len() + cursor.saturating_sub(self.record) >= 4096 {
                bail!("CST choice rows exceed 4096 records");
            }
            let expanded = self.expand_strings(&record.text);
            let (command, hidden) = match split_cst_condition(&expanded)? {
                Some((condition, command)) => {
                    (command, !eval_cst_condition(condition, shared_values)?)
                }
                None => (expanded.as_slice(), false),
            };
            if hidden {
                cursor += 1;
                continue;
            }
            let (id_bytes, tail) = split_ascii_word(command);
            let Some(id) = parse_cst_integer(id_bytes) else {
                break;
            };
            let (target_bytes, text_bytes) = split_ascii_word(tail);
            if target_bytes.is_empty() || text_bytes.is_empty() {
                break;
            }
            let choice_index = choices.len();
            let target = self.encoding.decode(target_bytes);
            let base_text = self.encoding.decode(trim_ascii(text_bytes));
            let text = self
                .localization
                .as_ref()
                .and_then(|table| {
                    table
                        .option(&self.language, self.document.inputs.len(), choice_index)
                        .filter(|text| !text.is_empty())
                })
                .unwrap_or_else(|| base_text.clone());
            choices.push(CstChoice { id, target, text, source_text: base_text });
            cursor += 1;
        }
        self.record = cursor;
        Ok(choices)
    }

    pub(super) fn expand_strings(&self, input: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(input.len());
        let mut cursor = 0;
        while cursor < input.len() {
            if input[cursor..].starts_with(b"$str") {
                let start = cursor + 4;
                let mut end = start;
                let mut index = 0i32;
                while input.get(end).is_some_and(u8::is_ascii_digit) {
                    index = index
                        .saturating_mul(10)
                        .saturating_add(i32::from(input[end] - b'0'));
                    end += 1;
                }
                if end > start {
                    if let Some(value) = self.strings.get(&index) {
                        output.extend_from_slice(value);
                    } else {
                        output.extend_from_slice(&input[cursor..end]);
                    }
                    cursor = end;
                    continue;
                }
            }
            output.push(input[cursor]);
            cursor += 1;
        }
        output
    }
}
