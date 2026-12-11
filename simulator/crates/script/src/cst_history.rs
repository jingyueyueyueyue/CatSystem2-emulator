//! CST history attachment snapshots (991/992/994), independently implemented
//! from the five-DWORD block and serialized variable contracts.
use std::collections::BTreeMap;
use std::borrow::Cow;
use std::io::Write;
use std::sync::Arc;

use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};

use crate::{Result, ScriptError};

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_ITEMS: usize = 1_000_000;

fn invalid(message: &'static str) -> ScriptError {
    ScriptError::InvalidStructuredText { offset: 0, message }
}

fn word(bytes: &[u8], offset: usize) -> Result<u32> {
    let end = offset.checked_add(4).ok_or_else(|| invalid("CST snapshot offset overflows"))?;
    bytes.get(offset..end).map(|raw| u32::from_le_bytes(raw.try_into().unwrap()))
        .ok_or_else(|| invalid("CST snapshot DWORD is truncated"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySnapshot {
    pub position: u32,
    /// Order and duplicate numeric ids are significant.
    pub numbers: Vec<(u32, u32)>,
    pub strings: BTreeMap<u32, Vec<u8>>,
}

#[derive(Debug, Clone, Copy)]
pub struct HistoryBlock<'a> {
    /// Offset from the start of the complete attachment, for raw-chain trimming.
    pub offset: usize,
    pub position: u32,
    numeric_length: usize,
    string_length: usize,
    compressed: &'a [u8],
}

/// Inspect the relative-pointer chain without decompressing unselected blocks.
/// Each pointer advances beyond its own compressed payload.
pub fn history_blocks(bytes: &[u8]) -> Result<Vec<HistoryBlock<'_>>> {
    let mut blocks = Vec::new();
    visit_history_blocks(bytes, |block| blocks.push(block))?;
    Ok(blocks)
}

fn visit_history_blocks<'a>(bytes: &'a [u8], mut visit: impl FnMut(HistoryBlock<'a>)) -> Result<usize> {
    if bytes.len() > MAX_BYTES { return Err(invalid("CST snapshot chain exceeds 64 MiB")); }
    if bytes.is_empty() { return Ok(0); }
    let mut count = 0;
    let mut offset = 0usize;
    loop {
        if count >= MAX_ITEMS { return Err(invalid("CST snapshot chain has too many blocks")); }
        let data = bytes.get(offset..).ok_or_else(|| invalid("CST snapshot old pointer is invalid"))?;
        let (block, old, end) = read_history_block(data, offset)?;
        visit(block);
        count += 1;
        if old == 0 { break; }
        if old < end { return Err(invalid("CST snapshot old pointer overlaps its payload")); }
        offset = offset.checked_add(old).filter(|&next| next < bytes.len())
            .ok_or_else(|| invalid("CST snapshot old pointer is outside the chain"))?;
    }
    Ok(count)
}

fn read_history_block(data: &[u8], offset: usize) -> Result<(HistoryBlock<'_>, usize, usize)> {
    let old = word(data, 0)? as usize;
    let end = word(data, 4)? as usize;
    let numeric_length = word(data, 8)? as usize;
    let string_length = word(data, 12)? as usize;
    if end < 20 || numeric_length % 8 != 0 || numeric_length / 8 > MAX_ITEMS
        || numeric_length.checked_add(string_length).is_none_or(|length| length > MAX_BYTES)
    {
        return Err(invalid("CST snapshot lengths are invalid"));
    }
    let compressed = data.get(20..end)
        .ok_or_else(|| invalid("CST snapshot compressed body is truncated"))?;
    Ok((HistoryBlock { offset, position: word(data, 16)?, numeric_length, string_length, compressed }, old, end))
}

impl HistoryBlock<'_> {
    pub fn decode(self) -> Result<HistorySnapshot> {
        let length = self.numeric_length.checked_add(self.string_length)
            .filter(|&length| length <= MAX_BYTES)
            .ok_or_else(|| invalid("CST snapshot expanded length exceeds 64 MiB"))?;
        let mut bytes = vec![0; length + 1];
        let mut decoder = Decompress::new(true);
        let status = decoder.decompress(self.compressed, &mut bytes, FlushDecompress::Finish)
            .map_err(|_| invalid("CST snapshot Zlib stream is malformed"))?;
        if status != Status::StreamEnd || decoder.total_out() != length as u64
            || decoder.total_in() != self.compressed.len() as u64
        {
            return Err(invalid("CST snapshot compressed/expanded length does not match"));
        }
        bytes.truncate(length);
        let numbers = bytes[..self.numeric_length].chunks_exact(8)
            .map(|pair| (u32::from_le_bytes(pair[..4].try_into().unwrap()),
                u32::from_le_bytes(pair[4..].try_into().unwrap()))).collect();
        let body = &bytes[self.numeric_length..];
        let count = word(body, 0)? as usize;
        if count > MAX_ITEMS { return Err(invalid("CST snapshot string count exceeds the limit")); }
        let mut cursor = 4usize;
        let mut strings = BTreeMap::new();
        for _ in 0..count {
            let id = word(body, cursor)?;
            cursor += 4;
            let tail = body.get(cursor..).ok_or_else(|| invalid("CST snapshot string is truncated"))?;
            let length = tail.iter().position(|&byte| byte == 0)
                .ok_or_else(|| invalid("CST snapshot string has no terminator"))?;
            strings.entry(id).or_insert_with(|| tail[..length].to_vec());
            cursor += length + 1;
        }
        // The original producer includes eight unwritten bytes at the very
        // end. Their values are not part of the string contents.
        if body.len().saturating_sub(cursor) < 8 {
            return Err(invalid("CST snapshot string trailer is truncated"));
        }
        Ok(HistorySnapshot { position: self.position, numbers, strings })
    }
}

/// Prepend one compressed block and retain the old serialized chain verbatim.
pub fn prepend_history_snapshot(snapshot: &HistorySnapshot, old: &[u8]) -> Result<Vec<u8>> {
    visit_history_blocks(old, |_| {})?;
    let mut output = encode_history_snapshot(snapshot, old.len())?;
    output.extend_from_slice(old);
    Ok(output)
}

fn encode_history_snapshot(snapshot: &HistorySnapshot, old_bytes: usize) -> Result<Vec<u8>> {
    if snapshot.numbers.len() > MAX_ITEMS || snapshot.strings.len() > MAX_ITEMS {
        return Err(invalid("CST snapshot variable count exceeds the limit"));
    }
    let numeric_length = snapshot.numbers.len().checked_mul(8)
        .ok_or_else(|| invalid("CST snapshot numeric length overflows"))?;
    let length = snapshot.strings.values().try_fold(numeric_length + 12, |length, value| {
        length.checked_add(5)?.checked_add(value.len()).filter(|&length| length <= MAX_BYTES)
    }).filter(|&length| length <= MAX_BYTES)
        .ok_or_else(|| invalid("CST snapshot body exceeds 64 MiB"))?;
    let mut body = Vec::with_capacity(length);
    for &(id, value) in &snapshot.numbers {
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&value.to_le_bytes());
    }
    body.extend_from_slice(&(snapshot.strings.len() as u32).to_le_bytes());
    for (&id, value) in &snapshot.strings {
        body.extend_from_slice(&id.to_le_bytes());
        let start = body.len();
        body.resize(start + value.len() + 1, 0);
        let end = value.iter().position(|&byte| byte == 0).unwrap_or(value.len());
        body[start..start + end].copy_from_slice(&value[..end]);
    }
    body.extend_from_slice(&[0; 8]);
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&body).map_err(|_| invalid("CST snapshot compression failed"))?;
    let compressed = encoder.finish().map_err(|_| invalid("CST snapshot compression failed"))?;
    let end = compressed.len().checked_add(20).ok_or_else(|| invalid("CST snapshot length overflows"))?;
    end.checked_add(old_bytes).filter(|&length| length <= MAX_BYTES)
        .ok_or_else(|| invalid("CST snapshot chain exceeds 64 MiB"))?;
    let mut output = Vec::with_capacity(end);
    for value in [if old_bytes == 0 { 0 } else { end as u32 }, end as u32,
        numeric_length as u32, (body.len() - numeric_length) as u32, snapshot.position]
    {
        output.extend_from_slice(&value.to_le_bytes());
    }
    output.extend_from_slice(&compressed);
    Ok(output)
}

/// The shared CST history attachment also accepts opaque CSS bytes. Keep that
/// payload byte-for-byte, with newly captured blocks stored in reverse wire order.
#[derive(Debug, Clone, Default)]
pub struct HistoryAttachment {
    raw: Option<Arc<Vec<u8>>>,
    raw_start: usize,
    raw_blocks: Option<usize>,
    newest: Vec<Arc<Vec<u8>>>,
    newest_bytes: usize,
}

impl From<Vec<u8>> for HistoryAttachment {
    fn from(bytes: Vec<u8>) -> Self {
        Self { raw: (!bytes.is_empty()).then(|| Arc::new(bytes)), ..Default::default() }
    }
}

impl PartialEq for HistoryAttachment {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.wire_parts().flatten().eq(other.wire_parts().flatten())
    }
}

impl Eq for HistoryAttachment {}

impl HistoryAttachment {
    fn raw_bytes(&self) -> &[u8] {
        self.raw.as_deref().map_or(&[], |raw| &raw[self.raw_start..])
    }

    fn wire_parts(&self) -> impl Iterator<Item = &[u8]> {
        self.newest.iter().rev().map(|block| block.as_slice()).chain(std::iter::once(self.raw_bytes()))
    }

    pub fn len(&self) -> usize {
        self.newest_bytes + self.raw_bytes().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn append_wire_bytes(&self, output: &mut Vec<u8>) {
        for part in self.wire_parts() {
            output.extend_from_slice(part);
        }
    }

    pub fn wire_bytes(&self) -> Cow<'_, [u8]> {
        if self.newest.is_empty() {
            return Cow::Borrowed(self.raw_bytes());
        }
        let mut output = Vec::with_capacity(self.len());
        self.append_wire_bytes(&mut output);
        Cow::Owned(output)
    }

    pub fn prepend(&mut self, snapshot: &HistorySnapshot) -> Result<()> {
        let raw_blocks = match self.raw_blocks {
            Some(count) => count,
            None => visit_history_blocks(self.raw_bytes(), |_| {})?,
        };
        if raw_blocks + self.newest.len() >= MAX_ITEMS {
            return Err(invalid("CST snapshot chain has too many blocks"));
        }
        let block = encode_history_snapshot(snapshot, self.len())?;
        self.newest_bytes += block.len();
        self.newest.push(Arc::new(block));
        self.raw_blocks = Some(raw_blocks);
        Ok(())
    }

    pub fn find(&self, mut select: impl FnMut(u32) -> bool) -> Result<Option<HistoryBlock<'_>>> {
        let mut offset = 0;
        for bytes in self.newest.iter().rev() {
            let (block, _, _) = read_history_block(bytes, offset)?;
            if select(block.position) {
                return Ok(Some(block));
            }
            offset += bytes.len();
        }
        let mut found = None;
        visit_history_blocks(self.raw_bytes(), |mut block| {
            if found.is_none() && select(block.position) {
                block.offset += offset;
                found = Some(block);
            }
        })?;
        Ok(found)
    }

    /// Retain the wire suffix starting at an offset returned by `find`.
    pub fn suffix_from_block(&self, offset: usize) -> Option<Self> {
        let mut remaining = offset;
        for (index, bytes) in self.newest.iter().enumerate().rev() {
            if remaining == 0 {
                return Some(Self {
                    raw: self.raw.clone(), raw_start: self.raw_start, raw_blocks: self.raw_blocks,
                    newest: self.newest[..=index].to_vec(), newest_bytes: self.newest_bytes - offset,
                });
            }
            remaining = remaining.checked_sub(bytes.len())?;
        }
        (remaining < self.raw_bytes().len()).then(|| Self {
            raw: self.raw.clone(), raw_start: self.raw_start + remaining, ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_attachment_prepend_and_trim_keep_the_original_wire_bytes() -> Result<()> {
        let snapshot = |position| HistorySnapshot { position, numbers: vec![(7, position)], strings: BTreeMap::new() };
        let mut old = prepend_history_snapshot(&snapshot(2), &[])?;
        old.extend([0x77, 0x66]); // Preserve bytes following the last payload.
        let old = prepend_history_snapshot(&snapshot(5), &old)?;
        let expected = prepend_history_snapshot(&snapshot(8), &old)?;
        let expected = prepend_history_snapshot(&snapshot(12), &expected)?;
        let mut attachment = HistoryAttachment::from(old);
        attachment.prepend(&snapshot(8))?;
        let before = attachment.clone();
        attachment.prepend(&snapshot(12))?;
        assert_eq!(attachment.wire_bytes().as_ref(), expected.as_slice());
        for (limit, position) in [(12, 12), (10, 8), (7, 5), (3, 2)] {
            let block = attachment.find(|position| position <= limit)?.ok_or_else(|| invalid("missing test block"))?;
            assert_eq!(block.decode()?, snapshot(position));
            let suffix = attachment.suffix_from_block(block.offset).ok_or_else(|| invalid("missing test suffix"))?;
            assert_eq!(suffix.wire_bytes().as_ref(), &expected[block.offset..]);
        }
        assert_eq!(before.find(|_| true)?.map(|block| block.position), Some(8));
        assert!(attachment.find(|position| position == 0)?.is_none());
        let mut malformed = HistoryAttachment::from(vec![1, 2, 3]);
        assert!(malformed.find(|_| true).is_err());
        assert!(malformed.prepend(&snapshot(12)).is_err());
        assert_eq!(malformed.wire_bytes().as_ref(), [1, 2, 3]);
        Ok(())
    }
}
