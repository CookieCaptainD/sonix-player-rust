//! Port of `src/system/core/base64.c`: lenient decoding, because Tidal wraps
//! the track manifest in base64.
//!
//! Spaces, newlines, padding and garbage are skipped instead of failing the
//! decode, and both alphabets are accepted (`+/` and the URL-safe `-_`).
//! The C version appends a NUL for parsers; a `Vec<u8>` has no need of it.

fn value_of(c: u8) -> Option<u32> {
    Some(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' | b'-' => 62,
        b'/' | b'_' => 63,
        _ => return None,
    } as u32)
}

/// `None` when nothing comes out or when the result could exceed `max_bytes`.
/// The cap is checked against the worst case BEFORE allocating, so a long
/// input cannot decide how much memory is taken.
pub fn decode(text: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    if text.is_empty() {
        return None;
    }
    let worst = text.len() / 4 * 3 + 3;
    if worst > max_bytes {
        return None;
    }
    let mut out = Vec::with_capacity(worst);
    let (mut accum, mut bits) = (0u32, 0u32);
    for v in text.iter().filter_map(|&c| value_of(c)) {
        accum = (accum << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accum >> bits) as u8);
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::decode;

    #[test]
    fn standard_and_url_safe() {
        assert_eq!(decode(b"aGVsbG8=", 64).unwrap(), b"hello");
        assert_eq!(decode(b"aGVs\nbG8 ", 64).unwrap(), b"hello");
        assert_eq!(decode(b"-_-_", 64).unwrap(), [0xfb, 0xff, 0xbf]);
        assert_eq!(decode(b"+/+/", 64).unwrap(), [0xfb, 0xff, 0xbf]);
    }

    #[test]
    fn empty_garbage_and_cap() {
        assert_eq!(decode(b"", 64), None);
        assert_eq!(decode(b"==!!", 64), None);
        assert_eq!(decode(b"aGVsbG8=", 5), None); // worst case 9 > 5
        assert!(decode(b"aGVsbG8=", 9).is_some());
    }
}
