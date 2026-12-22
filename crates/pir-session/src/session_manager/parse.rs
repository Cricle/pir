use super::*;

/// Parse one JSONL line into a file entry; malformed lines are skipped
/// (upstream `parseSessionEntryLine`, which repairs `"content": null` and a
/// string message content so the entry survives instead of being dropped from
/// the projection).
pub(crate) fn parse_entry_line(line: &str) -> Option<FileEntry> {
    if line.trim().is_empty() {
        return None;
    }
    // Fast path: a well-formed line deserializes STRAIGHT into the entry.
    // The former shape always materialized the whole line as a
    // `serde_json::Value` and then converted that tree into `FileEntry` — the
    // JSON tree (one `String` per key, one map per object) existed only to be
    // immediately walked again. Only lines the repairs actually rewrite (a
    // `null`/string `content`, which the typed shape rejects) take the slow
    // path below, so the parsed result is identical.
    if let Ok(entry) = serde_json::from_str::<FileEntry>(line) {
        return Some(entry);
    }
    let mut value: serde_json::Value = serde_json::from_str(line).ok()?;
    repair_null_message_content(&mut value);
    normalize_string_message_content(&mut value);
    serde_json::from_value(value).ok()
}
