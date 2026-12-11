//! FES string and tips tables expose numbered rows of message bytes.
use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use anyhow::{Context, Result};
use cs2_runtime::{FesDispatch, FesObjectKind};
use cs2_script::{ExpressionState, FesEvent};

use crate::fes_driver::{FesDriverEffect, FesScriptDriver};
use crate::{LoggingHost, ScriptTextEncoding, fes_media, trim_nul};
use crate::resource_preload::ResourceStamp;

#[derive(Default)]
pub(crate) struct TableCache {
    entries: VecDeque<(ResourceStamp, bool, Arc<Table>)>,
}

struct Table {
    bytes: Vec<u8>,
    encoding: ScriptTextEncoding,
    rows: BTreeMap<i32, usize>,
}

impl Table {
    fn parse(mut bytes: Vec<u8>, tips: bool) -> Self {
        let encoding = if bytes.starts_with(b"\xef\xbb\xbf") {
            bytes.drain(..3);
            ScriptTextEncoding::Utf8
        } else {
            ScriptTextEncoding::Cp932
        };
        bytes.truncate(trim_nul(&bytes).len());
        let mut rows = BTreeMap::new();
        let mut remaining = bytes.as_slice();
        let mut offset = 0;
        while let Some(line) = next_line(&mut remaining) {
            let key = if tips { tips_fields(line).map(|(key, _, _)| key) }
                else { row_fields(line).map(|(key, _)| key) };
            if let Some(key) = key {
                rows.entry(key).or_insert(offset);
            }
            offset = bytes.len() - remaining.len();
        }
        Self { bytes, encoding, rows }
    }

    fn row_tail(&self, row: i32) -> &[u8] {
        self.rows.get(&row).map_or(&[], |&offset| &self.bytes[offset..])
    }
}

pub(super) fn apply_effect(
    host: &mut LoggingHost<'_>,
    driver: &mut FesScriptDriver,
    effect: &FesDriverEffect,
    shared: &mut ExpressionState,
) -> Result<bool> {
    let is_table = |name: &[u8]| {
        driver.adapter.object(name).is_some_and(|object| {
            matches!(object.definition.kind, FesObjectKind::StringTable | FesObjectKind::Tips)
        })
    };
    let command = match effect {
        FesDriverEffect::Initialize { event: FesEvent::CreateObject(definition), .. } => {
            return Ok(definition.kind.eq_ignore_ascii_case(b"STRTABLE")
                || definition.kind.eq_ignore_ascii_case(b"TIPS"));
        }
        FesDriverEffect::Initialize { dispatch: FesDispatch::ObjectInitialized { name, .. }, .. } => {
            return Ok(is_table(name));
        }
        FesDriverEffect::Command(command) => command,
        _ => return Ok(false),
    };
    let [target, verb, operands @ ..] = command.parameters.as_slice() else {
        return Ok(false);
    };
    if !verb.eq_ignore_ascii_case(b"get") {
        return Ok(false);
    }
    let Ok((name, index)) = fes_media::split_target(target, host.execution.text_encoding) else {
        return Ok(false);
    };
    if !is_table(name) {
        return Ok(false);
    }
    let current = command.context.current;
    let bank = index
        .map(|index| driver.evaluate_parameter(index, current, shared))
        .transpose()?
        .unwrap_or(0) as usize;
    let Some(definition) = driver.adapter.object_bank_definition(name, bank) else {
        driver.fallback_command(command, shared)?;
        return Ok(true);
    };
    let kind = definition.kind;
    if !matches!(kind, FesObjectKind::StringTable | FesObjectKind::Tips) {
        return Ok(false);
    }
    let bank = driver.adapter.object_bank(name, bank).context("FES text table bank is unavailable")?;
    // The adapter owns all applied initializers and restores them with the
    // driver checkpoint. Reading the FILE binding needs no separate state.
    let path = bank.initializers.iter().rev()
        .find(|field| field.column.eq_ignore_ascii_case(b"FILE"))
        .map(|field| host.execution.text_encoding.decode(trim_nul(&field.value)));
    let Some(path) = path.filter(|path| !path.is_empty()) else {
        return Ok(true);
    };
    let [row, second, third] = operands else {
        anyhow::bail!("FES {:?} get expects three operands", kind);
    };
    // Resolve and read before evaluating the operands so a resource read
    // failure does not replay their expression side effects on retry.
    let candidate = host.resources.resolve(&path)?;
    let tips = kind == FesObjectKind::Tips;
    let data = if let Some(candidate) = candidate {
        let stamp = ResourceStamp::observe(candidate);
        let cache = &mut host.data_services.tasks.fes.string_tables.entries;
        let cached = stamp.as_ref().and_then(|stamp| cache.iter().position(|entry|
            entry.0 == *stamp && entry.1 == tips));
        if let Some(entry) = cached.and_then(|index| cache.remove(index)) {
            let data = Arc::clone(&entry.2);
            cache.push_back(entry);
            data
        } else {
            let data = Arc::new(Table::parse(host.resources.read_candidate(candidate)?, tips));
            if data.bytes.len() <= 2 * 1024 * 1024
                && let Some(stamp) = stamp.filter(|stamp| ResourceStamp::observe(candidate).as_ref() == Some(stamp))
            {
                if cache.len() == 4 { cache.pop_front(); }
                cache.push_back((stamp, tips, Arc::clone(&data)));
            }
            data
        }
    } else {
        Arc::new(Table::parse(Vec::new(), tips))
    };
    let row = driver.evaluate_parameter(row, current, shared)?;
    let second = driver.evaluate_parameter(second, current, shared)?;
    let third = driver.evaluate_parameter(third, current, shared)?;
    let row_data = data.row_tail(row);
    if tips {
        let (title, description) = tips_row(row_data, row).unwrap_or_default();
        write_string(host, shared, second, Cow::Borrowed(title), data.encoding);
        write_string(host, shared, third, Cow::Borrowed(description), data.encoding);
    } else {
        let value = cell(row_data, row, second).unwrap_or_default();
        write_string(host, shared, third, value, data.encoding);
    }
    Ok(true)
}

fn write_string(
    host: &mut LoggingHost<'_>,
    shared: &mut ExpressionState,
    destination: i32,
    value: Cow<'_, [u8]>,
    encoding: ScriptTextEncoding,
) {
    if let Ok(destination) = u32::try_from(destination) {
        host.data_services.cst_text_origins.set_shared_encoding(destination, &value, encoding);
        shared.strings.insert(destination, value.into_owned());
    }
}

fn tips_row(data: &[u8], id: i32) -> Option<(&[u8], &[u8])> {
    data.split(|&byte| matches!(byte, b'\r' | b'\n')).find_map(|line| {
        let (key, title, description) = tips_fields(line)?;
        (key == id).then_some((title, description))
    })
}

fn tips_fields(line: &[u8]) -> Option<(i32, &[u8], &[u8])> {
    let mut fields = line.splitn(3, |&byte| byte == b',');
    let key = std::str::from_utf8(fields.next()?.trim_ascii()).ok()?.parse().ok()?;
    Some((key, fields.next()?, fields.next()?))
}

fn next_line<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    if data.is_empty() { return None; }
    let end = data.iter().position(|&byte| matches!(byte, b'\r' | b'\n')).unwrap_or(data.len());
    let (line, rest) = data.split_at(end);
    *data = rest.strip_prefix(b"\r\n").or_else(|| rest.get(1..)).unwrap_or_default();
    Some(line)
}

fn cell(mut data: &[u8], row: i32, column: i32) -> Option<Cow<'_, [u8]>> {
    let column = usize::try_from(column).ok()?;
    let mut lines = std::iter::from_fn(|| next_line(&mut data));
    let mut fields = lines.find_map(|line| {
        let (key, values) = row_fields(line)?;
        (key == row).then(|| values.split(|&byte| byte == b'\t'))
    })?;
    let first = fields.nth(column)?;
    if fields.next().is_some() {
        return Some(Cow::Borrowed(first));
    }

    // A physical continuation belongs to the last value column. Encode its
    // break with the same markup escape already present in legacy tables.
    let mut value = Cow::Borrowed(first);
    let mut pending_breaks = 0;
    for line in lines {
        if row_fields(line).is_some() { break; }
        pending_breaks += 1;
        if line.is_empty() { continue; }
        let value = value.to_mut();
        for _ in 0..pending_breaks {
            value.extend_from_slice(b"\\n");
        }
        pending_breaks = 0;
        value.extend_from_slice(line);
    }
    Some(value)
}

fn row_fields(line: &[u8]) -> Option<(i32, &[u8])> {
    let separator = line.iter().position(|&byte| byte == b'\t')?;
    let key = std::str::from_utf8(line[..separator].trim_ascii()).ok()?.parse().ok()?;
    Some((key, &line[separator + 1..]))
}
