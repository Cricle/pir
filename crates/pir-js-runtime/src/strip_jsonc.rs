//! JSONC support for the documents a host hands the runtime.
//!
//! pi's `settings.json` / `models.json` are JSONC: a UTF-8 BOM, `//` and
//! `/* */` comments, and trailing commas are all legal (upstream strips the
//! BOM and parses the rest with a JSONC reader). Plain `serde_json` rejects
//! all four, so the runtime strips them first. Pure text handling with no host
//! types, hence its home here: the runtime can read a settings file without
//! the agent, and `pir-core` forwards for its own `models.json` path.

/// Upper bound on the `models.json` source size. [`strip_jsonc`] materializes
/// the whole source as a `Vec<char>` (~4 bytes per ASCII char) plus the input
/// and output strings, so an unbounded read of a hostile file multiplies its
/// size several times over; 8 MiB keeps that peak around 48 MiB.
pub const MAX_PI_MODELS_JSON_BYTES: u64 = 8 * 1024 * 1024;

/// Strip a UTF-8 BOM, `//` and `/* */` comments, and trailing commas so pi's
/// JSONC models.json parses with plain `serde_json` (upstream allows JSONC and
/// strips the BOM).
pub fn strip_jsonc(contents: &str) -> String {
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let chars: Vec<char> = contents.chars().collect();
    let mut out = String::with_capacity(contents.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                out.push('"');
                index += 1;
            }
            '/' if index + 1 < chars.len() && chars[index + 1] == '/' => {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
            }
            '/' if index + 1 < chars.len() && chars[index + 1] == '*' => {
                index += 2;
                while index + 1 < chars.len() && !(chars[index] == '*' && chars[index + 1] == '/') {
                    index += 1;
                }
                index = (index + 2).min(chars.len());
            }
            ',' => {
                // Trailing comma: skip when only whitespace precedes the
                // closing brace/bracket.
                let mut lookahead = index + 1;
                while lookahead < chars.len()
                    && matches!(chars[lookahead], ' ' | '\t' | '\r' | '\n')
                {
                    lookahead += 1;
                }
                if lookahead < chars.len() && (chars[lookahead] == '}' || chars[lookahead] == ']') {
                    index += 1;
                } else {
                    out.push(',');
                    index += 1;
                }
            }
            _ => {
                out.push(ch);
                index += 1;
            }
        }
    }
    out
}

