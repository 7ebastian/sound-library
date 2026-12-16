//! Hygiene for text read from recordings and spreadsheets (R3).
//!
//! Library text is untrusted. It is stored and returned as data only: bound
//! SQL parameters on the way in, JSON strings on the way out. These helpers
//! strip control characters and bound the length so a field can never carry
//! terminal escapes or swamp a result.

/// Longest stored value for one metadata field, in bytes.
pub const MAX_FIELD_BYTES: usize = 4096;

/// Remove control characters, collapse whitespace, trim and bound the length.
/// Returns `None` when nothing printable is left.
pub fn sanitize(input: &str) -> Option<String> {
    sanitize_bounded(input, MAX_FIELD_BYTES)
}

pub fn sanitize_bounded(input: &str, max_bytes: usize) -> Option<String> {
    let mut out = String::with_capacity(input.len().min(max_bytes));
    let mut pending_space = false;
    for ch in input.chars() {
        let ch = if ch.is_control() || ch == '\u{feff}' { ' ' } else { ch };
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Decode bytes from a fixed-width chunk field: stop at the first NUL, accept
/// UTF-8 and fall back to Latin-1 so no byte sequence is rejected.
pub fn decode_fixed(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    let slice = &bytes[..end];
    match std::str::from_utf8(slice) {
        Ok(s) => s.to_string(),
        Err(_) => slice.iter().map(|b| *b as char).collect(),
    }
}

/// Comparison key used to spot repeated text across sources.
pub fn dedupe_key(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_space = true;
    for ch in input.chars().flat_map(|c| c.to_lowercase()) {
        if ch.is_alphanumeric() {
            out.push(ch);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_controls_and_collapses_whitespace() {
        assert_eq!(sanitize("  Small\u{0}  Whirl\u{1b}[31mpool \n"), Some("Small Whirl [31mpool".into()));
        assert_eq!(sanitize(" \t\n"), None);
    }

    #[test]
    fn bounds_length_on_char_boundary() {
        let s = "é".repeat(10);
        let out = sanitize_bounded(&s, 5).unwrap();
        assert_eq!(out, "éé");
    }

    #[test]
    fn decode_fixed_handles_nul_and_latin1() {
        assert_eq!(decode_fixed(b"abc\0\0def"), "abc");
        assert_eq!(decode_fixed(&[0x63, 0x61, 0x66, 0xe9]), "café");
    }

    #[test]
    fn dedupe_key_ignores_case_and_punctuation() {
        assert_eq!(dedupe_key(" Small  Whirlpool!"), dedupe_key("small whirlpool"));
    }
}
