//! Focused player implementation; platform adapters depend on the public facade.
use super::*;

pub(super) fn native_play_looped(count: u32) -> bool {
    count == 0
}

pub(super) fn should_resume_playback(state: &SoundChannelState) -> bool {
    state.paused && state.handle.is_some()
}

pub(super) fn parse_fes_media(
    document: &FesDocument,
) -> (
    BTreeMap<String, FesMediaLayer>,
    BTreeMap<String, FesPlaneLayer>,
) {
    let mut declarations = BTreeMap::new();
    for section in &document.sections {
        if !section.header.eq_ignore_ascii_case(b"DEFINE") {
            continue;
        }
        for line in &section.lines {
            let text = String::from_utf8_lossy(&line.bytes);
            let mut parts = text.split_ascii_whitespace();
            let Some(kind) = parts.next() else {
                continue;
            };
            let Some(declaration) = parts.next() else {
                continue;
            };
            let (name, count) = declaration
                .strip_suffix(']')
                .and_then(|value| value.rsplit_once('['))
                .and_then(|(name, count)| count.parse::<usize>().ok().map(|count| (name, count)))
                .unwrap_or((declaration, 1));
            for index in 0..count {
                let object_name = if count == 1 {
                    name.to_owned()
                } else {
                    format!("{name}[{index}]")
                };
                declarations.insert(object_name, kind.to_ascii_uppercase());
            }
        }
    }

    let mut media = BTreeMap::new();
    let mut planes = BTreeMap::new();
    for (name, kind) in &declarations {
        if matches!(kind.as_str(), "PLANE" | "CPLANE") {
            planes.insert(name.clone(), FesPlaneLayer::default());
        } else {
            media.insert(
                name.clone(),
                FesMediaLayer {
                    navigation: Default::default(),
                    metadata: Default::default(),
                    motion: None,
                    name: name.clone(),
                    kind: kind.clone(),
                    file: None,
                    source: Default::default(),
                    frame_ids: Vec::new(),
                    selected_id: 0,
                    plane: None,
                    position: Point::default(),
                    priority: 0,
                    clip: None,
                    color: Color::TRANSPARENT,
                    visible: false,
                    enabled: true,
                    opacity: 255,
                    image: None,
                    image_offset: [0; 2],
                    image_base: [0; 2],
                    animation: None,
                    animation_request: Default::default(),
                    animation_display: None,
                    fade: None,
                },
            );
        }
    }

    for section in &document.sections {
        let Some(columns) = section.header.strip_prefix(b"OBJECT ").map(|bytes| {
            String::from_utf8_lossy(bytes)
                .split_ascii_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        }) else {
            continue;
        };
        if columns.is_empty() {
            continue;
        }
        for line in &section.lines {
            let text = String::from_utf8_lossy(&line.bytes);
            let mut values = text.split_ascii_whitespace();
            let Some(name) = values.next() else {
                continue;
            };
            if !declarations.contains_key(name) {
                continue;
            }
            let fields = columns
                .iter()
                .zip(values)
                .map(|(key, value)| (key.as_str(), value))
                .collect::<BTreeMap<_, _>>();
            if let Some(plane) = planes.get_mut(name) {
                if let Some(size) = fields.get("SIZE").and_then(|value| parse_fes_pair(value)) {
                    plane.size = [size[0].max(0) as u32, size[1].max(0) as u32];
                }
                if let Some(vram) = fields.get("VRAM").and_then(|value| parse_fes_pair(value)) {
                    plane.vram = vram;
                }
                plane.visible = fields
                    .get("DISP")
                    .and_then(|value| value.parse::<i32>().ok())
                    .is_some_and(|value| value != 0);
            }
            if let Some(layer) = media.get_mut(name) {
                if let Some(file) = fields.get("FILE") {
                    layer.file = Some((*file).to_owned());
                }
                if let Some(plane) = fields.get("PL") {
                    layer.plane = Some((*plane).to_owned());
                }
                if let Some(position) = fields.get("POS").and_then(|value| parse_fes_pair(value)) {
                    layer.position = Point::new(position[0], position[1]);
                }
                if let Some(size) = fields.get("SIZE").and_then(|value| parse_fes_pair(value)) {
                    layer.clip = Some(Rect::new(
                        0,
                        0,
                        size[0].max(0) as u32,
                        size[1].max(0) as u32,
                    ));
                    layer.navigation.set_size(size);
                }
                if let Some(priority) = fields.get("PRI").and_then(|value| value.parse().ok()) {
                    layer.priority = priority;
                }
                if let Some(color) = fields.get("COLOR").and_then(|value| parse_fes_color(value)) {
                    layer.color = color;
                }
                if let Some(display) = fields
                    .get("DISP")
                    .and_then(|value| value.parse::<i32>().ok())
                {
                    layer.visible = display != 0;
                }
                if let Some(enabled) = fields
                    .get("ENABLE")
                    .and_then(|value| value.parse::<i32>().ok())
                {
                    layer.enabled = enabled != 0;
                }
                if let Some(ids) = fields
                    .iter()
                    .filter_map(|(key, value)| {
                        key.strip_prefix("ID.")
                            .and_then(|index| index.parse::<usize>().ok())
                            .and_then(|index| value.parse::<u32>().ok().map(|id| (index, id)))
                    })
                    .max_by_key(|(index, _)| *index)
                {
                    layer.frame_ids.resize(ids.0 + 1, 0);
                    for (key, value) in &fields {
                        if let Some(index) = key
                            .strip_prefix("ID.")
                            .and_then(|index| index.parse::<usize>().ok())
                        {
                            if let Ok(id) = value.parse::<u32>() {
                                if let Some(frame_id) = layer.frame_ids.get_mut(index) {
                                    *frame_id = id;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    (media, planes)
}

pub(super) fn parse_fes_pair(value: &str) -> Option<[i32; 2]> {
    let (left, right) = value.split_once(',')?;
    Some([left.parse().ok()?, right.parse().ok()?])
}

pub(super) fn parse_fes_color(value: &str) -> Option<Color> {
    let value = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))?;
    let value = u32::from_str_radix(value, 16).ok()?;
    Some(Color::rgba(
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
        (value >> 24) as u8,
    ))
}

pub(super) fn parse_fes_position(value: Option<&&str>, previous: i32) -> i32 {
    let Some(value) = value else {
        return 0;
    };
    if *value == "@" {
        return previous;
    }
    if let Some((base, delta)) = value.split_once('+') {
        if base == "@" {
            return previous.saturating_add(delta.parse::<i32>().unwrap_or(0));
        }
    }
    if let Some((base, delta)) = value.split_once('-') {
        if base == "@" {
            return previous.saturating_sub(delta.parse::<i32>().unwrap_or(0));
        }
    }
    value.parse().unwrap_or(0)
}

pub(super) fn split_fes_object_bank(value: &str) -> (&str, i32) {
    let Some((name, suffix)) = value.rsplit_once('[') else {
        return (value, 0);
    };
    let Some(bank) = suffix
        .strip_suffix(']')
        .and_then(|value| value.parse().ok())
    else {
        return (value, 0);
    };
    (name, bank)
}

pub(super) fn solid_frame(width: u32, height: u32, color: Color) -> Option<RgbaFrame> {
    if width == 0 || height == 0 {
        return None;
    }
    let pixel_count = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(pixel_count.checked_mul(4)?).ok()?;
    pixels.resize(pixel_count.checked_mul(4)?, 0);
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.copy_from_slice(&[color.r, color.g, color.b, color.a]);
    }
    RgbaFrame::from_rgba8(width, height, pixels).ok()
}

pub(super) fn load_fes_hg_image(
    resources: &ResourceIndex,
    resource: &str,
    frame_id: u32,
) -> Result<(RgbaFrame, [i32; 2], [i32; 2])> {
    fes_image_cache::load(resources, resource, frame_id)
}

pub(super) fn load_fes_media_image(layer: &mut FesMediaLayer, resources: &ResourceIndex) -> Result<()> {
    let frame_id = layer
        .animation_display
        .filter(|display| display.frame_id >= 0)
        .map(|display| display.frame_id as u32)
        .or_else(|| layer.frame_ids.get(layer.selected_id).copied())
        .unwrap_or(layer.selected_id as u32);
    load_fes_media_frame(layer, resources, frame_id)
}

pub(super) fn load_fes_media_frame(
    layer: &mut FesMediaLayer,
    resources: &ResourceIndex,
    frame_id: u32,
) -> Result<()> {
    let resource = layer
        .file
        .as_deref()
        .context("FES image has no FILE resource")?;
    let (image, offset, base) = load_fes_hg_image(resources, resource, frame_id)?;
    let size = layer.clip.map(|clip| [clip.width as i32, clip.height as i32])
        .unwrap_or([image.width() as i32, image.height() as i32]);
    layer.navigation.set_size(size);
    layer.image = Some(image);
    layer.image_offset = offset;
    layer.image_base = base;
    Ok(())
}

pub(super) fn read_fes_media_asset(
    resources: &ResourceIndex,
    resource: &str,
    extension: &str,
) -> Result<(String, Vec<u8>)> {
    let resource = resource.replace('\\', "/");
    let suffix = format!(".{extension}");
    let candidates = if resource.to_ascii_lowercase().ends_with(&suffix) {
        vec![resource.clone()]
    } else {
        let mut candidates = vec![
            format!("system/image/{resource}{suffix}"),
            format!("image/{resource}{suffix}"),
            format!("{resource}{suffix}"),
        ];
        if extension.eq_ignore_ascii_case("hg3") {
            candidates.push(format!("{resource}.hg2"));
        }
        candidates
    };
    let mut errors = Vec::new();
    for candidate in candidates {
        match read_entry_with_fallback(resources, &candidate) {
            Ok(bytes) => return Ok((candidate, bytes)),
            Err(error) => errors.push(format!("{candidate}: {error}")),
        }
    }
    bail!(
        "FES {extension} resource {resource:?} was not found ({})",
        errors.join("; ")
    )
}

pub(super) fn load_fes_animation(
    resources: &ResourceIndex,
    animation_resource: &str,
    image_resource: &str,
) -> Result<ImageAnimation> {
    let (_, animation_bytes) = read_fes_media_asset(resources, animation_resource, "anm")?;
    let parsed_animation = AnmFile::parse(&animation_bytes).context("parse FES ANM animation")?;
    let max_image_id = read_fes_media_asset(resources, image_resource, "hg3")
        .ok()
        .and_then(|(_, bytes)| HgFile::parse(&bytes).ok())
        .and_then(|file| file.frames.iter().map(|frame| frame.id).max())
        .or_else(|| {
            parsed_animation
                .instructions
                .iter()
                .filter(|instruction| instruction.opcode == 0)
                .map(|instruction| instruction.operands[0].value)
                .max()
        })
        .unwrap_or(0);
    let mut animation = ImageAnimation::default();
    animation
        .load(&animation_bytes, max_image_id)
        .context("initialize FES image animation")?;
    animation.reset_time_on_update = true;
    Ok(animation)
}

pub(super) fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

pub(super) fn parse_cst_integer(bytes: &[u8]) -> Option<i32> {
    let bytes = trim_ascii(bytes);
    let text = std::str::from_utf8(bytes).ok()?;
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok().map(|value| value as i32)
    } else {
        text.parse().ok()
    }
}

pub(super) fn split_ascii_word(bytes: &[u8]) -> (&[u8], &[u8]) {
    let bytes = trim_ascii(bytes);
    let end = bytes
        .iter()
        .position(u8::is_ascii_whitespace)
        .unwrap_or(bytes.len());
    (&bytes[..end], trim_ascii(&bytes[end..]))
}

pub(super) fn split_cst_condition(bytes: &[u8]) -> Result<Option<(&[u8], &[u8])>> {
    if !bytes.starts_with(b"if") || !bytes.get(2).is_some_and(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let rest = trim_ascii(&bytes[2..]);
    if rest.first() != Some(&b'(') {
        bail!("CST if command is missing '('");
    }
    let mut depth = 0usize;
    for (index, byte) in rest.iter().copied().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(Some((&rest[1..index], trim_ascii(&rest[index + 1..]))));
                }
            }
            _ => {}
        }
    }
    bail!("CST if command is missing ')'");
}

pub(super) fn eval_cst_condition(expression: &[u8], shared_values: &[u32]) -> Result<bool> {
    let expression = trim_ascii(expression);
    if let Some((left, right)) = split_cst_operator(expression, b"||") {
        return Ok(
            eval_cst_condition(left, shared_values)? || eval_cst_condition(right, shared_values)?
        );
    }
    if let Some((left, right)) = split_cst_operator(expression, b"&&") {
        return Ok(
            eval_cst_condition(left, shared_values)? && eval_cst_condition(right, shared_values)?
        );
    }
    for operator in [b"==".as_slice(), b"!="] {
        if let Some((left, right)) = split_cst_operator(expression, operator) {
            let equal =
                eval_cst_value(left, shared_values)? == eval_cst_value(right, shared_values)?;
            return Ok(if operator == b"==" { equal } else { !equal });
        }
    }
    for operator in [b">=".as_slice(), b"<=", b">", b"<"] {
        if let Some((left, right)) = split_cst_operator(expression, operator) {
            let left = eval_cst_value(left, shared_values)?;
            let right = eval_cst_value(right, shared_values)?;
            return Ok(match operator {
                b">=" => left >= right,
                b"<=" => left <= right,
                b">" => left > right,
                _ => left < right,
            });
        }
    }
    Ok(eval_cst_value(expression, shared_values)? != 0)
}

pub(super) fn eval_cst_value(expression: &[u8], shared_values: &[u32]) -> Result<i32> {
    let expression = trim_ascii(expression);
    if expression.starts_with(b"#") {
        let index = parse_cst_integer(&expression[1..])
            .context("CST condition has an invalid shared variable index")?;
        if index < 0 {
            bail!("CST condition shared variable index is negative");
        }
        return Ok(shared_values.get(index as usize).copied().unwrap_or(0) as i32);
    }
    parse_cst_integer(expression).context("unsupported CST condition expression")
}

pub(super) fn split_cst_operator<'a>(expression: &'a [u8], operator: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let mut depth = 0usize;
    let mut index = 0usize;
    while index + operator.len() <= expression.len() {
        match expression[index] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && expression[index..].starts_with(operator) => {
                return Some((
                    trim_ascii(&expression[..index]),
                    trim_ascii(&expression[index + operator.len()..]),
                ));
            }
            _ => {}
        }
        index += 1;
    }
    None
}

pub(super) fn is_binary_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("exe") || extension.eq_ignore_ascii_case("dll")
        })
}

pub(super) fn select_host_executable(scan: &GameScan) -> Option<String> {
    scan.resources
        .files()
        .iter()
        .filter(|file| {
            file.relative_path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        })
        .filter_map(|file| {
            let name = file
                .relative_path
                .file_name()?
                .to_string_lossy()
                .to_ascii_lowercase();
            let excluded = [
                "uninst",
                "install",
                "setup",
                "boot",
                "tool",
                "patch",
                "boxloader",
                "msquestion",
                "edpsf",
                "start.exe",
                "launcher",
                "fes.exe",
                "wsd.exe",
                "pcmtag.exe",
                "ztpack.exe",
                "stview.exe",
            ];
            if excluded.iter().any(|needle| name.contains(needle)) {
                return None;
            }
            let preferred = if matches!(
                name.as_str(),
                "cs2.exe" | "cs2_open.exe" | "nekoparavol3.exe"
            ) {
                3
            } else if name.contains("grisaia") || name.contains("hatsumira") {
                2
            } else {
                1
            };
            Some((
                preferred,
                file.size,
                file.relative_path.to_string_lossy().replace('\\', "/"),
            ))
        })
        .max_by_key(|(preferred, size, path)| (*preferred, *size, path.clone()))
        .map(|(_, _, path)| path)
}

pub(super) fn resource_extension(name: &str) -> Option<&str> {
    // Archive entries use either separator even on Android.
    let filename = name.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next()?;
    Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| !extension.is_empty())
}

pub(super) fn read_pe_summary(path: &Path) -> std::result::Result<PeSummary, String> {
    let bytes = fs::read(path).map_err(|error| format!("read PE: {error}"))?;
    let read_u16 = |offset: usize| {
        bytes
            .get(offset..offset.checked_add(2)?)
            .map(|value| u16::from_le_bytes([value[0], value[1]]))
    };
    let read_u32 = |offset: usize| {
        bytes
            .get(offset..offset.checked_add(4)?)
            .map(|value| u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
    };
    if bytes.get(..2) != Some(b"MZ") {
        return Err("missing DOS signature".to_string());
    }
    let pe_offset = read_u32(0x3c).ok_or_else(|| "truncated DOS header".to_string())? as usize;
    if bytes.get(pe_offset..pe_offset.saturating_add(4)) != Some(b"PE\0\0") {
        return Err("missing PE signature".to_string());
    }
    let machine = read_u16(pe_offset + 4).ok_or_else(|| "truncated PE header".to_string())?;
    let section_count =
        read_u16(pe_offset + 6).ok_or_else(|| "truncated PE section count".to_string())?;
    let optional_size = read_u16(pe_offset + 20)
        .ok_or_else(|| "truncated PE optional header size".to_string())?
        as usize;
    let optional_offset = pe_offset
        .checked_add(24)
        .ok_or_else(|| "PE header offset overflow".to_string())?;
    let optional_end = optional_offset
        .checked_add(optional_size)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| "PE optional header is truncated".to_string())?;
    let magic =
        read_u16(optional_offset).ok_or_else(|| "missing PE optional header".to_string())?;
    let directory_offset = match magic {
        0x10b => optional_offset + 96,
        0x20b => optional_offset + 112,
        _ => return Err(format!("unsupported PE optional-header magic {magic:#x}")),
    };
    let machine_name = match machine {
        0x014c => "x86",
        0x8664 => "x86_64",
        0xaa64 => "arm64",
        _ => return Err(format!("unknown PE machine {machine:#06x}")),
    };
    let section_table = optional_end;
    let mut sections = Vec::new();
    for index in 0..usize::from(section_count).min(512) {
        let offset = section_table
            .checked_add(
                index
                    .checked_mul(40)
                    .ok_or_else(|| "section table overflow".to_string())?,
            )
            .ok_or_else(|| "section table overflow".to_string())?;
        let virtual_size =
            read_u32(offset + 8).ok_or_else(|| "truncated PE section".to_string())?;
        let virtual_address =
            read_u32(offset + 12).ok_or_else(|| "truncated PE section".to_string())?;
        let raw_size = read_u32(offset + 16).ok_or_else(|| "truncated PE section".to_string())?;
        let raw_offset = read_u32(offset + 20).ok_or_else(|| "truncated PE section".to_string())?;
        sections.push((virtual_address, virtual_size.max(raw_size), raw_offset));
    }
    let map_rva = |rva: u32| -> Option<usize> {
        sections.iter().find_map(|(start, size, raw)| {
            let relative = rva.checked_sub(*start)?;
            if relative >= *size {
                return None;
            }
            usize::try_from(raw.checked_add(relative)?).ok()
        })
    };
    let import_rva = read_u32(directory_offset + 8).unwrap_or(0);
    let mut imports = Vec::new();
    if import_rva != 0 {
        let mut descriptor =
            map_rva(import_rva).ok_or_else(|| "import table RVA is unmapped".to_string())?;
        for _ in 0..4096 {
            let original_thunk =
                read_u32(descriptor).ok_or_else(|| "truncated import descriptor".to_string())?;
            let timestamp = read_u32(descriptor + 4)
                .ok_or_else(|| "truncated import descriptor".to_string())?;
            let forwarder = read_u32(descriptor + 8)
                .ok_or_else(|| "truncated import descriptor".to_string())?;
            let name_rva = read_u32(descriptor + 12)
                .ok_or_else(|| "truncated import descriptor".to_string())?;
            let first_thunk = read_u32(descriptor + 16)
                .ok_or_else(|| "truncated import descriptor".to_string())?;
            if original_thunk == 0
                && timestamp == 0
                && forwarder == 0
                && name_rva == 0
                && first_thunk == 0
            {
                break;
            }
            let name_offset =
                map_rva(name_rva).ok_or_else(|| "import name RVA is unmapped".to_string())?;
            let tail = bytes
                .get(name_offset..)
                .ok_or_else(|| "import name is outside the file".to_string())?;
            let length = tail
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(tail.len())
                .min(512);
            imports.push(String::from_utf8_lossy(&tail[..length]).to_ascii_lowercase());
            descriptor = descriptor
                .checked_add(20)
                .ok_or_else(|| "import descriptor offset overflow".to_string())?;
        }
        imports.sort();
        imports.dedup();
    }
    Ok(PeSummary {
        architecture: machine_name.to_string(),
        imports,
    })
}

pub(super) fn image_priority(kind: CstImageKind, bank: i32) -> i32 {
    let type_priority = match kind {
        CstImageKind::Background => 0,
        CstImageKind::Cg => 1,
        CstImageKind::Effect => 2,
        CstImageKind::Foreground => 3,
        CstImageKind::FrontWindow => 4,
        CstImageKind::Particle => 5,
    };
    type_priority * 1000 + bank
}

pub fn run_headless(
    path: impl AsRef<Path>,
    entry: Option<&str>,
    frames: u64,
    instruction_budget: usize,
) -> Result<HeadlessReport> {
    run_headless_with_message(path, entry, frames, instruction_budget, None)
}

pub fn run_headless_with_message(
    path: impl AsRef<Path>,
    entry: Option<&str>,
    frames: u64,
    instruction_budget: usize,
    message: Option<[u32; 4]>,
) -> Result<HeadlessReport> {
    run_headless_with_messages(path, entry, frames, instruction_budget, message)
}

pub fn run_headless_with_messages(
    path: impl AsRef<Path>,
    entry: Option<&str>,
    frames: u64,
    instruction_budget: usize,
    messages: impl IntoIterator<Item = [u32; 4]>,
) -> Result<HeadlessReport> {
    run_headless_with_encoding(
        path,
        entry,
        frames,
        instruction_budget,
        ScriptTextEncoding::default(),
        messages,
    )
}

pub fn run_headless_with_encoding(
    path: impl AsRef<Path>,
    entry: Option<&str>,
    frames: u64,
    instruction_budget: usize,
    encoding: ScriptTextEncoding,
    messages: impl IntoIterator<Item = [u32; 4]>,
) -> Result<HeadlessReport> {
    let mut player = HeadlessPlayer::open(path)?;
    player.set_script_encoding(encoding);
    if let Some(entry) = entry {
        player.load_entry(entry)?;
    } else {
        player.load_startup()?;
    }
    for message in messages {
        player.queue_message(message);
    }
    player.run_frames(frames, instruction_budget)?;
    player.try_report()
}

pub fn run() -> Result<()> {
    let report = run_headless(".", None, 1, 10_000)?;
    println!(
        "headless desktop host: {} files, {} archives, frame {}",
        report.scan.resources.files().len(),
        report.scan.resources.archives().len(),
        report.state.clock.frame
    );
    Ok(())
}

#[cfg(test)]
pub(super) fn pointer_message(event: u32, position: Option<[f64; 2]>, width: u32, height: u32) -> Option<[u32; 4]> {
    let point = cs2_renderer::Viewport::new(width, height, 800, 600, cs2_renderer::ViewportMode::Fit)
        .ok()?.map_point(position?)?;
    Some([event, point.x as u32, point.y as u32, 0])
}

pub(super) fn format_diagnostic(diagnostic: &cs2_runtime::ScanDiagnostic) -> String {
    let level = match diagnostic.level {
        ScanDiagnosticLevel::Warning => "warning",
        ScanDiagnosticLevel::Error => "error",
    };
    format!(
        "{level}: {}: {}",
        diagnostic.path.display(),
        diagnostic.message
    )
}

pub(super) fn read_entry_with_fallback(resources: &ResourceIndex, name: &str) -> Result<Vec<u8>> {
    read_resolved_entry(resources, name).map(|(bytes, _)| bytes)
}

pub(super) fn read_resolved_entry(resources: &ResourceIndex, name: &str) -> Result<(Vec<u8>, String)> {
    let _timing = measure_host_phase(HostPhase::ScriptRead);
    // A mounted virtual prefix already describes all permitted fallbacks.
    // Stripping it could load an unrelated same-named script or image.
    if let Some((prefix, _)) = name.split_once('/')
        && resources.resource_router().is_some_and(|router| {
            router.slots.iter().any(|slot| String::from_utf16_lossy(&slot.prefix).eq_ignore_ascii_case(prefix))
                || router.groups.iter().any(|group| String::from_utf16_lossy(&group.prefix).eq_ignore_ascii_case(prefix))
        })
    {
        return resources.read(name)
            .map(|bytes| (bytes, name.to_owned()))
            .map_err(anyhow::Error::new);
    }
    let mut candidates = vec![name.to_string()];
    if !name.starts_with("system/") && !name.starts_with("system\\") {
        candidates.push(format!("system/{name}"));
    }
    let fallback = name.rsplit(['/', '\\']).next().unwrap_or(name);
    if fallback != name {
        candidates.push(fallback.to_string());
        candidates.push(format!("system/{fallback}"));
        candidates.push(format!("system/config/{fallback}"));
    }
    if name
        .split(['/', '\\'])
        .next()
        .is_some_and(|component| component.to_ascii_lowercase().ends_with(".int"))
    {
        candidates.push(fallback.to_string());
    }
    let mut first_error = None;
    for candidate in candidates {
        match resources.read(&candidate) {
            Ok(bytes) => return Ok((bytes, candidate)),
            Err(error @ RuntimeError::ResourceNotFound(_)) => first_error = Some(error),
            Err(error) => return Err(anyhow::Error::new(error)),
        }
    }
    Err(first_error
        .map(anyhow::Error::msg)
        .unwrap_or_else(|| anyhow::anyhow!("resource is unavailable")))
}

pub(super) fn load_cstl(resources: &ResourceIndex, scene_name: &str) -> Option<CstlTable> {
    let path = Path::new(scene_name);
    let candidate = path
        .with_extension("cstl")
        .to_string_lossy()
        .replace('\\', "/");
    let bytes = read_entry_with_fallback(resources, &candidate).ok()?;
    measure_host_operation(HostPhase::ScriptParse, || CstlTable::parse(&bytes)).ok()
}

pub(super) fn parse_hg_frame_id(value: &str) -> Option<usize> {
    if value.len() == 1 && value.as_bytes()[0].is_ascii_hexdigit() {
        usize::from_str_radix(value, 16).ok()
    } else {
        value.parse().ok()
    }
}

pub(super) fn parse_cst_position(value: Option<&str>, previous: i32) -> Result<i32> {
    let Some(value) = value else {
        return Ok(0);
    };
    if value == "@" {
        return Ok(previous);
    }
    if let Some(parsed) = parse_cst_integer(value.as_bytes()) {
        return Ok(parsed);
    }
    if value.starts_with("#(") && value.ends_with(')') {
        return Ok(previous);
    }
    bail!("CST image position is not a supported integer: {value}")
}

pub(super) fn load_cst_images(
    resources: &ResourceIndex,
    kind: CstImageKind,
    asset: &str,
    position: Point,
    encoding: ScriptTextEncoding,
) -> Result<(Vec<String>, Vec<CstImageLayer>)> {
    let arguments = asset.split(',').map(str::trim).collect::<Vec<_>>();
    let resource = arguments.first().copied().unwrap_or_default();
    let variant = arguments.get(1).copied().unwrap_or_default();
    if resource.is_empty() {
        bail!("CST image resource is empty");
    }

    let names = if kind == CstImageKind::Cg && arguments.len() >= 5 {
        let zero_pad = |value: &str, width: usize| format!("{:0>width$}", value, width = width);
        vec![
            format!("{}_{}", resource, arguments[1]),
            format!("{}_{}", resource, zero_pad(arguments[3], 3)),
            format!("{}_{}", resource, zero_pad(arguments[4], 4)),
        ]
    } else {
        vec![resource.to_owned()]
    };

    let mut resource_names = Vec::with_capacity(names.len());
    let mut layers = Vec::with_capacity(names.len());
    for name in &names {
        let layer_variant = if names.len() == 1 { variant } else { "" };
        let (resource_name, image, offset, base, canvas_size, _) =
            load_cst_image(resources, name, layer_variant, encoding)?;
        resource_names.push(resource_name);
        layers.push(CstImageLayer {
            image,
            position,
            offset,
            base,
            canvas_size,
            opacity: 255,
        });
    }
    Ok((resource_names, layers))
}

pub(super) fn load_cst_image(
    resources: &ResourceIndex,
    resource: &str,
    variant: &str,
    _encoding: ScriptTextEncoding,
) -> Result<(
    String,
    RgbaFrame,
    [i32; 2],
    [i32; 2],
    [u32; 2],
    BTreeMap<u32, [u32; 5]>,
)> {
    let resource = resource.replace('\\', "/");
    let mut candidates = Vec::new();
    if !variant.is_empty() {
        candidates.push(format!("{resource}_{variant}.hg3"));
        candidates.push(format!("{resource}{variant}.hg3"));
    }
    if resource.to_ascii_lowercase().ends_with(".hg3") {
        candidates.push(resource.clone());
    } else {
        candidates.push(format!("{resource}.hg3"));
    }
    if !variant.is_empty() {
        candidates.push(format!("{resource}s.hg3"));
    }
    let (name, bytes) = candidates
        .into_iter()
        .find_map(|candidate| {
            read_entry_with_fallback(resources, &candidate)
                .ok()
                .map(|bytes| (candidate, bytes))
        })
        .context("CST image resource was not found")?;
    let file = HgFile::parse(&bytes).context("parse CST HG image")?;
    let frame_index = if variant.is_empty() {
        0
    } else {
        parse_hg_frame_id(variant).unwrap_or(0)
    };
    let frame = file
        .frames
        .get(frame_index)
        .or_else(|| file.frames.first())
        .context("CST HG image has no frames")?;
    let pixels = frame
        .decode_pixels_rgba8(&bytes)
        .map_err(|error| anyhow::anyhow!(error))?;
    let image = RgbaFrame::from_hg_rgba8_with_attributes(
        frame.width,
        frame.height,
        &pixels,
        FrameMetadata {
            offset: frame.offset,
            base: frame.base,
            canvas_size: frame.canvas_size,
            alpha_flag: frame.is_transparent,
            ..FrameMetadata::raster([frame.width, frame.height])
        },
        HgFrameAttributes::new(
            frame
                .attributes
                .iter()
                .filter_map(|attribute| {
                    u16::try_from(attribute.id)
                        .ok()
                        .map(|id| (id, attribute.values))
                })
                .collect(),
        ),
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    let attributes = frame
        .attributes
        .iter()
        .map(|attribute| (attribute.id, attribute.values))
        .collect();
    Ok((
        name,
        image,
        frame.offset,
        frame.base,
        frame.canvas_size,
        attributes,
    ))
}

pub(super) fn save_root_for(signature: &str) -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("CatSystem2Simulator")
        .join(signature)
        .join("save")
}

pub(super) fn save_path(root: &Path, name: &str) -> Result<PathBuf> {
    let name = name.replace('\\', "/");
    let relative = Path::new(&name);
    if name.is_empty() || name.contains('\0') || name.contains(':')
        || relative.is_absolute()
        || relative.components().any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        bail!("invalid save file name");
    }
    let path = root.join(relative);
    // Existing parent components may be links created outside the player.
    // Reject those before a write; keep the caller's own save-root binding.
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => bail!("save path contains a symbolic link"),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error).context("inspect save path"),
        }
    }
    Ok(path)
}

pub(super) fn read_save_css(root: &Path, name: &str) -> Result<Vec<u8>> {
    use std::io::Read;

    let path = save_path(root, name)?;
    let mut file = fs::File::open(&path).with_context(|| format!("open save file {}", path.display()))?;
    let mut header = Vec::with_capacity(4);
    (&mut file).take(4).read_to_end(&mut header)?;
    let limit = CssFile::file_size_limit(&header);
    if file.metadata()?.len() > limit as u64 { bail!("save file exceeds its CSS size limit"); }
    file.take((limit + 1 - header.len()) as u64).read_to_end(&mut header)?;
    if header.len() > limit { bail!("save file exceeds its CSS size limit"); }
    Ok(header)
}

pub(super) fn write_save_css(root: &Path, name: &str, data: &[u8]) -> Result<()> {
    let path = save_path(root, name)?;
    fs::create_dir_all(root)
        .with_context(|| format!("create save directory {}", root.display()))?;
    cs2_runtime::write_private_file(&path, data)
        .with_context(|| format!("write save file {}", path.display()))
}

pub(super) fn read_u32(bytes: &[u8], offset: usize) -> cs2_script::Result<u32> {
    bytes
        .get(offset..offset.saturating_add(4))
        .and_then(|slice| slice.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| audio_script_error("audio native argument is truncated"))
}

pub(super) fn require_particle_args(
    arguments: &[u8],
    required: usize,
    message: &'static str,
) -> cs2_script::Result<()> {
    if arguments.len() < required {
        return Err(particle_script_error(message));
    }
    Ok(())
}

pub(super) fn particle_script_error(message: &'static str) -> cs2_script::ScriptError {
    cs2_script::ScriptError::InvalidStructuredText { offset: 0, message }
}

pub(super) fn require_audio_args(
    arguments: &[u8],
    required: usize,
    message: &'static str,
) -> cs2_script::Result<()> {
    if arguments.len() < required {
        return Err(audio_script_error(message));
    }
    Ok(())
}

pub(super) fn audio_script_error(message: &'static str) -> cs2_script::ScriptError {
    cs2_script::ScriptError::InvalidStructuredText { offset: 0, message }
}

pub(super) fn save_script_error(message: &'static str) -> cs2_script::ScriptError {
    cs2_script::ScriptError::InvalidStructuredText { offset: 0, message }
}

pub(super) fn serialize_cst_table(
    entries: &[CstRegistration],
    include_data: bool,
) -> cs2_script::Result<Vec<u8>> {
    serialize_cst_table_with_layout(entries, CstTableLayout::Current { include_data })
}

pub(super) fn serialize_cst_table_with_layout(
    entries: &[CstRegistration],
    layout: CstTableLayout,
) -> cs2_script::Result<Vec<u8>> {
    if entries.len() > 1_000_000 {
        return Err(save_script_error("CST table exceeds one million entries"));
    }
    let (mut output, header_length, include_data) = match layout {
        CstTableLayout::Legacy => (Vec::new(), 40, false),
        CstTableLayout::Current { include_data } => (vec![0, 0, 0, 0], 48, include_data),
    };
    for entry in entries {
        if !entry.name.contains(&0) {
            return Err(save_script_error("CST table name has no terminator"));
        }
        let attachment_count = u32::try_from(entry.attachments.len())
            .map_err(|_| save_script_error("CST attachment count exceeds DWORD"))?;
        let attachment_bytes = entry
            .attachments
            .len()
            .checked_mul(72)
            .ok_or_else(|| save_script_error("CST attachment size overflows"))?;
        let data_offset = if include_data && !entry.data.is_empty() {
            48usize
                .checked_add(attachment_bytes)
                .ok_or_else(|| save_script_error("CST data offset overflows"))?
        } else {
            0
        };
        let mut header = [0u8; 48];
        output.len().checked_add(header_length)
            .and_then(|length| length.checked_add(attachment_bytes))
            .and_then(|length| length.checked_add(if include_data { entry.data.len() } else { 0 }))
            .filter(|&length| length <= 64 * 1024 * 1024)
            .ok_or_else(|| save_script_error("CST table exceeds 64 MiB"))?;
        header[0..32].copy_from_slice(&entry.name);
        header[32..36].copy_from_slice(&entry.value.to_le_bytes());
        header[36..40].copy_from_slice(&attachment_count.to_le_bytes());
        let data_len = if include_data {
            u32::try_from(entry.data.len())
                .map_err(|_| save_script_error("CST data length exceeds DWORD"))?
        } else {
            0
        };
        header[40..44].copy_from_slice(&data_len.to_le_bytes());
        header[44..48].copy_from_slice(
            &u32::try_from(data_offset)
                .map_err(|_| save_script_error("CST data offset exceeds DWORD"))?
                .to_le_bytes(),
        );
        output.extend_from_slice(&header[..header_length]);
        for attachment in &entry.attachments {
            output.extend_from_slice(attachment);
        }
        if include_data {
            entry.data.append_wire_bytes(&mut output);
        }
    }
    Ok(output)
}

pub(super) fn parse_cst_table(bytes: &[u8]) -> cs2_script::Result<Vec<CstRegistration>> {
    if bytes.len() > 64 * 1024 * 1024 {
        return Err(save_script_error("CST table exceeds 64 MiB"));
    }
    if bytes.len() < 4 {
        return Err(save_script_error("CST table header is truncated"));
    }
    let current_format = bytes[0..4] == [0, 0, 0, 0];
    let mut cursor = if current_format { 4usize } else { 0usize };
    let mut entries = Vec::new();
    while cursor < bytes.len() {
        if entries.len() >= 1_000_000 {
            return Err(save_script_error("CST table exceeds one million entries"));
        }
        let header_length = if current_format { 48 } else { 40 };
        let header_end = cursor
            .checked_add(header_length)
            .ok_or_else(|| save_script_error("CST table header overflows"))?;
        let header = bytes
            .get(cursor..header_end)
            .ok_or_else(|| save_script_error("CST table header is truncated"))?;
        let mut name = [0u8; 32];
        name.copy_from_slice(&header[..32]);
        if !name.contains(&0) {
            return Err(save_script_error("CST table name has no terminator"));
        }
        let value = u32::from_le_bytes(header[32..36].try_into().unwrap());
        let attachment_count = u32::from_le_bytes(header[36..40].try_into().unwrap()) as usize;
        let (data_len, data_offset) = if current_format {
            (
                u32::from_le_bytes(header[40..44].try_into().unwrap()) as usize,
                u32::from_le_bytes(header[44..48].try_into().unwrap()) as usize,
            )
        } else {
            (0, 0)
        };
        cursor = header_end;
        let attachment_bytes = attachment_count
            .checked_mul(72)
            .ok_or_else(|| save_script_error("CST attachment count overflows"))?;
        let attachments_end = cursor
            .checked_add(attachment_bytes)
            .ok_or_else(|| save_script_error("CST attachment range overflows"))?;
        if attachments_end > bytes.len() {
            return Err(save_script_error("CST attachments are truncated"));
        }
        let mut attachments = Vec::with_capacity(attachment_count);
        for chunk in bytes[cursor..attachments_end].chunks_exact(72) {
            let mut attachment = [0u8; 72];
            attachment.copy_from_slice(chunk);
            attachments.push(attachment);
        }
        cursor = attachments_end;
        // 0x68b309..0x68b31a advances by physical header + records + data
        // length. The source pointer for data is independently item-relative;
        // it may point into another in-bounds part of the container.
        let next = cursor.checked_add(data_len).filter(|&next| next <= bytes.len())
            .ok_or_else(|| save_script_error("CST table physical data span is truncated"))?;
        let data = if data_len == 0 {
            Vec::new()
        } else {
            if !current_format || data_offset > bytes.len() {
                return Err(save_script_error("CST data offset is invalid"));
            }
            let start = header_end
                .checked_sub(header_length)
                .and_then(|start| start.checked_add(data_offset))
                .ok_or_else(|| save_script_error("CST data range overflows"))?;
            let end = start
                .checked_add(data_len)
                .ok_or_else(|| save_script_error("CST data range overflows"))?;
            let data = bytes
                .get(start..end)
                .ok_or_else(|| save_script_error("CST data is truncated"))?
                .to_vec();
            data
        };
        cursor = next;
        entries.push(CstRegistration {
            name,
            value,
            attachments,
            data: data.into(),
        });
    }
    Ok(entries)
}

pub(super) fn trim_nul(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len())]
}

pub(super) fn has_extension(bytes: &[u8]) -> bool {
    bytes
        .rsplit(|&byte| byte == b'/' || byte == b'\\')
        .next()
        .is_some_and(|name| name.contains(&b'.'))
}

pub(super) fn sound_audio_channel(resource: &str) -> AudioChannel {
    let lower = resource.to_ascii_lowercase();
    if lower.contains("/bgm") || lower.starts_with("bgm") {
        AudioChannel::Bgm
    } else if lower.contains("voice") || lower.contains("sysvoice") {
        AudioChannel::Voice
    } else {
        AudioChannel::SoundEffect
    }
}

const STARTUP_PATHS: [&str; 4] = [
    "config/startup.xml", "startup.xml", "system/config/startup.xml", "system/startup.xml",
];

/// One open observes each route at most once, including missing or malformed XML.
pub(super) struct StartupFiles<'a> {
    resources: &'a ResourceIndex,
    routes: [std::cell::OnceCell<Option<Arc<ConfigXml>>>; STARTUP_PATHS.len()],
}

pub(super) struct StartupSettings {
    pub(super) screen_size: Result<[u32; 2]>,
    pub(super) heap_size: usize,
    pub(super) shared_slots: Option<usize>,
    pub(super) auto_select: u32,
}

impl<'a> StartupFiles<'a> {
    pub(super) fn new(resources: &'a ResourceIndex) -> Self {
        Self { resources, routes: Default::default() }
    }

    fn documents(&self, limit: usize) -> impl Iterator<Item = (&'static str, &ConfigXml)> {
        STARTUP_PATHS.into_iter().zip(&self.routes).take(limit).filter_map(move |(name, file)| {
            let config = file.get_or_init(|| self.resources.discover_startup_file(name));
            Some((name, config.as_deref()?))
        })
    }

    pub(super) fn start_entry(&self) -> Option<String> {
        for (_, config) in self.documents(STARTUP_PATHS.len()) {
            if let Some(start) = config.text(&[b"document", b"SCRIPT", b"start"]).filter(|s| !s.is_empty()) {
                return Some(String::from_utf8_lossy(start).replace('\\', "/"));
            }
        }
        ["main.kcs", "system/main.kcs", "start.kcs", "system/start.kcs"].into_iter()
            .find(|name| self.resources.find(name).is_some()).map(str::to_owned)
    }

    pub(super) fn settings(self) -> StartupSettings {
        let mut screen_size = None;
        let mut heap_size = 0;
        let mut shared_slots = None;
        let mut auto_select = None;
        for (name, config) in self.documents(STARTUP_PATHS.len()) {
            // SCREEN belongs to the first parsed document, even if absent.
            if screen_size.get_or_insert_with(|| startup_screen_size(name, config)).is_err() { break; }
            if heap_size == 0 {
                let value = config.integer(&[b"document", b"ETC", b"heap"], 0);
                if value > 0 { heap_size = value as usize; }
            }
            if shared_slots.is_none() {
                let value = config.integer(&[b"document", b"GAME", b"flag", b"max"], -1);
                shared_slots = usize::try_from(value).ok();
            }
            if auto_select.is_none() {
                let value = config.integer(&[b"document", b"GAME", b"autoselect"], i32::MIN);
                if value != i32::MIN { auto_select = Some(value as u32); }
            }
            if heap_size != 0 && shared_slots.is_some() && auto_select.is_some() { break; }
        }
        StartupSettings { screen_size: screen_size.unwrap_or(Ok([800, 600])),
            heap_size, shared_slots, auto_select: auto_select.unwrap_or(0) }
    }
}

// Runtime profile checks must observe replacements after the session opened.
pub(super) fn discover_start_entry(resources: &ResourceIndex) -> Option<String> {
    StartupFiles::new(resources).start_entry()
}

fn startup_screen_size(name: &str, config: &ConfigXml) -> Result<[u32; 2]> {
    let width = config.integer(&[b"document", b"SCREEN", b"width"], 800);
    let height = config.integer(&[b"document", b"SCREEN", b"height"], 600);
    let width = config.integer(&[b"document", b"SCREEN", b"v_width"], width);
    let height = config.integer(&[b"document", b"SCREEN", b"v_height"], height);
    if width <= 0 || height <= 0 ||
        (width as u64) * (height as u64) * 4 > 64 * 1024 * 1024 {
        bail!("invalid logical canvas dimensions in {name}: {width}x{height}");
    }
    Ok([width as u32, height as u32])
}

pub(super) fn discover_sound(files: &StartupFiles<'_>) -> (Vec<SoundGroup>, DesktopSoundConfig, u32) {
    let mut sound_conf_candidates = vec![
        "config/soundconf.xml".to_owned(),
        "soundconf.xml".to_owned(),
    ];
    for (startup, config) in files.documents(2) {
        let Some(name) = config.text(&[b"document", b"SOUNDCONFIG"]) else {
            continue;
        };
        let name = String::from_utf8_lossy(name).replace('\\', "/");
        if name.is_empty() {
            continue;
        }
        sound_conf_candidates.push(name.clone());
        if !name.contains('/') {
            let parent = Path::new(startup).parent().unwrap_or_else(|| Path::new(""));
            sound_conf_candidates.push(parent.join(&name).to_string_lossy().replace('\\', "/"));
        }
    }
    sound_conf_candidates.sort();
    sound_conf_candidates.dedup();

    let mut groups = Vec::new();
    let mut settings = None;
    for name in sound_conf_candidates {
        let Ok(bytes) = read_entry_with_fallback(files.resources, &name) else {
            continue;
        };
        let Ok(config) = ConfigXml::parse_runtime(&bytes) else {
            continue;
        };
        // The first valid settings and the first nonempty groups can live
        // in different files. Preserve their independent selection order.
        if settings.is_none() {
            settings = desktop_sound_config(&config).ok();
        }
        if groups.is_empty() {
            groups = parse_sound_groups(&config, true);
        }
        if !groups.is_empty() && settings.is_some() {
            break;
        }
    }
    let enabled = u32::from(settings.is_some() || !groups.is_empty());
    if groups.is_empty() {
        for (_, config) in files.documents(2) {
            groups = parse_sound_groups(config, false);
            if !groups.is_empty() { break; }
        }
    }
    (groups, settings.unwrap_or_default(), enabled)
}

#[cfg(test)]
#[test]
fn startup_routes_keep_independent_priority_and_refresh_on_reopen() -> Result<()> {
    let scratch = crate::tests::TempDir::new();
    let root = &scratch.0;
    fs::create_dir_all(root.join("config"))?;
    fs::create_dir_all(root.join("system/config"))?;
    fs::write(root.join("config/startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><SCREEN><width>40</width><v_width>32</v_width><height>24</height></SCREEN>
        <GAME><flag><max>0</max></flag></GAME><ETC><heap>0</heap></ETC></document>"#)?;
    fs::write(root.join("startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><SCRIPT><start>kcs.int\old.kcs</start></SCRIPT><SCREEN><width>0</width></SCREEN>
        <GAME><flag><max>99</max></flag></GAME></document>"#)?;
    fs::write(root.join("system/config/startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><ETC><heap>512</heap></ETC><SOUNDGROUP><group00><id>9</id></group00></SOUNDGROUP></document>"#)?;
    fs::write(root.join("system/startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><ETC><heap>1024</heap></ETC><GAME><autoselect>17</autoselect></GAME></document>"#)?;
    let resources = ResourceIndex::scan(root)?;
    let files = StartupFiles::new(&resources);
    assert_eq!(files.start_entry().as_deref(), Some("kcs.int/old.kcs"));
    assert!(discover_sound(&files).0.is_empty());
    assert!(files.routes[2].get().is_none());
    fs::write(root.join("startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><SCRIPT><start>replacement.kcs</start></SCRIPT><ETC><heap>123</heap></ETC></document>"#)?;
    assert_eq!(files.start_entry().as_deref(), Some("kcs.int/old.kcs"));
    let settings = files.settings();
    assert_eq!(settings.screen_size?, [32, 24]);
    assert_eq!((settings.heap_size, settings.shared_slots, settings.auto_select), (512, Some(0), 17));
    assert_eq!(discover_start_entry(&resources).as_deref(), Some("replacement.kcs"));
    let reopened = HeadlessPlayer::open_with_save_root(root, root.join("profile"))?;
    assert_eq!(reopened.default_entry.as_deref(), Some("replacement.kcs"));
    assert_eq!((reopened.external_size, reopened.configured_shared_slots, reopened.auto_select), (123, 0, 17));
    Ok(())
}

#[cfg(test)]
#[test]
fn startup_screen_uses_first_document_and_script_falls_back_independently() -> Result<()> {
    let scratch = crate::tests::TempDir::new();
    fs::create_dir(scratch.0.join("config"))?;
    let first = scratch.0.join("config/startup.xml");
    fs::write(&first, br#"<?xml version="1.0" encoding="UTF-8"?><document><ETC><heap>4</heap></ETC></document>"#)?;
    fs::write(scratch.0.join("startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><SCREEN><width>1280</width><height>720</height></SCREEN></document>"#)?;
    fs::write(scratch.0.join("main.kcs"), b"fixture")?;
    let resources = ResourceIndex::scan(&scratch.0)?;
    let files = StartupFiles::new(&resources);
    assert_eq!(files.start_entry().as_deref(), Some("main.kcs"));
    assert_eq!(files.settings().screen_size?, [800, 600]);
    fs::write(&first, br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><SCREEN><v_width>0</v_width></SCREEN></document>"#)?;
    let error = StartupFiles::new(&resources).settings().screen_size.err().context("invalid SCREEN")?;
    assert!(error.to_string().contains("config/startup.xml: 0x600"));
    Ok(())
}

#[cfg(test)]
#[test]
fn startup_sound_settings_and_groups_keep_independent_precedence() -> Result<()> {
    let scratch = crate::tests::TempDir::new();
    fs::write(scratch.0.join("startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><SOUNDCONFIG>audio.xml</SOUNDCONFIG>
        <SOUNDGROUP><group03><id>17</id></group03></SOUNDGROUP></document>"#)?;
    let (groups, settings, enabled) = discover_sound(&StartupFiles::new(&ResourceIndex::scan(&scratch.0)?));
    assert_eq!((groups[0].key, groups[0].id, settings.source_loaded, enabled), (3, 17, false, 0));
    fs::write(scratch.0.join("audio.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><MASTER><volume>43</volume></MASTER></document>"#)?;
    fs::write(scratch.0.join("soundconf.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><MASTER><volume>92</volume></MASTER>
        <SOUNDGROUP><group02><id>9</id></group02></SOUNDGROUP></document>"#)?;
    let (groups, settings, enabled) = discover_sound(&StartupFiles::new(&ResourceIndex::scan(&scratch.0)?));
    assert_eq!((groups[0].key, groups[0].id, settings.master_volume, enabled), (9, 9, Some(43), 1));
    Ok(())
}

#[cfg(test)]
pub(super) fn parse_desktop_sound_config(bytes: &[u8]) -> Result<DesktopSoundConfig> {
    let config = ConfigXml::parse_runtime(bytes).map_err(|_| anyhow::anyhow!("sound XML is malformed"))?;
    desktop_sound_config(&config)
}

fn desktop_sound_config(config: &ConfigXml) -> Result<DesktopSoundConfig> {
    let mut root = SoundXmlNode {
        name: b"document".to_vec(),
        text: Vec::new(),
        children: Vec::new(),
    };
    for field in &config.fields {
        if field.path.first().map(Vec::as_slice) != Some(b"document") {
            continue;
        }
        let mut node = &mut root;
        for segment in field.path.iter().skip(1) {
            let index = node
                .children
                .iter()
                .position(|child| child.name.as_slice() == segment.as_slice())
                .unwrap_or_else(|| {
                    node.children.push(SoundXmlNode {
                        name: segment.clone(),
                        text: Vec::new(),
                        children: Vec::new(),
                    });
                    node.children.len() - 1
                });
            node = &mut node.children[index];
        }
        node.text = field.text.clone();
    }
    let master = sound_child(&root, b"MASTER");
    let parts = sound_child(&root, b"PART")
        .map(|part| {
            part.children
                .iter()
                .rev()
                .map(|node| parse_desktop_sound_part(node, 0, None))
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();
    let mut config = DesktopSoundConfig {
        source_loaded: true,
        parts,
        master_volume: master.and_then(|node| sound_integer(sound_child(node, b"volume"))),
        master_play_enabled: master.and_then(|node| sound_integer(sound_child(node, b"play"))),
        master_system_voice: master.and_then(|node| sound_integer(sound_child(node, b"sysplay"))),
        master_voice_volume: master.and_then(|node| sound_integer(sound_child(node, b"voicevol"))),
        master_skip_volume: master.and_then(|node| sound_integer(sound_child(node, b"skipvol"))),
        master_mute: master
            .and_then(|node| sound_integer(sound_child(node, b"mute")))
            .unwrap_or(0),
        master_voice_mute: master
            .and_then(|node| sound_integer(sound_child(node, b"voicemute")))
            .unwrap_or(0),
        defaults: DesktopSoundDefaults::default(),
        user_overrides: BTreeMap::new(),
    };
    config.defaults = DesktopSoundDefaults {
        volume: config.master_volume,
        play: config.master_play_enabled,
        system_voice: config.master_system_voice,
        voice_volume: config.master_voice_volume,
        mute: Some(config.master_mute),
        voice_mute: Some(config.master_voice_mute),
    };
    Ok(config)
}

pub(super) fn parse_desktop_sound_part(
    node: &SoundXmlNode,
    depth: usize,
    parent: Option<&DesktopSoundPart>,
) -> Result<DesktopSoundPart> {
    if depth >= 32 {
        bail!("sound configuration nesting exceeds 32 levels")
    }
    let mut part = DesktopSoundPart {
        xml_key: normalize_sound_name(&node.name),
        name: sound_bytes(sound_child(node, b"name")),
        type_name: sound_bytes(sound_child(node, b"type")),
        file_prefix: sound_bytes(sound_child(node, b"head")),
        archive: sound_bytes(sound_child(node, b"int")),
        id: sound_integer(sound_child(node, b"id")).unwrap_or(-1),
        same_id: sound_integer(sound_child(node, b"sameid")).unwrap_or(0),
        master_volume: sound_integer(sound_child(node, b"mastervol")).unwrap_or(-1),
        volume: sound_integer(sound_child(node, b"volume")).unwrap_or(-1),
        voice_volume: sound_integer(sound_child(node, b"voicevol")).unwrap_or(-1),
        skip_volume: sound_integer(sound_child(node, b"skipvol")).unwrap_or(-1),
        system_voice: sound_integer(sound_child(node, b"sysplay")).unwrap_or(-1),
        play_enabled: sound_integer(sound_child(node, b"play")).unwrap_or(-1),
        mute: sound_integer(sound_child(node, b"mute")).unwrap_or(0),
        voice_mute: sound_integer(sound_child(node, b"voicemute")).unwrap_or(0),
        defaults: DesktopSoundDefaults::default(),
        children: Vec::new(),
    };
    if let Some(parent) = parent {
        for (value, inherited) in [
            (&mut part.name, &parent.name),
            (&mut part.type_name, &parent.type_name),
            (&mut part.file_prefix, &parent.file_prefix),
            (&mut part.archive, &parent.archive),
        ] {
            if value.is_empty() {
                value.clone_from(inherited);
            }
        }
        for (value, inherited) in [
            (&mut part.id, parent.id),
            (&mut part.master_volume, parent.master_volume),
            (&mut part.volume, parent.volume),
            (&mut part.voice_volume, parent.voice_volume),
            (&mut part.skip_volume, parent.skip_volume),
            (&mut part.system_voice, parent.system_voice),
            (&mut part.play_enabled, parent.play_enabled),
        ] {
            if *value == -1 {
                *value = inherited;
            }
        }
    }
    part.defaults = DesktopSoundDefaults {
        volume: Some(part.volume),
        play: Some(part.play_enabled),
        system_voice: Some(part.system_voice),
        voice_volume: Some(part.voice_volume),
        mute: Some(part.mute),
        voice_mute: Some(part.voice_mute),
    };
    if let Some(children) = sound_child(node, b"part") {
        part.children = children
            .children
            .iter()
            .rev()
            .map(|child| parse_desktop_sound_part(child, depth + 1, Some(&part)))
            .collect::<Result<Vec<_>>>()?;
    }
    Ok(part)
}

pub(super) fn sound_child<'a>(node: &'a SoundXmlNode, name: &[u8]) -> Option<&'a SoundXmlNode> {
    node.children.iter().find(|child| child.name == name)
}

pub(super) fn sound_bytes(node: Option<&SoundXmlNode>) -> Vec<u8> {
    node.map_or_else(Vec::new, |node| trim_ascii(&node.text).to_vec())
}

pub(super) fn sound_integer(node: Option<&SoundXmlNode>) -> Option<i32> {
    let bytes = trim_ascii(&node?.text);
    if bytes.is_empty() {
        return Some(0);
    }
    let negative = bytes.first() == Some(&b'-');
    let digits = if matches!(bytes.first(), Some(b'-' | b'+')) {
        &bytes[1..]
    } else {
        bytes
    };
    let (digits, radix) = if digits.starts_with(b"0x") || digits.starts_with(b"0X") {
        (&digits[2..], 16_u32)
    } else {
        (digits, 10_u32)
    };
    let value = digits
        .iter()
        .take_while(|byte| {
            if radix == 16 {
                byte.is_ascii_hexdigit()
            } else {
                byte.is_ascii_digit()
            }
        })
        .fold(0_u32, |value, byte| {
            let digit = if byte.is_ascii_digit() {
                u32::from(byte - b'0')
            } else {
                u32::from(byte.to_ascii_lowercase() - b'a' + 10)
            };
            value.wrapping_mul(radix).wrapping_add(digit)
        });
    Some(if negative {
        value.wrapping_neg() as i32
    } else {
        value as i32
    })
}

pub(super) fn normalize_sound_name(name: &[u8]) -> Vec<u8> {
    let name = trim_nul(name);
    let mut normalized = name.to_vec();
    let mut cursor = 0;
    while cursor < normalized.len() {
        if matches!(normalized[cursor], 0x81..=0x9f | 0xe0..=0xfc) && cursor + 1 < normalized.len()
        {
            cursor += 2;
        } else {
            normalized[cursor].make_ascii_uppercase();
            cursor += 1;
        }
    }
    normalized
}

pub(super) fn parse_sound_groups(config: &ConfigXml, keyed_by_id: bool) -> Vec<SoundGroup> {
    let mut groups = Vec::new();
    for position in 0..32 {
        let index = if keyed_by_id { 31 - position } else { position };
        let entry = format!("group{index:02}");
        let prefix = format!("document/SOUNDGROUP/{entry}");
        let field = |name: &str| format!("{prefix}/{name}");
        let Some(id) = xml_integer(config, &field("id")) else {
            continue;
        };
        if keyed_by_id && groups.iter().any(|group: &SoundGroup| group.key == id) {
            continue;
        }
        let label = xml_text(config, &field("label"))
            .or_else(|| xml_text(config, &field("type")))
            .unwrap_or_default()
            .to_vec();
        let min = xml_integer(config, &field("min")).unwrap_or(u32::MAX) as i32;
        let max = xml_integer(config, &field("max")).unwrap_or(u32::MAX) as i32;
        groups.push(SoundGroup {
            key: if keyed_by_id { id } else { index as u32 },
            id,
            label,
            range: [min, max],
        });
    }
    groups
}

pub(super) fn xml_path(path: &str) -> Vec<&[u8]> {
    path.trim_start_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::as_bytes)
        .collect()
}

pub(super) fn xml_text<'a>(document: &'a ConfigXml, path: &str) -> Option<&'a [u8]> {
    let path = xml_path(path);
    document
        .fields
        .iter()
        .find(|field| {
            let skip_root = document.root == b"document"
                && path.first().is_none_or(|part| *part != b"document");
            field.path.iter().skip(usize::from(skip_root)).map(Vec::as_slice)
                .eq(path.iter().copied())
        })
        .map(|field| field.text.as_slice())
}

pub(super) fn xml_integer(document: &ConfigXml, path: &str) -> Option<u32> {
    let text = xml_text(document, path)?;
    Some(xml_dword(text))
}

pub(super) fn xml_dword(text: &[u8]) -> u32 {
    let text = text.trim_ascii();
    let negative = text.first() == Some(&b'-');
    let digits = if matches!(text.first(), Some(b'-' | b'+')) {
        &text[1..]
    } else {
        text
    };
    let (digits, radix) = if digits.starts_with(b"0x") || digits.starts_with(b"0X") {
        (&digits[2..], 16_u32)
    } else {
        (digits, 10_u32)
    };
    let value = digits
        .iter()
        .take_while(|byte| match radix {
            16 => byte.is_ascii_hexdigit(),
            _ => byte.is_ascii_digit(),
        })
        .fold(0_u32, |value, byte| {
            let byte = *byte;
            let digit = if byte.is_ascii_digit() {
                u32::from(byte - b'0')
            } else {
                u32::from(byte.to_ascii_lowercase() - b'a' + 10)
            };
            value.wrapping_mul(radix).wrapping_add(digit)
        });
    if negative {
        value.wrapping_neg()
    } else {
        value
    }
}

#[test]
pub(super) fn kcs_format_preserves_literal_percent_and_checks_explicit_fields() {
    let vm = Vm::new();
    assert_eq!(
        expand_kcs_format(&vm, b"%name 30%OFF %s %% % %.[note] 5%", 0).unwrap(),
        b"%name 30%OFF %s % % %.[note] 5%",
    );
    for text in ["40%之前", "40%まで"] {
        for encoding in [encoding_rs::UTF_8, encoding_rs::GBK, encoding_rs::SHIFT_JIS] {
            let (bytes, _, replaced) = encoding.encode(text);
            if !replaced {
                assert_eq!(expand_kcs_format(&vm, &bytes, 0).unwrap(), bytes.as_ref());
            }
        }
    }
    for invalid in [b"%s[G42".as_slice(), b"%u[Q0]", b"%q[G0]"] {
        assert!(expand_kcs_format(&vm, invalid, 0).is_err());
    }
}

pub(super) fn expand_kcs_format(vm: &Vm, input: &[u8], depth: usize) -> cs2_script::Result<Vec<u8>> {
    expand_kcs_format_observed(vm, input, depth, &mut |_, _| {})
}

pub(super) fn expand_kcs_format_observed(
    vm: &Vm, input: &[u8], depth: usize, observe: &mut impl FnMut(u32, &[u8]),
) -> cs2_script::Result<Vec<u8>> {
    if depth >= 32 {
        return Err(cs2_script::ScriptError::InvalidStructuredText {
            offset: 0,
            message: "KCS format recursion exceeds limit",
        });
    }
    let mut output = Vec::new();
    let mut cursor = 0;
    while cursor < input.len() {
        if input[cursor] != b'%' {
            output.push(input[cursor]);
            cursor += 1;
            continue;
        }
        let percent_start = cursor;
        cursor += 1;
        if input.get(cursor) == Some(&b'%') {
            output.push(b'%');
            cursor += 1;
            continue;
        }
        let zero_pad = input.get(cursor) == Some(&b'0');
        if zero_pad {
            cursor += 1;
        }
        let width_start = cursor;
        while input.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
        let width = parse_decimal(&input[width_start..cursor]).unwrap_or(0);
        let precision = if input.get(cursor) == Some(&b'.') {
            cursor += 1;
            let start = cursor;
            while input.get(cursor).is_some_and(u8::is_ascii_digit) {
                cursor += 1;
            }
            Some(parse_decimal(&input[start..cursor]).unwrap_or(0))
        } else {
            None
        };
        // A KCS field has a conversion letter followed by a bracketed VM address.
        // For a literal percent, resume at the next byte so no text is consumed.
        let kind = match input.get(cursor..cursor + 2) {
            Some(&[kind, b'[']) if kind.is_ascii_alphabetic() => kind,
            _ => {
                output.push(b'%');
                cursor = percent_start + 1;
                continue;
            }
        };
        cursor += 2;
        let domain = *input
            .get(cursor)
            .ok_or(cs2_script::ScriptError::InvalidStructuredText {
                offset: cursor,
                message: "KCS format address domain is missing",
            })?;
        cursor += 1;
        let address_start = cursor;
        while input.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
        if input.get(cursor) != Some(&b']') {
            return Err(cs2_script::ScriptError::InvalidStructuredText {
                offset: cursor,
                message: "KCS format address is malformed",
            });
        }
        let relative = parse_decimal(&input[address_start..cursor]).unwrap_or(0);
        cursor += 1;
        let relative = relative as u32;
        let address = match domain {
            b'G' => relative,
            b'L' => (vm.frame_base() as u32).wrapping_add(relative),
            b'H' => 0x8000_0000_u32.wrapping_add(relative),
            _ => {
                return Err(cs2_script::ScriptError::InvalidStructuredText {
                    offset: address_start,
                    message: "unsupported KCS format address domain",
                });
            }
        };
        let rendered = match kind {
            b's' => {
                let source = vm.read_string(address)?;
                let mut text = expand_kcs_format_observed(vm, &source, depth + 1, observe)?;
                observe(address, &source);
                if let Some(limit) = precision {
                    text.truncate(limit);
                }
                text
            }
            b'c' => vec![vm.read_u8(address)?],
            b'f' => {
                let value = f32::from_bits(vm.read_u32(address)?);
                let text = match precision {
                    Some(precision) => format!("{value:.precision$}"),
                    None => format!("{value:.6}"),
                };
                text.into_bytes()
            }
            b'd' | b'i' => {
                let value = vm.read_u32(address)? as i32;
                format!("{value}").into_bytes()
            }
            b'u' => format!("{}", vm.read_u32(address)?).into_bytes(),
            b'x' => format!("{:x}", vm.read_u32(address)?).into_bytes(),
            b'X' => format!("{:X}", vm.read_u32(address)?).into_bytes(),
            _ => {
                return Err(cs2_script::ScriptError::InvalidStructuredText {
                    offset: cursor,
                    message: "unsupported KCS format conversion",
                });
            }
        };
        append_width(&mut output, &rendered, width, zero_pad);
        if output.len() > 64 * 1024 {
            return Err(cs2_script::ScriptError::InvalidStructuredText {
                offset: cursor,
                message: "KCS formatted output exceeds limit",
            });
        }
    }
    Ok(output)
}

pub(super) fn parse_decimal(bytes: &[u8]) -> Option<usize> {
    if bytes.is_empty() {
        return Some(0);
    }
    bytes.iter().try_fold(0_usize, |value, byte| {
        value.checked_mul(10)?.checked_add(usize::from(byte - b'0'))
    })
}

pub(super) fn append_width(output: &mut Vec<u8>, value: &[u8], width: usize, zero_pad: bool) {
    let padding = width.saturating_sub(value.len()).min(4096);
    if zero_pad && value.first() == Some(&b'-') {
        output.push(b'-');
        output.extend(std::iter::repeat_n(b'0', padding));
        output.extend_from_slice(&value[1..]);
    } else if zero_pad {
        output.extend(std::iter::repeat_n(b'0', padding));
        output.extend_from_slice(value);
    } else {
        output.extend(std::iter::repeat_n(b' ', padding));
        output.extend_from_slice(value);
    }
}

pub(super) fn compare_kcs_strings(left: &[u8], right: &[u8]) -> i32 {
    for index in 0..=left.len().min(right.len()) {
        let left_byte = left.get(index).copied().unwrap_or(0);
        let right_byte = right.get(index).copied().unwrap_or(0);
        if left_byte != right_byte {
            return left_byte as i8 as i32 - right_byte as i8 as i32;
        }
    }
    0
}

pub(super) fn compare_kcs_strings_ascii_insensitive(left: &[u8], right: &[u8]) -> i32 {
    for index in 0..=left.len().min(right.len()) {
        let left_byte = left.get(index).copied().unwrap_or(0).to_ascii_lowercase();
        let right_byte = right.get(index).copied().unwrap_or(0).to_ascii_lowercase();
        if left_byte != right_byte {
            return i32::from(left_byte) - i32::from(right_byte);
        }
    }
    0
}

pub(super) fn write_kcs_terminated(
    vm: &mut Vm,
    target: u32,
    value: &[u8],
    terminators: usize,
) -> cs2_script::Result<()> {
    vm.write_padded(target, value, terminators)
}

pub(super) fn native_state_error(message: &'static str) -> cs2_script::ScriptError {
    cs2_script::ScriptError::InvalidStructuredText { offset: 0, message }
}

pub(super) fn native_state_error_owned(message: impl Into<String>) -> cs2_script::ScriptError {
    cs2_script::ScriptError::HostCallFailed { message: message.into() }
}

pub(super) fn motion_property_groups() -> [(usize, usize); 9] {
    [
        (0, 3),
        (3, 3),
        (6, 3),
        (9, 16),
        (25, 3),
        (28, 1),
        (29, 3),
        (32, 3),
        (35, 1),
    ]
}

pub(super) fn read_motion_properties(vm: &Vm, arguments: &[u32]) -> cs2_script::Result<[u32; 36]> {
    let mut properties = [0_u32; 36];
    for (group, (start, length)) in motion_property_groups().into_iter().enumerate() {
        if group == 5 || group == 8 {
            properties[start] = arguments[group];
            continue;
        }
        let bytes = vm.read(arguments[group], length * 4)?;
        for (target, bytes) in properties[start..start + length]
            .iter_mut()
            .zip(bytes.chunks_exact(4))
        {
            *target = u32::from_le_bytes(bytes.try_into().unwrap());
        }
    }
    Ok(properties)
}

pub(super) fn serialize_motion_snapshot(
    controller: &MotionControllerState,
    now: u32,
) -> cs2_script::Result<Vec<u8>> {
    let mut output = vec![0_u8; 8];
    for task in controller.tasks.values() {
        let name = encoding_rs::SHIFT_JIS.decode(&task.name).0;
        let name = name.encode_utf16().collect::<Vec<_>>();
        if name.len() >= 32 {
            return Err(native_state_error(
                "motion snapshot name exceeds 31 UTF-16 units",
            ));
        }
        let size = 0x454usize
            .checked_add(task.saved_data.len())
            .ok_or_else(|| native_state_error("motion snapshot size overflows"))?;
        let end = output
            .len()
            .checked_add(size)
            .filter(|end| *end <= 64 * 1024 * 1024)
            .ok_or_else(|| native_state_error("motion snapshot exceeds storage limit"))?;
        let start = output.len();
        output.resize(end, 0);
        let record = &mut output[start..end];
        record[..4].copy_from_slice(&(size as u32).to_le_bytes());
        for (index, unit) in name.iter().enumerate() {
            record[4 + index * 2..6 + index * 2].copy_from_slice(&unit.to_le_bytes());
        }
        record[0x44..0x48].copy_from_slice(&(task.group as u32).to_le_bytes());
        for (target, value) in record[0x48..0x448].chunks_exact_mut(4).zip(task.parameters) {
            target.copy_from_slice(&value.to_le_bytes());
        }
        record[0x448..0x44c].copy_from_slice(&(task.saved_data.len() as u32).to_le_bytes());
        record[0x44c..0x450].copy_from_slice(&now.wrapping_sub(task.origin).to_le_bytes());
        record[0x450..0x454].copy_from_slice(&task.snapshot_flags.to_le_bytes());
        record[0x454..].copy_from_slice(&task.saved_data);
    }
    let output_size = output.len() as u32;
    output[..4].copy_from_slice(&output_size.to_le_bytes());
    output[4..8].copy_from_slice(&(controller.tasks.len() as u32).to_le_bytes());
    Ok(output)
}

pub(super) fn snapshot_word(bytes: &[u8], offset: usize) -> cs2_script::Result<u32> {
    bytes
        .get(offset..offset.saturating_add(4))
        .and_then(|value| value.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| native_state_error("motion snapshot DWORD is truncated"))
}

pub(super) fn decode_motion_snapshot_name(record: &[u8]) -> cs2_script::Result<Vec<u8>> {
    let mut units = Vec::new();
    for chunk in record
        .get(4..0x44)
        .ok_or_else(|| native_state_error("motion snapshot name field is truncated"))?
        .chunks_exact(2)
    {
        let unit = u16::from_le_bytes(chunk.try_into().unwrap());
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    if units.len() == 32 {
        return Err(native_state_error(
            "motion snapshot name has no terminating UTF-16 unit",
        ));
    }
    let name = String::from_utf16(&units)
        .map_err(|_| native_state_error("motion snapshot name is invalid UTF-16"))?;
    let (encoded, _, had_errors) = encoding_rs::SHIFT_JIS.encode(&name);
    if had_errors {
        return Err(native_state_error(
            "motion snapshot name cannot be encoded as CP932",
        ));
    }
    Ok(encoded.into_owned())
}

pub(super) fn load_motion_program(
    resources: &ResourceIndex,
    programs: &mut native_tasks::ScriptPrograms,
    name: &[u8],
) -> cs2_script::Result<Option<std::sync::Arc<KcsProgram>>> {
    let name = ScriptTextEncoding::Cp932.decode(trim_nul(name));
    if name.is_empty() {
        return Ok(None);
    }
    let resolved = resources.category_names(b"mot", &name)
        .map_err(|_| native_state_error("motion restore category resolution failed"))?
        .into_iter().next().ok_or_else(|| native_state_error("motion restore category resolved no name"))?;
    let Some(candidate) = resources.resolve_mode_candidate(&resolved, cs2_runtime::resource_router::ResourceMode::LooseFirst)
        .map_err(|_| native_state_error("motion restore resource routing/read failed"))? else {
        return Ok(None);
    };
    programs.load(resources, candidate, "motion restore resource routing/read failed").map(Some)
}

pub(super) fn create_motion_runner(
    program: KcsProgram,
    name: &[u8],
    parameters: &[u32; 256],
    saved_data: &[u8],
    external_value: u32,
    properties: [u32; 36],
    snapshot_flags: u32,
) -> cs2_script::Result<motion_vm::MotionRunner> {
    motion_vm::MotionRunner::from_program(
        motion_vm::MotionProgram::from_program(program)?,
        motion_vm::MotionStart {
            name,
            parameters: *parameters,
            external_value,
            properties,
            base_time: 0,
            saved_data,
            snapshot_flags,
        },
    )
}

pub(super) fn advance_motion_controller(
    controller: &mut MotionControllerState,
    now: u32,
    skip_unstarted: bool,
    finishing: bool,
    services: &mut impl motion_vm::MotionServices,
    budget: usize,
) -> cs2_script::Result<NativeReturn> {
    if controller.pending.as_ref().is_some_and(|pending| pending.finishing != finishing) {
        return Err(native_state_error("motion controller has a different pending invocation"));
    }
    let mut update = controller.pending.take().unwrap_or_else(|| {
        controller.properties = controller.base_properties;
        MotionControllerUpdate {
            now, skip_unstarted, finishing,
            ids: controller.tasks.keys().copied().collect(),
            cursor: 0, updated: false, speed_bits: controller.speed_bits, step_done: false,
        }
    });
    while let Some(&id) = update.ids.get(update.cursor) {
        let Some(task) = controller.tasks.get_mut(&id) else {
            update.cursor += 1;
            continue;
        };
        if !update.step_done {
        let progress = (|| -> cs2_script::Result<Option<motion_vm::MotionProgress>> {
        if !task.runner.is_pending() {
            if !update.finishing && update.now != u32::MAX && task.origin == 0 {
                if update.skip_unstarted {
                    update.cursor += 1;
                    return Ok(None);
                }
                task.origin = update.now;
            }
            task.runner.set_properties(&controller.properties)?;
            task.runner.set_parameters(&task.parameters)?;
            if task.finishing != 0 { task.runner.request_finish()?; }
        }
        let time = if update.now == u32::MAX { u32::MAX } else {
            motion_vm::controller_time(update.now, task.origin, update.speed_bits)
        };
        let progress = if update.finishing {
            task.runner.finish(services, budget)?
        } else {
            task.runner.update(time, services, budget)?
        };
        Ok(Some(progress))
        })();
        let progress = match progress {
            Ok(Some(progress)) => progress,
            Ok(None) => continue,
            Err(error) => {
                controller.pending = Some(update);
                return Err(error);
            }
        };
        if progress == motion_vm::MotionProgress::Yield {
            controller.pending = Some(update);
            return Ok(NativeReturn::Retry);
        }
        if progress == motion_vm::MotionProgress::NotStarted {
            update.cursor += 1;
            continue;
        }
        update.step_done = true;
        }
        let commit = (|| -> cs2_script::Result<()> {
            let state = task.runner.state()?;
            controller.properties = state.properties;
            task.parameters = state.parameters;
            task.elapsed = state.elapsed;
            task.running = state.running as i32;
            task.finishing = state.finishing as i32;
            task.external_value = state.external_value;
            let time = if update.now == u32::MAX { u32::MAX } else {
                motion_vm::controller_time(update.now, task.origin, update.speed_bits)
            };
            task.saved_data = task.runner.snapshot(time, task.group)?.saved_data;
            update.updated = true;
            Ok(())
        })();
        if let Err(error) = commit {
            controller.pending = Some(update);
            return Err(error);
        }
        update.cursor += 1;
        update.step_done = false;
    }
    Ok(NativeReturn::Value(u32::from(update.updated)))
}

pub(super) fn signed_cst_index(value: u32, current: i32) -> i32 {
    if (value as i32) < 0 {
        current
    } else {
        value as i32
    }
}

pub(super) fn normalize_cst_name(name: &mut Vec<u8>) {
    name.truncate(
        name.iter()
            .position(|&byte| byte == 0)
            .unwrap_or(name.len()),
    );
    if let Some(dot) = name.iter().rposition(|byte| *byte == b'.').filter(|index| {
        name[..*index]
            .iter()
            .rposition(|byte| matches!(*byte, b'/' | b'\\'))
            .is_none_or(|slash| slash < *index)
    }) {
        name.truncate(dot);
    }
}

pub(super) fn cst_name_matches(stored: &[u8; 32], requested: &[u8]) -> bool {
    let stored = trim_nul(stored);
    stored.is_empty() || stored.eq_ignore_ascii_case(requested)
}

pub(super) fn cst_detail_set(entry: &mut CstRegistration, position: u32, id: u32, value: &[u8]) {
    let offset = entry.attachments.iter().position(|record| {
        u32::from_le_bytes(record[..4].try_into().unwrap()) == position
            && u32::from_le_bytes(record[4..8].try_into().unwrap()) == id
    });
    let index = offset.unwrap_or_else(|| {
        entry.attachments.push([0; 72]);
        entry.attachments.len() - 1
    });
    let record = &mut entry.attachments[index];
    record[..4].copy_from_slice(&position.to_le_bytes());
    record[4..8].copy_from_slice(&id.to_le_bytes());
    let value = trim_nul(value);
    let length = value.len().min(62);
    record[8..8 + length].copy_from_slice(&value[..length]);
    record[8 + length] = 0;
    if value.len() > 62 {
        record[8 + length + 1] = 0;
    }
}

pub(super) fn cst_detail_get(
    entry: &CstRegistration, position: u32, id: u32,
) -> cs2_script::Result<Option<Vec<u8>>> {
    let exact = entry.attachments.iter().find(|record| {
        u32::from_le_bytes(record[..4].try_into().unwrap()) == position
            && u32::from_le_bytes(record[4..8].try_into().unwrap()) == id
    });
    let record = exact.or_else(|| {
        let previous = entry.attachments.iter()
            .map(|record| u32::from_le_bytes(record[..4].try_into().unwrap()))
            .filter(|&stored| stored < position).max().unwrap_or(0);
        entry
            .attachments
            .iter()
            .find(|record| {
                u32::from_le_bytes(record[4..8].try_into().unwrap()) == id
                    && u32::from_le_bytes(record[..4].try_into().unwrap()) == previous
            })
    });
    let Some(record) = record else { return Ok(None); };
    let length = record[8..].iter().position(|&byte| byte == 0)
        .ok_or_else(|| native_state_error("CST detail record has no string terminator"))?;
    Ok(Some(record[8..8 + length].to_vec()))
}

pub(super) fn cst_string_marker(bytes: &[u8]) -> Option<(usize, u32)> {
    if !bytes.starts_with(b"$str") {
        return None;
    }
    // The optional semicolon is literal source text in the original helpers.
    cst_context_native::integer_prefix(&bytes[4..]).map(|(length, id)| (length + 4, id))
}

pub(super) fn expand_cst_strings(
    input: &[u8],
    strings: &BTreeMap<u32, Vec<u8>>,
) -> cs2_script::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut cursor = 0;
    while cursor < input.len() {
        if let Some((consumed, id)) = cst_string_marker(&input[cursor..]) {
            if let Some(value) = strings.get(&id) {
                output.extend_from_slice(value);
            }
            cursor += consumed;
        } else {
            output.push(input[cursor]);
            cursor += 1;
        }
        if output.len() > 64 * 1024 * 1024 {
            return Err(native_state_error(
                "CST string expansion exceeds storage limit",
            ));
        }
    }
    Ok(output)
}

pub(super) fn cp932_char_width(bytes: &[u8]) -> usize {
    if bytes.len() >= 2
        && matches!(bytes[0], 0x81..=0x9f | 0xe0..=0xef)
        && matches!(bytes[1], 0x40..=0x7e | 0x80..=0xfc)
    {
        2
    } else {
        1
    }
}

pub(super) fn cp932_char_count(bytes: &[u8]) -> usize {
    let mut offset = 0;
    let mut count = 0;
    while offset < bytes.len() {
        offset += cp932_char_width(&bytes[offset..]);
        count += 1;
    }
    count
}

pub(super) fn cp932_truncate_bytes(bytes: &[u8], capacity: usize) -> usize {
    let mut offset = 0;
    while offset < bytes.len() {
        let width = cp932_char_width(&bytes[offset..]);
        if offset.saturating_add(width) >= capacity {
            break;
        }
        offset += width;
    }
    offset
}

pub(super) fn cp932_prefix_chars(bytes: &[u8], count: usize) -> usize {
    let mut offset = 0;
    for _ in 0..count {
        if offset >= bytes.len() {
            break;
        }
        offset += cp932_char_width(&bytes[offset..]);
    }
    offset
}

pub(super) fn cp932_to_utf8(bytes: &[u8]) -> Vec<u8> {
    let mut output = String::new();
    let mut position = 0;
    while let Some(&byte) = bytes.get(position) {
        match byte {
            0x00..=0x80 => output.push(char::from(byte)),
            0xa0 => output.push('\u{f8f0}'),
            0xa1..=0xdf => {
                output.push(char::from_u32(0xff61 + u32::from(byte - 0xa1)).unwrap());
            }
            0xfd..=0xff => {
                output.push(char::from_u32(0xf8f1 + u32::from(byte - 0xfd)).unwrap());
            }
            _ => {
                let end = (position + 2).min(bytes.len());
                if let Some(decoded) = encoding_rs::SHIFT_JIS
                    .decode_without_bom_handling_and_without_replacement(&bytes[position..end])
                {
                    output.push_str(&decoded);
                } else {
                    output.push('\u{30fb}');
                }
                position = end;
                continue;
            }
        }
        position += 1;
    }
    output.into_bytes()
}

pub(super) fn cp932_utf8_native(vm: &mut Vm, arguments: &[u8]) -> cs2_script::Result<NativeReturn> {
    if arguments.len() != 8 {
        return Err(native_state_error(
            "native 1063 requires exactly 8 argument bytes",
        ));
    }
    let target = read_u32(arguments, 0)?;
    let source = vm.read_string(read_u32(arguments, 4)?)?;
    let mut converted = cp932_to_utf8(&source);
    if converted.len() < 256 {
        converted.push(0);
        vm.write(target, &converted)?;
    }
    Ok(NativeReturn::Continue)
}

pub(super) fn utf8_byte_width(bytes: &[u8], offset: usize) -> i32 {
    let Some(&byte) = bytes.get(offset) else {
        return 1;
    };
    let leading = byte.leading_ones();
    match leading {
        0 | 6.. => 1,
        1 => -2,
        _ => {
            for index in 1..leading.saturating_sub(1) as usize {
                if bytes
                    .get(offset.saturating_add(index))
                    .is_none_or(|value| value & 0xc0 != 0x80)
                {
                    return -3;
                }
            }
            leading as i32
        }
    }
}

pub(super) fn utf8_truncate_native(
    vm: &mut Vm,
    address: u32,
    limit: u32,
    by_bytes: bool,
) -> cs2_script::Result<u32> {
    let bytes = vm.read_string(address)?;
    let mut position = 0_u32;
    let mut count = 0_u32;
    let mut visited = BTreeMap::new();
    while (by_bytes || count < limit)
        && bytes
            .get(position as usize)
            .is_some_and(|&value| value != 0)
    {
        if let Some(previous) = visited.insert(position, count) {
            if by_bytes {
                return Err(native_state_error(
                    "UTF-8 byte truncation entered a repeated position",
                ));
            }
            let period = count.wrapping_sub(previous);
            if period == 0 {
                return Err(native_state_error("UTF-8 truncation made no progress"));
            }
            count = count.saturating_add((limit - count) / period * period);
            if count == limit {
                break;
            }
        }
        if visited.len() > 1_000_000 {
            return Err(native_state_error("UTF-8 truncation exceeded the item limit"));
        }
        let width = utf8_byte_width(&bytes, position as usize);
        let next = position.wrapping_add(width as u32);
        if by_bytes && next >= limit {
            break;
        }
        position = next;
        count = count.saturating_add(1);
    }
    vm.write(address.wrapping_add(position), &[0, 0])?;
    Ok(position)
}

pub(super) fn utf8_text_native(
    index: u32,
    arguments: &[u8],
    vm: &mut Vm,
) -> cs2_script::Result<NativeReturn> {
    match index {
        1045 | 1046 if arguments.len() == 8 => {
            let address = read_u32(arguments, 0)?;
            let limit = read_u32(arguments, 4)?;
            Ok(NativeReturn::Value(utf8_truncate_native(
                vm,
                address,
                limit,
                index == 1045,
            )?))
        }
        1045 | 1046 => Err(native_state_error(
            "native 1045/1046 require exactly 8 argument bytes",
        )),
        1051 if arguments.len() == 8 => {
            let source_address = read_u32(arguments, 0)?;
            let query_address = read_u32(arguments, 4)?;
            let source = vm.read_string(source_address)?;
            let query_source = vm.read_string(query_address)?;
            let query = if query_source.len() > 4_000 {
                Vec::new()
            } else {
                let query = cp932_to_utf8(&query_source);
                if String::from_utf8_lossy(&query).encode_utf16().count() >= 260 {
                    return Err(native_state_error(
                        "native 1051 query exceeds the conversion buffer limit",
                    ));
                }
                query
            };
            let mut position = 0_usize;
            while source.get(position).copied().unwrap_or(0) != 0 {
                if source
                    .get(position..position.saturating_add(query.len()))
                    .is_some_and(|value| value == query.as_slice())
                {
                    return Ok(NativeReturn::Value(position as u32));
                }
                let width = utf8_byte_width(&source, position);
                if width <= 0 {
                    break;
                }
                position = position.saturating_add(width as usize);
                if position > 64 * 1024 * 1024 {
                    return Err(native_state_error("native 1051 search exceeded the limit"));
                }
            }
            Ok(NativeReturn::Value(source.len() as u32))
        }
        1051 => Err(native_state_error(
            "native 1051 requires exactly 8 argument bytes",
        )),
        _ => Err(native_state_error("unsupported UTF-8 text native")),
    }
}

pub(super) fn parse_kcs_integer_prefix(bytes: &[u8]) -> Option<u32> {
    let bytes = trim_ascii(bytes);
    let mut cursor = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let negative = bytes.first() == Some(&b'-');
    if !bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let radix = if bytes
        .get(cursor..)
        .is_some_and(|value| value.starts_with(b"0x") || value.starts_with(b"0X"))
    {
        cursor += 2;
        16
    } else {
        10
    };
    let start = cursor;
    while bytes.get(cursor).is_some_and(|value| {
        if radix == 16 {
            value.is_ascii_hexdigit()
        } else {
            value.is_ascii_digit()
        }
    }) {
        cursor += 1;
    }
    if start == cursor || radix == 10 && bytes.get(cursor) == Some(&b'.') {
        return None;
    }
    let mut value =
        u32::from_str_radix(std::str::from_utf8(&bytes[start..cursor]).ok()?, radix).ok()?;
    if negative {
        value = value.wrapping_neg();
    }
    Some(value)
}

pub(super) fn parse_kcs_float_prefix(bytes: &[u8]) -> u32 {
    // Reference docs/kcs.md, ordinary 26: CRT numeric prefix, converted through
    // double before float. Work on ASCII bytes so trailing CP932 is not decoded
    // or included in the numeric token.
    let mut cursor = 0;
    while bytes
        .get(cursor)
        .is_some_and(|&byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c))
    {
        cursor += 1;
    }
    let start = cursor;
    let negative = bytes.get(cursor) == Some(&b'-');
    if matches!(bytes.get(cursor), Some(b'+' | b'-')) {
        cursor += 1;
    }
    if bytes
        .get(cursor..cursor.saturating_add(3))
        .is_some_and(|word| word.eq_ignore_ascii_case(b"nan"))
    {
        return if negative { 0xffff_ffff } else { 0x7fff_ffff };
    }
    if bytes
        .get(cursor..cursor.saturating_add(3))
        .is_some_and(|word| word.eq_ignore_ascii_case(b"inf"))
    {
        return if negative {
            f32::NEG_INFINITY.to_bits()
        } else {
            f32::INFINITY.to_bits()
        };
    }
    if bytes.get(cursor) == Some(&b'0')
        && matches!(bytes.get(cursor + 1), Some(b'x' | b'X'))
    {
        if let Some(value) = parse_kcs_hex_float_prefix(&bytes[cursor + 2..], negative) {
            return (value as f32).to_bits();
        }
        // With no hex digit, the leading decimal zero remains a valid prefix.
    }

    let mut digits = 0;
    while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
        cursor += 1;
        digits += 1;
    }
    if bytes.get(cursor) == Some(&b'.') {
        cursor += 1;
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return 0;
    }
    let mut end = cursor;
    if matches!(bytes.get(cursor), Some(b'e' | b'E')) {
        cursor += 1;
        if matches!(bytes.get(cursor), Some(b'+' | b'-')) {
            cursor += 1;
        }
        let exponent_start = cursor;
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
        if cursor != exponent_start {
            end = cursor;
        }
    }
    std::str::from_utf8(&bytes[start..end])
        .ok()
        .and_then(|text| text.parse::<f64>().ok())
        .map_or(0, |value| (value as f32).to_bits())
}

pub(super) fn parse_kcs_hex_float_prefix(bytes: &[u8], negative: bool) -> Option<f64> {
    let mut cursor = 0;
    let mut fraction = false;
    let mut digits = 0;
    let mut fractional_digits = 0_i64;
    let mut significant_bits = 0_i64;
    let mut kept_bits = 0_u32;
    let mut significand = 0_u64;
    let mut sticky = false;
    loop {
        let Some(&byte) = bytes.get(cursor) else {
            break;
        };
        if byte == b'.' && !fraction {
            fraction = true;
            cursor += 1;
            continue;
        }
        let digit = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'a'..=b'f' => u32::from(byte - b'a') + 10,
            b'A'..=b'F' => u32::from(byte - b'A') + 10,
            _ => break,
        };
        cursor += 1;
        digits += 1;
        fractional_digits += if fraction { 1 } else { 0 };
        if significant_bits == 0 && digit == 0 {
            continue;
        }
        let bits = if significant_bits == 0 {
            u32::BITS - digit.leading_zeros()
        } else {
            4
        };
        significant_bits += i64::from(bits);
        let take = bits.min(64 - kept_bits);
        if take != 0 {
            significand = (significand << take) | u64::from(digit >> (bits - take));
            kept_bits += take;
        }
        let discarded = bits - take;
        if discarded != 0 && digit & ((1_u32 << discarded) - 1) != 0 {
            sticky = true;
        }
    }
    if digits == 0 {
        return None;
    }
    let mut exponent = 0_i64;
    if matches!(bytes.get(cursor), Some(b'p' | b'P')) {
        cursor += 1;
        let exponent_negative = bytes.get(cursor) == Some(&b'-');
        if matches!(bytes.get(cursor), Some(b'+' | b'-')) {
            cursor += 1;
        }
        while let Some(byte) = bytes.get(cursor).filter(|byte| byte.is_ascii_digit()) {
            exponent = exponent
                .saturating_mul(10)
                .saturating_add(i64::from(*byte - b'0'));
            cursor += 1;
        }
        if exponent_negative {
            exponent = -exponent;
        }
    }
    let sign = if negative { 1_u64 << 63 } else { 0 };
    if significant_bits == 0 {
        return Some(f64::from_bits(sign));
    }
    let mut exponent = (significant_bits - 1)
        .saturating_add(exponent)
        .saturating_sub(fractional_digits * 4);
    if exponent > 1023 {
        return Some(f64::from_bits(sign | f64::INFINITY.to_bits()));
    }
    if exponent < -1075 {
        return Some(f64::from_bits(sign));
    }
    let precision = if exponent >= -1022 {
        53
    } else {
        (exponent + 1075) as u32
    };
    // Keep guard/round/sticky information when first rounding to binary64,
    // including subnormal ties; native 26 then rounds binary64 to binary32.
    let mut rounded = if kept_bits <= precision {
        significand << (precision - kept_bits)
    } else {
        let discard = kept_bits - precision;
        let value = u128::from(significand);
        let remainder = value & ((1_u128 << discard) - 1);
        let halfway = 1_u128 << (discard - 1);
        let upper = value >> discard;
        let round_up =
            remainder > halfway || remainder == halfway && (sticky || upper & 1 != 0);
        (upper + if round_up { 1 } else { 0 }) as u64
    };
    let magnitude = if exponent < -1022 {
        rounded
    } else {
        if rounded == 1_u64 << 53 {
            rounded >>= 1;
            exponent += 1;
        }
        if exponent > 1023 {
            f64::INFINITY.to_bits()
        } else {
            (((exponent + 1023) as u64) << 52) | (rounded & ((1_u64 << 52) - 1))
        }
    };
    Some(f64::from_bits(sign | magnitude))
}

pub(super) fn parse_percent_integer(bytes: &[u8]) -> Option<i32> {
    let bytes = trim_ascii(bytes);
    if bytes.last() != Some(&b'%') {
        return None;
    }
    parse_kcs_integer_prefix(&bytes[..bytes.len() - 1]).map(|value| value as i32)
}

pub(super) fn float_to_i32(value: f32) -> i32 {
    if !value.is_finite() || value >= 2_147_483_648.0 || value < -2_147_483_648.0 {
        i32::MIN
    } else {
        value.trunc() as i32
    }
}

pub(super) fn native_scalar(index: u32, first: u32, second: u32) -> u32 {
    // Ordinary 64 returns an integer DWORD, including wrapping i32::MIN.
    // It must bypass the floating-point result encoding below.
    if index == 64 {
        return (first as i32).wrapping_abs() as u32;
    }
    let a = f32::from_bits(first);
    let b = f32::from_bits(second);
    let value = match index {
        50 => a.sin(),
        51 => a.cos(),
        52 => a.tan(),
        53 => a.asin(),
        54 => a.acos(),
        55 => a.atan(),
        56 => a.ceil(),
        57 => a.abs(),
        58 => a.floor(),
        59 => a % b,
        60 => a.sqrt(),
        61 => a.powf(b),
        62 => a * std::f32::consts::PI / 180.0,
        63 => a * 180.0 / std::f32::consts::PI,
        _ => 0.0,
    };
    if value.is_nan() {
        0xffc0_0000
    } else {
        value.to_bits()
    }
}

pub(super) fn parse_separators(input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'\\' && input.get(index + 1) == Some(&b't') {
            output.push(b'\t');
            index += 2;
        } else {
            output.push(input[index]);
            index += 1;
        }
    }
    output
}

pub(super) fn split_bytes(input: &[u8], separators: &[u8]) -> Vec<Vec<u8>> {
    let mut tokens = Vec::new();
    let mut start = 0;
    for (index, byte) in input.iter().enumerate() {
        if separators.contains(byte) {
            tokens.push(input[start..index].to_vec());
            start = index + 1;
        }
    }
    tokens.push(input[start..].to_vec());
    tokens
}

pub(super) fn read_native_expression(
    vm: &Vm,
    cursor: &mut u32,
    separators: &[u8],
) -> cs2_script::Result<Vec<u8>> {
    let mut expression = Vec::new();
    for _ in 0..260 {
        let byte = vm.read_u8(*cursor)?;
        if byte == 0 || separators.contains(&byte) {
            return Ok(expression);
        }
        expression.push(byte);
        *cursor = cursor.wrapping_add(1);
    }
    Err(native_state_error(
        "native 539 expression exceeds 259 bytes",
    ))
}

pub(super) fn format_grouped_integer(value: i32, show_sign: bool) -> String {
    let negative = value < 0;
    let magnitude = if negative {
        (value as i64).unsigned_abs()
    } else {
        value as u32 as u64
    };
    let digits = magnitude.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (index, byte) in digits.bytes().enumerate() {
        if index != 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(byte as char);
    }
    if negative {
        format!("-{grouped}")
    } else if show_sign {
        format!("+{grouped}")
    } else {
        grouped
    }
}

pub(super) fn replace_all_non_overlapping(input: &[u8], find: &[u8], replacement: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    let mut cursor = 0;
    while cursor < input.len() {
        if input
            .get(cursor..cursor.saturating_add(find.len()))
            .is_some_and(|value| value == find)
        {
            output.extend_from_slice(replacement);
            cursor += find.len();
        } else {
            output.push(input[cursor]);
            cursor += 1;
        }
    }
    output
}

pub(super) fn split_kcs_parenthesized(input: &[u8], separators: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    let mut token = Vec::new();
    let mut cursor = 0;
    let mut depth = 0usize;
    while cursor < input.len() {
        let byte = input[cursor];
        if depth == 0 && separators.contains(&byte) {
            if !token.is_empty() {
                output.extend_from_slice(&token);
                output.push(0);
                token.clear();
            }
            cursor += 1;
            continue;
        }
        if byte == b'(' {
            if depth == 0 && !token.is_empty() && token.last().is_some_and(u8::is_ascii_alphabetic)
            {
                output.extend_from_slice(&token);
                output.push(0);
                token.clear();
            }
            depth += 1;
            if input.get(cursor + 1) == Some(&b':') {
                cursor += 2;
                let start = cursor;
                let mut nested = 1usize;
                while cursor < input.len() {
                    match input[cursor] {
                        b'(' => nested += 1,
                        b')' => {
                            nested = nested.saturating_sub(1);
                            if nested == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    cursor += 1;
                }
                token.extend_from_slice(&input[start..cursor.min(input.len())]);
                depth = depth.saturating_sub(1);
                cursor = cursor.saturating_add(1);
                continue;
            }
            token.push(byte);
            cursor += 1;
            continue;
        }
        if byte == b')' && depth > 0 {
            depth -= 1;
        }
        token.push(byte);
        cursor += 1;
    }
    if !token.is_empty() {
        output.extend_from_slice(&token);
        output.push(0);
    }
    output.push(0);
    output
}

pub(super) fn split_kcs_string_table(input: &[u8], separators: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    let mut position = 0;
    while position < input.len() {
        if separators.contains(&input[position]) {
            if output.last().is_some_and(|byte| *byte != 0) {
                output.push(0);
            }
            position += 1;
        } else {
            let width = cp932_char_width(&input[position..]);
            output.extend_from_slice(&input[position..position + width]);
            position += width;
        }
    }
    output.extend_from_slice(&[0, 0]);
    output
}

pub(super) fn encode_string_table(tokens: &[Vec<u8>]) -> Vec<u8> {
    let mut output = Vec::new();
    for token in tokens {
        output.extend_from_slice(token);
        output.push(0);
    }
    output.push(0);
    output
}

pub(super) fn read_string_table(vm: &Vm, address: u32) -> cs2_script::Result<Vec<Vec<u8>>> {
    let mut tokens = Vec::new();
    let mut cursor = address;
    for _ in 0..1_000_000 {
        let token = vm.read_string(cursor)?;
        if token.is_empty() {
            return Ok(tokens);
        }
        cursor = cursor.wrapping_add(token.len() as u32 + 1);
        tokens.push(token);
    }
    Err(cs2_script::ScriptError::InvalidStructuredText {
        offset: address as usize,
        message: "KCS string table exceeds entry limit",
    })
}

pub(super) fn read_f32_vector(vm: &Vm, address: u32) -> cs2_script::Result<[f32; 4]> {
    let bytes = vm.read(address, 16)?;
    let mut vector = [0.0_f32; 4];
    for (target, bytes) in vector.iter_mut().zip(bytes.chunks_exact(4)) {
        *target = f32::from_bits(u32::from_le_bytes(bytes.try_into().unwrap()));
    }
    Ok(vector)
}

pub(super) fn write_f32_vector(vm: &mut Vm, address: u32, vector: [f32; 4]) -> cs2_script::Result<()> {
    let mut bytes = Vec::with_capacity(16);
    for value in vector {
        bytes.extend_from_slice(&value.to_bits().to_le_bytes());
    }
    vm.write(address, &bytes)
}

pub(super) fn read_f32_matrix(vm: &Vm, address: u32) -> cs2_script::Result<[f32; 16]> {
    let bytes = vm.read(address, 64)?;
    let mut matrix = [0.0_f32; 16];
    for (target, bytes) in matrix.iter_mut().zip(bytes.chunks_exact(4)) {
        *target = f32::from_bits(u32::from_le_bytes(bytes.try_into().unwrap()));
    }
    Ok(matrix)
}

pub(super) fn normalize_f32_vector(vector: &mut [f32; 4]) {
    let length_squared = vector
        .iter()
        .copied()
        .fold(0.0_f32, |sum, component| sum + component * component);
    if length_squared == 0.0 {
        *vector = [f32::from_bits(0xffc0_0000); 4];
        return;
    }
    let inverse = length_squared.sqrt().recip();
    for component in vector {
        *component *= inverse;
    }
}

pub(super) fn prepare_spline(vm: &mut Vm, address: u32, count: u32) -> cs2_script::Result<()> {
    if (count.wrapping_sub(1) as i32) < 2 {
        return Ok(());
    }
    let count = usize::try_from(count)
        .map_err(|_| native_state_error("native 320 point count is invalid"))?;
    let byte_length = count
        .checked_mul(20)
        .filter(|length| *length <= 64 * 1024 * 1024)
        .ok_or_else(|| native_state_error("native 320 control points exceed storage limit"))?;
    let mut points = vm
        .read(address, byte_length)?
        .chunks_exact(20)
        .map(|chunk| {
            std::array::from_fn(|index| {
                u32::from_le_bytes(chunk[index * 4..index * 4 + 4].try_into().unwrap())
            })
        })
        .collect::<Vec<[u32; 5]>>();
    let n = count - 1;
    points[0][4] = spline_float(2, points[1][0], points[0][0]);
    points[1][3] = spline_float(4, spline_float(2, points[1][1], points[0][1]), points[0][4]);
    for index in 1..n {
        let interval = spline_float(2, points[index + 1][0], points[index][0]);
        points[index][4] = interval;
        let diagonal = spline_float(1, points[index - 1][4], interval);
        points[index][2] = spline_float(1, diagonal, diagonal);
        points[index + 1][3] = spline_float(
            4,
            spline_float(2, points[index + 1][1], points[index][1]),
            interval,
        );
        points[index][3] = spline_float(2, points[index + 1][3], points[index][3]);
    }
    points[0][2] = points[0][4] ^ 0x8000_0000;
    points[n][2] = points[n - 1][4] ^ 0x8000_0000;
    if count == 3 {
        points[0][3] = 0;
        points[n][3] = 0;
    } else {
        points[0][3] = spline_float(
            2,
            spline_float(4, points[2][3], spline_float(2, points[3][0], points[1][0])),
            spline_float(4, points[1][3], spline_float(2, points[2][0], points[0][0])),
        );
        points[n][3] = spline_float(
            2,
            spline_float(
                4,
                points[n - 1][3],
                spline_float(2, points[n][0], points[n - 2][0]),
            ),
            spline_float(
                4,
                points[n - 2][3],
                spline_float(2, points[n - 1][0], points[n - 3][0]),
            ),
        );
        let square = spline_pow(points[0][4], 2.0_f32.to_bits());
        points[0][3] = spline_float(
            4,
            spline_float(3, square, points[0][3]),
            spline_float(2, points[3][0], points[1][0]),
        );
        let square = spline_pow(points[n - 1][4], 2.0_f32.to_bits());
        points[n][3] = spline_float(
            4,
            spline_float(3, square, points[n][3]),
            spline_float(2, points[n][0], points[n - 3][0]),
        ) ^ 0x8000_0000;
    }
    for index in 1..=n {
        let ratio = spline_float(4, points[index - 1][4], points[index - 1][2]);
        points[index][2] = spline_float(
            2,
            points[index][2],
            spline_float(3, points[index - 1][4], ratio),
        );
        points[index][3] = spline_float(
            2,
            points[index][3],
            spline_float(3, points[index - 1][3], ratio),
        );
    }
    points[n][3] = spline_float(4, points[n][3], points[n][2]);
    for index in (0..n).rev() {
        points[index][3] = spline_float(
            4,
            spline_float(
                2,
                points[index][3],
                spline_float(3, points[index + 1][3], points[index][4]),
            ),
            points[index][2],
        );
    }
    points[n][2] = spline_float(
        1,
        spline_float(
            3,
            spline_float(
                1,
                spline_float(1, points[n][3], points[n][3]),
                points[n - 1][3],
            ),
            points[n - 1][4],
        ),
        spline_float(
            4,
            spline_float(2, points[n][1], points[n - 1][1]),
            points[n - 1][4],
        ),
    );
    for index in 0..n {
        let current = points[index][3];
        let next = points[index + 1][3];
        let interval = points[index][4];
        let slope = spline_float(
            4,
            spline_float(2, points[index + 1][1], points[index][1]),
            interval,
        );
        points[index][2] = spline_float(
            2,
            slope,
            spline_float(
                3,
                spline_float(1, spline_float(1, current, current), next),
                interval,
            ),
        );
        points[index][4] = spline_float(4, spline_float(2, next, current), interval);
        points[index][3] = spline_float(3, current, 3.0_f32.to_bits());
    }
    points[n][4] = points[n - 1][4];
    let bytes = points
        .into_iter()
        .flatten()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    vm.write(address, &bytes)
}

pub(super) fn spline_float(operation: u8, left: u32, right: u32) -> u32 {
    let a = f32::from_bits(left);
    let b = f32::from_bits(right);
    if a.is_nan() {
        return left | 0x0040_0000;
    }
    if b.is_nan() {
        return right | 0x0040_0000;
    }
    let value = match operation {
        1 => a + b,
        2 => a - b,
        3 => a * b,
        4 => a / b,
        _ => unreachable!("spline uses only IEEE add/subtract/multiply/divide"),
    };
    if value.is_nan() {
        0xffc0_0000
    } else {
        value.to_bits()
    }
}

pub(super) fn spline_pow(value: u32, exponent: u32) -> u32 {
    let base = f32::from_bits(value);
    let exponent = f32::from_bits(exponent);
    if base.is_nan() {
        return value | 0x0040_0000;
    }
    if exponent.is_nan() {
        return exponent.to_bits() | 0x0040_0000;
    }
    let result = (base as f64).powf(exponent as f64) as f32;
    if result.is_nan() {
        0xffc0_0000
    } else {
        result.to_bits()
    }
}

pub(super) fn packed_color(value: u32) -> Color {
    Color::rgba(
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
        (value >> 24) as u8,
    )
}

pub(super) fn fill_frame_rect(frame: &RgbaFrame, rect: Rect, color: Color) -> cs2_script::Result<RgbaFrame> {
    let mut pixels = frame.pixels().to_vec();
    let width = frame.width() as i32;
    let height = frame.height() as i32;
    for y in 0..rect.height {
        for x in 0..rect.width {
            let px = rect.x.saturating_add(x as i32);
            let py = rect.y.saturating_add(y as i32);
            if px < 0 || py < 0 || px >= width || py >= height {
                continue;
            }
            let offset = (py as usize * width as usize + px as usize) * 4;
            pixels[offset..offset + 4].copy_from_slice(&[color.r, color.g, color.b, color.a]);
        }
    }
    RgbaFrame::from_rgba8_with_metadata(frame.width(), frame.height(), pixels, frame.metadata())
        .map_err(|_| native_state_error("image rectangle fill failed"))
}

pub(super) fn adjust_rgb_frame(frame: &RgbaFrame, percentages: [u32; 3]) -> cs2_script::Result<RgbaFrame> {
    let mut pixels = frame.pixels().to_vec();
    for pixel in pixels.chunks_exact_mut(4) {
        for channel in 0..3 {
            let value = u32::from(pixel[channel])
                .saturating_mul(percentages[channel])
                .saturating_add(50)
                / 100;
            pixel[channel] = value.min(255) as u8;
        }
    }
    RgbaFrame::from_rgba8_with_metadata(frame.width(), frame.height(), pixels, frame.metadata())
        .map_err(|_| native_state_error("image RGB adjustment failed"))
}

pub(super) fn blur_frame(frame: &RgbaFrame, radius_x: u32, radius_y: u32) -> cs2_script::Result<RgbaFrame> {
    let radius_x = radius_x.min(255) as i32;
    let radius_y = radius_y.min(255) as i32;
    if radius_x == 0 && radius_y == 0 {
        return Ok(frame.clone());
    }
    let width = frame.width() as i32;
    let height = frame.height() as i32;
    let mut horizontal = frame.pixels().to_vec();
    if radius_x > 0 {
        for y in 0..height {
            for x in 0..width {
                let left = (x - radius_x).max(0);
                let right = (x + radius_x).min(width - 1);
                let count = (right - left + 1) as u32;
                let destination = (y as usize * width as usize + x as usize) * 4;
                let mut sums = [0_u32; 4];
                for sample_x in left..=right {
                    let source = (y as usize * width as usize + sample_x as usize) * 4;
                    for channel in 0..4 {
                        sums[channel] = sums[channel]
                            .saturating_add(u32::from(frame.pixels()[source + channel]));
                    }
                }
                for channel in 0..4 {
                    horizontal[destination + channel] = (sums[channel] / count) as u8;
                }
            }
        }
    }
    let source = if radius_x > 0 {
        &horizontal
    } else {
        frame.pixels()
    };
    let mut output = source.to_vec();
    if radius_y > 0 {
        for y in 0..height {
            for x in 0..width {
                let top = (y - radius_y).max(0);
                let bottom = (y + radius_y).min(height - 1);
                let count = (bottom - top + 1) as u32;
                let destination = (y as usize * width as usize + x as usize) * 4;
                let mut sums = [0_u32; 4];
                for sample_y in top..=bottom {
                    let source_offset = (sample_y as usize * width as usize + x as usize) * 4;
                    for channel in 0..4 {
                        sums[channel] = sums[channel]
                            .saturating_add(u32::from(source[source_offset + channel]));
                    }
                }
                for channel in 0..4 {
                    output[destination + channel] = (sums[channel] / count) as u8;
                }
            }
        }
    }
    RgbaFrame::from_rgba8_with_metadata(frame.width(), frame.height(), output, frame.metadata())
        .map_err(|_| native_state_error("image blur failed"))
}
