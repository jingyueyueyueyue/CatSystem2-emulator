//! Translate a verified ordinary-197 message family into the internal commands.
//! Raw task messages must use the selected family; internal FES commands already
//! use the canonical family and do not pass through this adapter.

pub(super) fn normalize(code: u32, start: Option<u32>) -> Option<u32> {
    let start = start.unwrap_or(263);
    if !matches!(start, 252 | 263) { return None; }
    match code.checked_sub(start)? {
        offset @ 0..=4 => Some(263 + offset),
        offset @ 17..=21 => Some(263 + offset),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn transition_messages_map_only_the_verified_family() {
        for start in [252, 263] {
            for offset in [0, 1, 2, 3, 4, 17, 18, 19, 20, 21] {
                assert_eq!(normalize(start + offset, Some(start)), Some(263 + offset));
            }
            for offset in [5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 22] {
                assert_eq!(normalize(start + offset, Some(start)), None);
            }
        }
        // 269 prepares an old wipe but is not a canonical prepare command.
        assert_eq!(normalize(269, Some(252)), Some(280));
        assert_eq!(normalize(269, Some(263)), None);
        assert_eq!(normalize(269, None), None);
        // Canonical start must not be accepted as an old-family command.
        assert_eq!(normalize(263, Some(252)), None);
        assert_eq!(normalize(263, Some(263)), Some(263));
    }

    #[test]
    fn transition_messages_keep_canonical_default_and_reject_unknown_families() {
        for code in [263, 264, 265, 266, 267, 280, 281, 282, 283, 284] {
            assert_eq!(normalize(code, None), Some(code));
            assert_eq!(normalize(code, Some(0)), None);
            assert_eq!(normalize(code, Some(u32::MAX)), None);
        }
        for code in [0, 251, 252, 256, 268, 279, 285, u32::MAX] {
            assert_eq!(normalize(code, None), None);
        }
    }
}
