//! FES string and tips tables expose numbered rows of message bytes.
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
    let data = candidate.map(|candidate| host.resources.read_candidate(candidate))
        .transpose()?
        .unwrap_or_default();
    let row = driver.evaluate_parameter(row, current, shared)?;
    let second = driver.evaluate_parameter(second, current, shared)?;
    let third = driver.evaluate_parameter(third, current, shared)?;
    let (data, encoding) = data.strip_prefix(b"\xef\xbb\xbf")
        .map_or((data.as_slice(), ScriptTextEncoding::Cp932), |data| {
            (data, ScriptTextEncoding::Utf8)
        });
    let data = trim_nul(data);
    if kind == FesObjectKind::Tips {
        let (title, description) = tips_row(data, row).unwrap_or_default();
        write_string(host, shared, second, Cow::Borrowed(title), encoding);
        write_string(host, shared, third, Cow::Borrowed(description), encoding);
    } else {
        let value = cell(data, row, second).unwrap_or_default();
        write_string(host, shared, third, value, encoding);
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
        let mut fields = line.splitn(3, |&byte| byte == b',');
        let key = std::str::from_utf8(fields.next()?.trim_ascii()).ok()?.parse::<i32>().ok()?;
        let title = fields.next()?;
        let description = fields.next()?;
        (key == id).then_some((title, description))
    })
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
