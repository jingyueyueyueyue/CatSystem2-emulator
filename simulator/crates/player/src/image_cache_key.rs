//! Allocation-free ordinary image-cache lookup with the native signed ID.
//! ASCII folding preserves the existing key format and UTF-8 byte length.
use std::collections::BTreeMap;

const STACK_KEY_BYTES: usize = 4096;

pub(super) fn with_key<T>(name: &str, id: u32, operation: impl FnOnce(&str) -> T) -> T {
    // A signed DWORD takes at most eleven bytes, plus the colon. Longer
    // caller-provided paths retain the old unbounded formatting behavior.
    if name.len() > STACK_KEY_BYTES - 12 {
        return operation(&format!("{}:{}", name.to_ascii_uppercase(), id as i32));
    }
    if name.len() <= 128 - 12 {
        with_key_buffer::<128, _>(name, id, operation)
    } else {
        with_key_buffer::<STACK_KEY_BYTES, _>(name, id, operation)
    }
}

fn with_key_buffer<const SIZE: usize, T>(name: &str, id: u32, operation: impl FnOnce(&str) -> T) -> T {
    let mut storage = [0u8; SIZE];
    for (to, &from) in storage.iter_mut().zip(name.as_bytes()) {
        *to = from.to_ascii_uppercase();
    }
    let mut end = name.len();
    storage[end] = b':';
    end += 1;
    let signed = id as i32;
    if signed < 0 {
        storage[end] = b'-';
        end += 1;
    }
    let digits_start = end;
    let mut remaining = signed.unsigned_abs();
    loop {
        storage[end] = b'0' + (remaining % 10) as u8;
        end += 1;
        remaining /= 10;
        if remaining == 0 { break; }
    }
    storage[digits_start..end].reverse();
    match std::str::from_utf8(&storage[..end]) {
        Ok(key) => operation(key),
        // Safe fallback even if the normalization implementation changes.
        Err(_) => operation(&format!("{}:{}", name.to_ascii_uppercase(), signed)),
    }
}

pub(super) fn lookup<'a, T>(frames: &'a BTreeMap<String, T>, name: &str, id: u32) -> Option<&'a T> {
    with_key(name, id, |key| frames.get(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_lookup_matches_formatted_keys_for_signed_ids_case_and_long_paths() {
        let long = "mixed/path/".repeat(500);
        for name in ["", "image/Mixed.hg3", "image/colon:name.hg3", "\u{975e}/\u{e9}.hg3", &long] {
            for id in [0, 1, i32::MAX as u32, i32::MIN as u32, u32::MAX] {
                let expected = format!("{}:{}", name.to_ascii_uppercase(), id as i32);
                let mut frames = BTreeMap::new();
                frames.insert(expected.clone(), 17);
                with_key(name, id, |actual| assert_eq!(actual, expected));
                assert_eq!(lookup(&frames, name, id), Some(&17));
                assert_eq!(lookup(&frames, name, id.wrapping_add(1)), None);
            }
        }
    }
}
