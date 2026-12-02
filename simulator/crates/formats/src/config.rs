use std::borrow::Cow;

use encoding_rs::{Encoding, GB18030, REPLACEMENT, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE};
use thiserror::Error;

const MAX_XML_SIZE: usize = 64 * 1024 * 1024;
const MAX_XML_DEPTH: usize = 256;
const MAX_XML_FIELDS: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlField {
    pub path: Vec<Vec<u8>>,
    pub text: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigXml {
    pub root: Vec<u8>,
    pub fields: Vec<XmlField>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("configuration XML is too large")]
    TooLarge,
    #[error("configuration XML is malformed at byte {0}")]
    Malformed(usize),
    #[error("configuration XML declares an unsupported encoding: {0}")]
    UnsupportedEncoding(String),
    #[error("configuration XML text cannot be decoded with encoding {0}")]
    InvalidEncoding(String),
    #[error("configuration XML has an unclosed element")]
    UnclosedElement,
}

impl ConfigXml {
    /// Read the original encoding label before runtime XML normalization.
    pub fn runtime_declared_encoding(data: &[u8]) -> Result<&[u8], ConfigError> {
        let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
        runtime_declaration(data[..data.len().min(MAX_XML_SIZE)].trim_ascii_start())?
            .1
            .ok_or(ConfigError::Malformed(0))
    }

    /// Runtime XML: optional 1.0 declaration, direct
    /// text normalization, and last-text-wins path merging. The first NUL or
    /// completed root ends input. Fields keep this API's rooted paths; only
    /// `document` is an implicit root for script-facing path queries.
    /// `parse` remains the independent raw/legacy format inspector.
    pub fn parse_runtime(data: &[u8]) -> Result<Self, ConfigError> {
        Self::parse_runtime_with_first_path(data, None)
    }

    /// Opt in to retaining the first element's text at one fully rooted path.
    pub fn parse_runtime_with_first_path(
        data: &[u8],
        first_path: Option<&[&[u8]]>,
    ) -> Result<Self, ConfigError> {
        Self::parse_runtime_fields(data, first_path, None)
    }

    /// Preserve the UTF-8 document's raw display text at the requested depth
    /// and tag. The caller decodes it for display and reports replacements.
    /// Names, markup and all other text still require valid UTF-8.
    pub fn parse_runtime_with_raw_field_text(
        data: &[u8],
        depth: usize,
        tag: &[u8],
    ) -> Result<Self, ConfigError> {
        Self::parse_runtime_fields(data, None, Some((depth, tag)))
    }

    fn parse_runtime_fields(
        data: &[u8],
        first_path: Option<&[&[u8]]>,
        raw_field: Option<(usize, &[u8])>,
    ) -> Result<Self, ConfigError> {
        use std::collections::BTreeMap;
        let text = runtime_xml_utf8(data)?;
        let data = text.as_ref();
        let end = data.iter().position(|&byte| byte == 0).unwrap_or(data.len());
        let limited = end > MAX_XML_SIZE;
        let data = &data[..end.min(MAX_XML_SIZE)];
        let start = data.len() - data.trim_ascii_start().len();
        let mut position = start + runtime_declaration(&data[start..])?.0;
        let mut stack: Vec<(Vec<u8>, Option<usize>)> = Vec::new();
        let mut root = Vec::new();
        let mut fields: Vec<XmlField> = Vec::new();
        let mut indices: BTreeMap<Vec<Vec<u8>>, usize> = BTreeMap::new();
        let mut stored_paths = 0usize;
        let mut validated_until = 0usize;
        while position < data.len() {
            if data[position] != b'<' {
                let next = data[position..].iter().position(|&byte| byte == b'<')
                    .map_or(data.len(), |offset| position + offset);
                let text = &data[position..next];
                if let Some((name, field)) = stack.last() {
                    if raw_field.is_some_and(|(depth, tag)| stack.len() == depth && name == tag) {
                        validate_runtime_utf8(data, validated_until, position)?;
                        validated_until = next;
                    }
                    if let Some(field) = *field {
                        append_runtime_text(&mut fields[field].text, text);
                    }
                } else if !text_is_whitespace(text) {
                    return Err(ConfigError::Malformed(position));
                }
                position = next;
                continue;
            }
            if data[position..].starts_with(b"<!--") {
                position = find_after(data, position + 4, b"-->")?;
                continue;
            }
            if data[position..].starts_with(b"<![CDATA[") {
                let Some((name, field)) = stack.last() else {
                    return Err(ConfigError::Malformed(position));
                };
                let end = find_after(data, position + 9, b"]]>")?;
                if raw_field.is_some_and(|(depth, tag)| stack.len() == depth && name == tag) {
                    validate_runtime_utf8(data, validated_until, position + 9)?;
                    validated_until = end - 3;
                }
                if let Some(field) = *field {
                    append_runtime_text(&mut fields[field].text, &data[position + 9..end - 3]);
                }
                position = end;
                continue;
            }
            if data[position..].starts_with(b"<?")
                && !has_xml_declaration(&data[position..])
            {
                position = find_after(data, position + 2, b"?>")?;
                continue;
            }
            if matches!(data.get(position + 1), Some(b'!' | b'?')) {
                return Err(ConfigError::Malformed(position));
            }
            let close = find_tag_end(data, position)?;
            let body = &data[position + 1..close];
            if let Some(body) = body.strip_prefix(b"/") {
                let body = body.trim_ascii_end();
                if body.is_empty() || body.iter().any(u8::is_ascii_whitespace)
                    || stack.last().is_none_or(|(name, _)| name.as_slice() != body)
                {
                    return Err(ConfigError::Malformed(position));
                }
                stack.pop();
                position = close + 1;
                if stack.is_empty() {
                    validate_runtime_utf8(data, validated_until, position)?;
                    return Ok(Self { root, fields });
                }
                continue;
            }
            let (name, self_closing) = parse_start_tag(body, position)?;
            if name.len() > 511 { return Err(ConfigError::TooLarge); }
            if stack.len() == MAX_XML_DEPTH { return Err(ConfigError::TooLarge); }
            if stack.is_empty() { root.clone_from(&name); }
            let mut path: Vec<_> = stack.iter().map(|(name, _)| name.clone()).collect();
            path.push(name.clone());
            let field = if let Some(&field) = indices.get(&path) {
                if first_path.is_some_and(|first| path.iter().map(Vec::as_slice).eq(first.iter().copied())) {
                    None
                } else {
                    // Descendant fields are separate map entries and survive.
                    fields[field].text.clear();
                    Some(field)
                }
            } else {
                if fields.len() == MAX_XML_FIELDS { return Err(ConfigError::TooLarge); }
                let size = path.iter().map(Vec::len).sum::<usize>();
                stored_paths = stored_paths.checked_add(size).filter(|&size| size <= MAX_XML_SIZE)
                    .ok_or(ConfigError::TooLarge)?;
                let field = fields.len();
                indices.insert(path.clone(), field);
                fields.push(XmlField { path, text: Vec::new() });
                Some(field)
            };
            position = close + 1;
            if self_closing {
                if stack.is_empty() {
                    validate_runtime_utf8(data, validated_until, position)?;
                    return Ok(Self { root, fields });
                }
                continue;
            }
            stack.push((name, field));
        }
        if limited { return Err(ConfigError::TooLarge); }
        if !stack.is_empty() { return Err(ConfigError::UnclosedElement); }
        Err(ConfigError::Malformed(position))
    }

    /// Parses XML structure while preserving text and names as their original bytes.
    ///
    /// This supports the ASCII XML markup and raw CP932/GB2312/UTF-8 text used
    /// in startup and sound configuration files; entities remain literal.
    pub fn parse(data: &[u8]) -> Result<Self, ConfigError> {
        if data.len() > MAX_XML_SIZE {
            return Err(ConfigError::TooLarge);
        }
        let mut position = 0usize;
        let mut stack: Vec<(Vec<u8>, usize)> = Vec::new();
        let mut root = Vec::new();
        let mut fields: Vec<XmlField> = Vec::new();

        while position < data.len() {
            if data[position] != b'<' {
                let end = data[position..]
                    .iter()
                    .position(|&byte| byte == b'<')
                    .map_or(data.len(), |relative| position + relative);
                if !stack.is_empty() {
                    let text = &data[position..end];
                    if !text.is_empty() {
                        fields[stack.last().unwrap().1].text.extend_from_slice(text);
                    }
                } else if !text_is_whitespace(&data[position..end]) {
                    return Err(ConfigError::Malformed(position));
                }
                position = end;
                continue;
            }

            if data[position..].starts_with(b"<!--") {
                position = find_after(data, position + 4, b"-->")?;
                continue;
            }
            if data[position..].starts_with(b"<?") {
                position = find_after(data, position + 2, b"?>")?;
                continue;
            }
            if data[position..].starts_with(b"<![CDATA[") {
                let end = find_after(data, position + 9, b"]]>")?;
                if stack.is_empty() {
                    return Err(ConfigError::Malformed(position));
                }
                let text = &data[position + 9..end - 3];
                fields[stack.last().unwrap().1].text.extend_from_slice(text);
                position = end;
                continue;
            }
            if data[position..].starts_with(b"<!") {
                return Err(ConfigError::Malformed(position));
            }

            let close = find_tag_end(data, position)?;
            let mut body = &data[position + 1..close];
            if body.first() == Some(&b'/') {
                body = &body[1..];
                body = body.trim_ascii();
                let name_end = body
                    .iter()
                    .position(u8::is_ascii_whitespace)
                    .unwrap_or(body.len());
                if name_end == 0 || !body[name_end..].trim_ascii().is_empty() {
                    return Err(ConfigError::Malformed(position));
                }
                let name = &body[..name_end];
                if stack.last().is_none_or(|(current, _)| current != name) {
                    return Err(ConfigError::Malformed(position));
                }
                stack.pop();
                position = close + 1;
                continue;
            }

            let (name, self_closing) = parse_start_tag(body, position)?;
            if stack.is_empty() {
                if !root.is_empty() {
                    return Err(ConfigError::Malformed(position));
                }
                root.clone_from(&name);
            }
            if stack.len() == MAX_XML_DEPTH || fields.len() == MAX_XML_FIELDS {
                return Err(ConfigError::TooLarge);
            }
            let mut path = stack
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            path.push(name.clone());
            let field = if let Some(index) = fields.iter().position(|field| field.path == path) {
                fields[index].text.clear();
                index
            } else {
                let index = fields.len();
                fields.push(XmlField {
                    path,
                    text: Vec::new(),
                });
                index
            };
            stack.push((name, field));
            if self_closing {
                stack.pop();
            }
            position = close + 1;
        }

        if !stack.is_empty() {
            return Err(ConfigError::UnclosedElement);
        }
        if root.is_empty() {
            return Err(ConfigError::Malformed(0));
        }
        Ok(Self { root, fields })
    }

    pub fn text(&self, path: &[&[u8]]) -> Option<&[u8]> {
        self.fields
            .iter()
            .find(|field| {
                field
                    .path
                    .iter()
                    .map(Vec::as_slice)
                    .eq(path.iter().copied())
            })
            .map(|field| field.text.as_slice())
    }

    /// Read an untrimmed, wrapping integer prefix. A point immediately after
    /// decimal digits invalidates the value; hexadecimal prefixes stop there.
    /// Only a missing field uses `default`, not empty or invalid text.
    pub fn integer(&self, path: &[&[u8]], default: i32) -> i32 {
        self.text(path).map_or(default, parse_integer_prefix)
    }
}

fn validate_runtime_utf8(data: &[u8], start: usize, end: usize) -> Result<(), ConfigError> {
    std::str::from_utf8(&data[start..end]).map(|_| ())
        .map_err(|error| ConfigError::Malformed(start + error.valid_up_to()))
}

fn runtime_xml_utf8(data: &[u8]) -> Result<Cow<'_, [u8]>, ConfigError> {
    let (wide_width, little_endian, bom_size) = match data {
        [0xff, 0xfe, 0, 0, ..] => (4, true, 4),
        [0, 0, 0xfe, 0xff, ..] => (4, false, 4),
        [b'<', 0, 0, 0, ..] => (4, true, 0),
        [0, 0, 0, b'<', ..] => (4, false, 0),
        [0xff, 0xfe, ..] => (2, true, 2),
        [0xfe, 0xff, ..] => (2, false, 2),
        [b'<', 0, ..] => (2, true, 0),
        [0, b'<', ..] => (2, false, 0),
        _ => (0, false, 0),
    };
    if wide_width != 0 {
        let data = &data[bom_size..];
        let end = data[..data.len().min(MAX_XML_SIZE)]
            .chunks_exact(wide_width)
            .position(|unit| unit.iter().all(|&byte| byte == 0))
            .map(|index| index * wide_width)
            .unwrap_or(data.len());
        if end > MAX_XML_SIZE {
            return Err(ConfigError::TooLarge);
        }
        let data = &data[..end];
        if wide_width == 2 {
            let encoding = if little_endian { UTF_16LE } else { UTF_16BE };
            return decode_xml(data, encoding)
                .map(|text| Cow::Owned(text.into_owned().into_bytes()))
                .ok_or_else(|| ConfigError::InvalidEncoding(encoding.name().into()));
        }
        let invalid = || ConfigError::InvalidEncoding("UTF-32".into());
        let units = data.chunks_exact(4);
        if !units.remainder().is_empty() {
            return Err(invalid());
        }
        let mut text = String::new();
        for unit in units {
            let unit = unit.try_into().map_err(|_| invalid())?;
            let value = if little_endian { u32::from_le_bytes(unit) } else { u32::from_be_bytes(unit) };
            text.push(char::from_u32(value).ok_or_else(invalid)?);
        }
        return Ok(Cow::Owned(text.into_bytes()));
    }
    if let Some(data) = data.strip_prefix(b"\xef\xbb\xbf") {
        return Ok(Cow::Borrowed(data));
    }
    let (_, label) = runtime_declaration(data[..data.len().min(MAX_XML_SIZE)].trim_ascii_start())?;
    let Some(label) = label else {
        return Ok(Cow::Borrowed(data));
    };
    let encoding = if label.eq_ignore_ascii_case(b"cp932") {
        Some(SHIFT_JIS)
    } else {
        Encoding::for_label(label)
    }
    .filter(|encoding| ![REPLACEMENT, UTF_16BE, UTF_16LE].contains(encoding))
    .ok_or_else(|| ConfigError::UnsupportedEncoding(String::from_utf8_lossy(label).into_owned()))?;
    if encoding == UTF_8 {
        return Ok(Cow::Borrowed(data));
    }
    let end = data[..data.len().min(MAX_XML_SIZE)].iter().position(|&byte| byte == 0)
        .unwrap_or(data.len());
    if end > MAX_XML_SIZE {
        return Err(ConfigError::TooLarge);
    }
    let data = &data[..end];
    // Some edited configs keep the original declaration when saved as Unicode
    // or GB18030. Only try these encodings after a strict declared decode fails.
    let text = decode_xml(data, encoding)
        .or_else(|| decode_xml(data, UTF_8))
        .or_else(|| (encoding == SHIFT_JIS).then(|| decode_xml(data, GB18030)).flatten())
        .ok_or_else(|| ConfigError::InvalidEncoding(encoding.name().into()))?;
    Ok(match text {
        Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
        Cow::Owned(text) => Cow::Owned(text.into_bytes()),
    })
}

fn decode_xml<'a>(data: &'a [u8], encoding: &'static Encoding) -> Option<Cow<'a, str>> {
    encoding.decode_without_bom_handling_and_without_replacement(data)
}

fn has_xml_declaration(data: &[u8]) -> bool {
    data.starts_with(b"<?xml") && data.get(5).is_some_and(u8::is_ascii_whitespace)
}

fn runtime_declaration(data: &[u8]) -> Result<(usize, Option<&[u8]>), ConfigError> {
    if !has_xml_declaration(data) {
        return Ok((0, None));
    }
    let end = find_after(data, 5, b"?>")?;
    let body = &data[5..end - 2];
    let mut cursor = 0;
    let mut version = None;
    let mut encoding = None;
    while cursor < body.len() {
        if !body[cursor].is_ascii_whitespace() { return Err(ConfigError::Malformed(5 + cursor)); }
        while body.get(cursor).is_some_and(u8::is_ascii_whitespace) { cursor += 1; }
        if cursor == body.len() { break; }
        let start = cursor;
        while body.get(cursor).is_some_and(|byte| !byte.is_ascii_whitespace() && *byte != b'=') {
            cursor += 1;
        }
        let name = &body[start..cursor];
        if name.is_empty() { return Err(ConfigError::Malformed(5 + cursor)); }
        while body.get(cursor).is_some_and(u8::is_ascii_whitespace) { cursor += 1; }
        if body.get(cursor) != Some(&b'=') { return Err(ConfigError::Malformed(5 + cursor)); }
        cursor += 1;
        while body.get(cursor).is_some_and(u8::is_ascii_whitespace) { cursor += 1; }
        let quote = *body.get(cursor).ok_or(ConfigError::Malformed(5 + cursor))?;
        if !matches!(quote, b'\'' | b'"') { return Err(ConfigError::Malformed(5 + cursor)); }
        cursor += 1;
        let start = cursor;
        while body.get(cursor).is_some_and(|&byte| byte != quote) { cursor += 1; }
        if cursor == body.len() { return Err(ConfigError::Malformed(5 + cursor)); }
        let value = &body[start..cursor];
        match name {
            b"version" if version.is_none() => version = Some(value),
            b"encoding" if encoding.is_none() => encoding = Some(value),
            b"version" | b"encoding" => return Err(ConfigError::Malformed(5 + start)),
            _ => {}
        }
        cursor += 1;
    }
    if version != Some(b"1.0".as_slice()) {
        return Err(ConfigError::Malformed(0));
    }
    Ok((end, encoding))
}

fn append_runtime_text(target: &mut Vec<u8>, text: &[u8]) {
    let mut cursor = 0;
    while cursor < text.len() {
        match text[cursor] {
            b'\r' if text.get(cursor + 1) == Some(&b'\n') => { target.push(b' '); cursor += 2; }
            b'\n' | b'\t' => { target.push(b' '); cursor += 1; }
            byte => { target.push(byte); cursor += 1; }
        }
    }
}

fn find_after(data: &[u8], start: usize, delimiter: &[u8]) -> Result<usize, ConfigError> {
    data[start..]
        .windows(delimiter.len())
        .position(|window| window == delimiter)
        .map(|relative| start + relative + delimiter.len())
        .ok_or(ConfigError::Malformed(start))
}

fn text_is_whitespace(data: &[u8]) -> bool {
    data.iter().all(u8::is_ascii_whitespace)
}

fn find_tag_end(data: &[u8], start: usize) -> Result<usize, ConfigError> {
    let mut quote = None;
    for (offset, &byte) in data.iter().enumerate().skip(start + 1) {
        match quote {
            Some(delimiter) if byte == delimiter => quote = None,
            Some(_) => {}
            None if byte == b'\'' || byte == b'"' => quote = Some(byte),
            None if byte == b'<' => return Err(ConfigError::Malformed(offset)),
            None if byte == b'>' => return Ok(offset),
            None => {}
        }
    }
    Err(ConfigError::Malformed(start))
}

fn parse_start_tag(body: &[u8], offset: usize) -> Result<(Vec<u8>, bool), ConfigError> {
    let body = body.trim_ascii_end();
    let self_closing = body.last() == Some(&b'/');
    let body = if self_closing {
        &body[..body.len() - 1]
    } else {
        body
    };
    let name_end = body
        .iter()
        .position(u8::is_ascii_whitespace)
        .unwrap_or(body.len());
    if name_end == 0
        || body[..name_end]
            .iter()
            .any(|byte| matches!(*byte, b'/' | b'=' | b'<' | b'>'))
    {
        return Err(ConfigError::Malformed(offset));
    }

    let name = body[..name_end].to_vec();
    let mut cursor = name_end;
    while cursor < body.len() {
        while body.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        if cursor == body.len() {
            break;
        }
        let attribute_start = cursor;
        while body.get(cursor).is_some_and(|byte| {
            !byte.is_ascii_whitespace() && !matches!(*byte, b'=' | b'/' | b'<' | b'>')
        }) {
            cursor += 1;
        }
        if cursor == attribute_start {
            return Err(ConfigError::Malformed(offset));
        }
        while body.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        if body.get(cursor) != Some(&b'=') {
            return Err(ConfigError::Malformed(offset));
        }
        cursor += 1;
        while body.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        let delimiter = *body.get(cursor).ok_or(ConfigError::Malformed(offset))?;
        if delimiter != b'\'' && delimiter != b'"' {
            return Err(ConfigError::Malformed(offset));
        }
        cursor += 1;
        let value_start = cursor;
        while body
            .get(cursor)
            .is_some_and(|&byte| byte != delimiter && byte != b'<')
        {
            cursor += 1;
        }
        if cursor == body.len() || body.get(cursor) != Some(&delimiter) {
            return Err(ConfigError::Malformed(offset + value_start));
        }
        cursor += 1;
    }
    Ok((name, self_closing))
}

/// CatSystem's shared integer parser (NEKO6a4db0): optional sign, decimal
/// or hexadecimal prefix, DWORD wrapping and decimal-point rejection.
pub fn parse_integer_prefix(bytes: &[u8]) -> i32 {
    let mut input = bytes;
    let negative = match input.first() {
        Some(b'-') => {
            input = &input[1..];
            true
        }
        Some(b'+') => {
            input = &input[1..];
            false
        }
        _ => false,
    };
    let (digits, radix) = if input.starts_with(b"0x") || input.starts_with(b"0X") {
        (&input[2..], 16)
    } else {
        (input, 10)
    };
    let digit_count = digits
        .iter()
        .position(|byte| match radix {
            16 => !byte.is_ascii_hexdigit(),
            _ => !byte.is_ascii_digit(),
        })
        .unwrap_or(digits.len());
    // Original XML integer conversion rejects a decimal point directly
    // after its digit run, even when the rest would be an ordinary suffix.
    // Hexadecimal conversion keeps the already consumed integer instead.
    if radix == 10 && digits.get(digit_count) == Some(&b'.') {
        return 0;
    }
    let value = digits[..digit_count]
        .iter()
        .fold(0u32, |value, &byte| {
            let digit = if byte.is_ascii_digit() {
                (byte - b'0') as u32
            } else {
                (byte.to_ascii_lowercase() - b'a' + 10) as u32
            };
            value.wrapping_mul(radix).wrapping_add(digit)
        });
    (if negative {
        value.wrapping_neg()
    } else {
        value
    }) as i32
}

#[cfg(test)]
mod tests {
    use super::{ConfigError, ConfigXml};

    const BOOT: &[&[u8]] = &[b"document", b"sysstr", b"boot"];

    #[test]
    fn runtime_xml_falls_back_from_shift_jis_to_gb18030() {
        let bytes = b"<?xml version=\"1.0\" encoding=\"Shift_JIS\"?>\r\n\
            <document><title>\xd5\xbd\xb9\xfa\x95\x32\x82\x36</title></document>";
        let xml = ConfigXml::parse_runtime(bytes).unwrap();
        assert_eq!(xml.text(&[b"document", b"title"]), Some("战国𠀀".as_bytes()));
        assert_eq!(
            ConfigXml::runtime_declared_encoding(bytes).unwrap(),
            b"Shift_JIS",
        );
    }

    #[test]
    fn runtime_xml_accepts_unicode_byte_orders_and_common_markup() {
        let source = "<?xml version='1.0'?><!-- header --><?style version='1'?>\
            <document><title><![CDATA[月<&]]></title><empty /></document>";
        let expected = ConfigXml::parse_runtime(source.as_bytes()).unwrap();
        assert_eq!(expected.text(&[b"document", b"title"]), Some("月<&".as_bytes()));
        assert_eq!(expected.text(&[b"document", b"empty"]), Some(b"".as_slice()));
        let mut utf8_bom = b"\xef\xbb\xbf".to_vec();
        utf8_bom.extend_from_slice(source.as_bytes());
        assert_eq!(ConfigXml::parse_runtime(&utf8_bom).unwrap(), expected);

        let utf16_le: Vec<_> = source.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        assert_eq!(ConfigXml::parse_runtime(&utf16_le).unwrap(), expected);
        let mut utf16_be = vec![0xfe, 0xff];
        utf16_be.extend(source.encode_utf16().chain([0]).flat_map(u16::to_be_bytes));
        assert_eq!(ConfigXml::parse_runtime(&utf16_be).unwrap(), expected);
        let utf32_be: Vec<_> = source.chars().map(u32::from).flat_map(u32::to_be_bytes).collect();
        assert_eq!(ConfigXml::parse_runtime(&utf32_be).unwrap(), expected);
    }

    #[test]
    fn runtime_xml_accepts_standard_encoding_labels_and_reports_unknown_labels() {
        let bytes = b"<?xml version='1.0' encoding='windows-1252'?><document><title>Caf\xe9</title></document>";
        assert_eq!(
            ConfigXml::parse_runtime(bytes).unwrap().text(&[b"document", b"title"]),
            Some("Café".as_bytes()),
        );
        assert!(matches!(
            ConfigXml::parse_runtime(b"<?xml version='1.0' encoding='unknown'?><document/>"),
            Err(ConfigError::UnsupportedEncoding(_))
        ));
    }

    #[test]
    fn runtime_first_path_preserves_only_the_selected_duplicate() {
        let bytes = b"<?xml version='1.0' encoding='Shift_JIS'?>\
            <document><sysstr><boot>200</boot><boot>500<child>ok</child></boot>\
            <other>1</other><other>2</other></sysstr><boot>3</boot><boot>4</boot></document>";
        let default = ConfigXml::parse_runtime(bytes).unwrap();
        let mut selected = ConfigXml::parse_runtime_with_first_path(bytes, Some(BOOT)).unwrap();
        assert_eq!(default.integer(BOOT, -1), 500);
        assert_eq!(selected.integer(BOOT, -1), 200);
        assert_eq!(selected.text(&[b"document", b"sysstr", b"boot", b"child"]), Some(b"ok".as_slice()));
        assert_eq!(selected.integer(&[b"document", b"sysstr", b"movie"], -1), -1);
        let boot = selected.fields.iter_mut().find(|field| {
            field.path.iter().map(Vec::as_slice).eq(BOOT.iter().copied())
        }).unwrap();
        boot.text = b"500".to_vec();
        assert_eq!(selected, default);
    }

    #[test]
    fn runtime_first_path_keeps_empty_first_element_and_validates_later_elements() {
        let bytes = b"<?xml version='1.0' encoding='UTF-8'?>\
            <document><sysstr><boot></boot><boot>500</boot></sysstr></document>";
        let selected = ConfigXml::parse_runtime_with_first_path(bytes, Some(BOOT)).unwrap();
        assert_eq!(selected.text(BOOT), Some(b"".as_slice()));
        assert_eq!(selected.integer(BOOT, -1), 0);

        let malformed = b"<?xml version='1.0' encoding='UTF-8'?>\
            <document><sysstr><boot>200</boot><boot>500</bad></sysstr></document>";
        assert!(matches!(
            ConfigXml::parse_runtime_with_first_path(malformed, Some(BOOT)),
            Err(ConfigError::Malformed(_))
        ));
    }
}
