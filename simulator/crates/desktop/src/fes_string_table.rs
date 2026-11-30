//! FES string tables expose numbered rows of tab-separated message bytes.
use std::borrow::Cow;

use anyhow::{Context, Result};
use cs2_runtime::{FesDispatch, FesObjectKind};
use cs2_script::{ExpressionState, FesEvent};

use crate::fes_driver::{FesDriverEffect, FesScriptDriver};
use crate::{LoggingHost, ScriptTextEncoding, fes_media, trim_nul};

pub(super) fn apply_effect(
    host: &mut LoggingHost<'_>,
    driver: &mut FesScriptDriver,
    effect: &FesDriverEffect,
    shared: &mut ExpressionState,
) -> Result<bool> {
    let is_table = |name: &[u8]| {
        driver.adapter.object(name).is_some_and(|object| {
            object.definition.kind == FesObjectKind::StringTable
        })
    };
    let command = match effect {
        FesDriverEffect::Initialize { event: FesEvent::CreateObject(definition), .. } => {
            return Ok(definition.kind.eq_ignore_ascii_case(b"STRTABLE"));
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
    let Ok((name, index)) = fes_media::split_target(target, host.text_encoding) else {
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
    if definition.kind != FesObjectKind::StringTable {
        return Ok(false);
    }
    let bank = driver.adapter.object_bank(name, bank).context("FES STRTABLE bank is unavailable")?;
    // The adapter owns all applied initializers and restores them with the
    // driver checkpoint. Reading the FILE binding needs no separate state.
    let path = bank.initializers.iter().rev()
        .find(|field| field.column.eq_ignore_ascii_case(b"FILE"))
        .map(|field| host.text_encoding.decode(trim_nul(&field.value)));
    let Some(path) = path.filter(|path| !path.is_empty()) else {
        return Ok(true);
    };
    let [row, column, destination] = operands else {
        anyhow::bail!("FES STRTABLE get expects a row, column and shared string destination");
    };
    // Resolve and read before evaluating the operands so a resource read
    // failure does not replay their expression side effects on retry.
    let candidate = host.resources.resolve(&path)?;
    let data = candidate.map(|candidate| host.resources.read_candidate(candidate))
        .transpose()?
        .unwrap_or_default();
    let row = driver.evaluate_parameter(row, current, shared)?;
    let column = driver.evaluate_parameter(column, current, shared)?;
    let destination = driver.evaluate_parameter(destination, current, shared)?;
    if let Ok(destination) = u32::try_from(destination) {
        let (data, encoding) = data.strip_prefix(b"\xef\xbb\xbf")
            .map_or((data.as_slice(), ScriptTextEncoding::Cp932), |data| {
                (data, ScriptTextEncoding::Utf8)
            });
        let value = cell(trim_nul(data), row, column).unwrap_or_default();
        host.data_services.cst_text_origins.set_shared_encoding(destination, &value, encoding);
        shared.strings.insert(destination, value.into_owned());
    }
    Ok(true)
}

fn cell(mut data: &[u8], row: i32, column: i32) -> Option<Cow<'_, [u8]>> {
    let column = usize::try_from(column).ok()?;
    let mut lines = std::iter::from_fn(|| {
        if data.is_empty() { return None; }
        let end = data.iter().position(|&byte| matches!(byte, b'\r' | b'\n')).unwrap_or(data.len());
        let (line, rest) = data.split_at(end);
        data = rest.strip_prefix(b"\r\n").or_else(|| rest.get(1..)).unwrap_or_default();
        Some(line)
    });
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
