//! Encoding of JavaScript strings as WTF-8 / CESU-8 bytes.
//!
//! QuickJS stores strings as sequences of UTF-16 code units and exposes them
//! as C strings through `JS_AtomToCStringLen` / `JS_ToCStringLen`. Lone
//! surrogates (which JavaScript strings can contain) are written with the
//! three-byte "generalized UTF-8" form, i.e. what [WTF-8] calls a surrogate
//! encoding, rather than being replaced. That byte sequence is not valid
//! UTF-8, so converting it with `str::from_utf8` fails and reading it with
//! `str::from_utf8_unchecked` would be undefined behavior.
//!
//! This module decodes the bytes into a Rust `String`, replacing each lone
//! surrogate with U+FFFD. Rust strings cannot hold surrogate code points, and
//! every other consumer of these bindings (logging, JSON, terminal output)
//! requires valid UTF-8, so a lossy replacement is the correct boundary
//! behavior. Valid UTF-8 — including CESU-8 encoded surrogate pairs, which
//! QuickJS normally combines — round-trips unchanged.
//!
//! [WTF-8]: https://simonsapin.github.io/wtf-8/

use alloc::string::String;

/// Decodes bytes produced by QuickJS's C-string conversion into a Rust
/// string, replacing unpaired surrogate encodings with U+FFFD.
pub(crate) fn decode_lossy(bytes: &[u8]) -> String {
    match core::str::from_utf8(bytes) {
        Ok(valid) => return String::from(valid),
        Err(_) => {}
    }
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match core::str::from_utf8(rest) {
            Ok(valid) => {
                out.push_str(valid);
                return out;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                out.push_str(core::str::from_utf8(valid).expect("valid_up_to prefix is UTF-8"));
                rest = after;
                match decode_surrogate(rest) {
                    Some((ch, consumed)) => {
                        // A complete CESU-8 surrogate pair decodes to the
                        // astral character; a lone surrogate is not
                        // representable in a Rust string and is replaced.
                        out.push(ch.unwrap_or(core::char::REPLACEMENT_CHARACTER));
                        rest = &rest[consumed..];
                    }
                    None => {
                        // Ordinary invalid UTF-8: advance one byte so the
                        // standard replacement behavior applies.
                        let width = error.error_len().unwrap_or(rest.len()).max(1);
                        out.push(core::char::REPLACEMENT_CHARACTER);
                        rest = &rest[width..];
                    }
                }
            }
        }
    }
}

/// Decodes one CESU-8 / generalized-UTF-8 surrogate encoding at the start of
/// `bytes`. Returns the decoded char (or `None` for a lone surrogate) and the
/// number of bytes consumed.
fn decode_surrogate(bytes: &[u8]) -> Option<(Option<char>, usize)> {
    if bytes.len() < 3 || bytes[0] != 0xED {
        return None;
    }
    let unit = (u32::from(bytes[0] & 0x0F) << 12)
        | (u32::from(bytes[1] & 0x3F) << 6)
        | u32::from(bytes[2] & 0x3F);
    if !(0xD800..=0xDFFF).contains(&unit) {
        return None;
    }
    if (0xD800..=0xDBFF).contains(&unit) && bytes.len() >= 6 && bytes[3] == 0xED {
        let low = (u32::from(bytes[3] & 0x0F) << 12)
            | (u32::from(bytes[4] & 0x3F) << 6)
            | u32::from(bytes[5] & 0x3F);
        if (0xDC00..=0xDFFF).contains(&low) {
            let combined = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
            return core::char::from_u32(combined).map(|ch| (Some(ch), 6));
        }
    }
    Some((None, 3))
}

#[cfg(test)]
mod tests {
    use super::decode_lossy;
    use alloc::string::String;

    #[test]
    fn valid_utf8_passes_through() {
        assert_eq!(decode_lossy("héllo 🌍".as_bytes()), "héllo 🌍");
        assert_eq!(decode_lossy(b""), "");
    }

    #[test]
    fn a_lone_surrogate_becomes_the_replacement_character() {
        // U+D800 encoded as generalized UTF-8 (ED A0 80).
        assert_eq!(decode_lossy(b"a\xED\xA0\x80b"), "a\u{FFFD}b");
        // U+DFFF (ED BF BF).
        assert_eq!(decode_lossy(b"\xED\xBF\xBF"), "\u{FFFD}");
    }

    #[test]
    fn a_cesu8_surrogate_pair_decodes_to_the_astral_character() {
        // U+1F30D (the globe) encoded as two CESU-8 surrogate code units:
        // D83C (ED A0 BC) followed by DF0D (ED BC 8D).
        assert_eq!(decode_lossy(b"\xED\xA0\xBC\xED\xBC\x8D"), "🌍");
    }

    #[test]
    fn ordinary_invalid_utf8_is_replaced_without_panicking() {
        let decoded = decode_lossy(b"ok\xFF\xFEok");
        assert!(decoded.starts_with("ok"));
        assert!(decoded.ends_with("ok"));
        assert!(decoded.contains('\u{FFFD}'));
    }

    #[test]
    fn multiple_lone_surrogates_are_all_replaced() {
        // Two high surrogates in a row: neither pairs with the other.
        let decoded = decode_lossy(b"\xED\xA0\x80\xED\xA0\x81");
        assert_eq!(decoded, "\u{FFFD}\u{FFFD}");
    }

    #[test]
    fn a_truncated_surrogate_is_replaced() {
        assert_eq!(decode_lossy(b"\xED\xA0"), "\u{FFFD}\u{FFFD}");
    }

    #[test]
    fn strings_are_owned_and_independent_of_the_input() {
        let decoded: String = decode_lossy(b"abc");
        assert_eq!(decoded, "abc");
    }
}
