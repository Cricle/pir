//! Small shared helpers that were previously copy-pasted per module.

use sha2::{Digest, Sha256};

/// Lowercase hex of `bytes`.
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

/// SHA-256 of `bytes`, lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

/// Expand `${VAR}` / `$VAR` references from the process environment.
///
/// Used for extension-provided credentials (`models.json` `apiKey` values and
/// provider `headers`): an unset variable expands to the empty string, a bare
/// `$` and any malformed reference stay literal. One implementation so the
/// session provider sync and the print host cannot disagree on an interpolated
/// credential.
pub fn interpolate_env_vars(value: &str) -> String {
    if !value.contains('$') {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len());
    let chars: Vec<char> = value.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch != '$' {
            out.push(ch);
            index += 1;
            continue;
        }
        // `${VAR}` form first.
        if index + 1 < chars.len() && chars[index + 1] == '{' {
            if let Some(close) = chars[index + 2..].iter().position(|c| *c == '}') {
                let name: String = chars[index + 2..index + 2 + close].iter().collect();
                if !name.is_empty() {
                    if let Ok(value) = std::env::var(&name) {
                        out.push_str(&value);
                    }
                    index += close + 3;
                    continue;
                }
            }
        }
        // `$VAR` form.
        let mut name = String::new();
        let mut cursor = index + 1;
        while cursor < chars.len() && (chars[cursor].is_alphanumeric() || chars[cursor] == '_') {
            name.push(chars[cursor]);
            cursor += 1;
        }
        if !name.is_empty() {
            if let Ok(value) = std::env::var(&name) {
                out.push_str(&value);
            }
            index = cursor;
            continue;
        }
        out.push('$');
        index += 1;
    }
    out
}
