use anyhow::{Result, bail};
use cs2_renderer::Rect;

use super::ScriptTextEncoding;

pub(super) fn split_target<'a>(
    bytes: &'a [u8],
    encoding: Option<ScriptTextEncoding>,
    malformed: &'static str,
) -> Result<(&'a [u8], Option<&'a [u8]>)> {
    let mut offset = 0;
    while let Some(&byte) = bytes.get(offset) {
        if byte == b'[' {
            if bytes.last() != Some(&b']') {
                bail!(malformed);
            }
            return Ok((&bytes[..offset], Some(&bytes[offset + 1..bytes.len() - 1])));
        }
        let lead = match encoding {
            Some(ScriptTextEncoding::Cp932) => matches!(byte, 0x81..=0x9f | 0xe0..=0xfc),
            Some(ScriptTextEncoding::Gbk) => matches!(byte, 0x81..=0xfe),
            Some(ScriptTextEncoding::Utf8) | None => false,
        };
        offset += if lead { 2 } else { 1 };
    }
    Ok((bytes, None))
}

pub(super) fn decode_name(
    bytes: &[u8],
    encoding: ScriptTextEncoding,
    malformed: &'static str,
) -> Result<String> {
    let codec = match encoding {
        ScriptTextEncoding::Cp932 => encoding_rs::SHIFT_JIS,
        ScriptTextEncoding::Gbk => encoding_rs::GBK,
        ScriptTextEncoding::Utf8 => encoding_rs::UTF_8,
    };
    let (text, invalid) = codec.decode_without_bom_handling(bytes);
    if invalid {
        bail!(malformed);
    }
    Ok(text.into_owned())
}

pub(super) fn intersect_clip(left: Rect, right: Rect) -> Rect {
    let x = left.x.max(right.x);
    let y = left.y.max(right.y);
    let end_x = (i64::from(left.x) + i64::from(left.width))
        .min(i64::from(right.x) + i64::from(right.width));
    let end_y = (i64::from(left.y) + i64::from(left.height))
        .min(i64::from(right.y) + i64::from(right.height));
    Rect::new(
        x,
        y,
        (end_x - i64::from(x)).max(0) as u32,
        (end_y - i64::from(y)).max(0) as u32,
    )
}
