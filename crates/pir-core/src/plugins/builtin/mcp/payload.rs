use super::*;

/// Maximum pages walked for one server's aggregate resource/resource-template
/// listing. A malicious or broken server that keeps returning cursors must
/// not keep the tool call running forever (the tool list has the same bound,
/// see `mcp::client::MAX_LIST_PAGES`).
pub(crate) const MAX_RESOURCE_LIST_PAGES: usize = 1_000;

/// Maximum bytes one aggregate resource listing may accumulate (per server
/// and, for the all-server form, per tool result). Hitting it stops the walk
/// and reports an explicit truncation error instead of growing without
/// bound.
pub(crate) const MAX_RESOURCE_LIST_BYTES: usize = 8 * 1024 * 1024;

/// Maximum serialized size of a structured tool result retained in
/// `structuredContent` (per result). Larger payloads are replaced by an
/// explicit truncation marker; the model-facing text keeps its own 20 KiB
/// cap (`MCP_OUTPUT_MAX_BYTES`).
pub(crate) const MAX_STRUCTURED_RESULT_BYTES: usize = 8 * 1024 * 1024;

/// Counts the bytes `serde_json` writes without materializing the JSON.
/// `serde_json` streams tokens into the writer, so measuring a payload costs
/// no allocation proportional to its size.
#[derive(Default)]
pub(crate) struct JsonByteCounter(pub(crate) usize);

impl std::io::Write for JsonByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The explicit marker left in `structuredContent` (and structured list
/// results) when a payload exceeds its cap. Never silently empty: the marker
/// names the cap and the original size.
pub(crate) fn structured_truncation_marker(original_bytes: Option<usize>, cap: usize) -> JsonValue {
    let mut marker = serde_json::json!({
        "truncated": true,
        "capBytes": cap,
        "message": format!(
            "MCP structured content exceeded the {cap}-byte ({}) cap and was omitted",
            frame_cap_label(cap)
        ),
    });
    if let Some(bytes) = original_bytes {
        marker["originalBytes"] = serde_json::json!(bytes);
    }
    marker
}

/// Keep a structured payload only when it fits the cap; otherwise substitute
/// the explicit truncation marker.
pub(crate) fn bounded_structured_payload(payload: JsonValue, cap: usize) -> JsonValue {
    match serialized_len(&payload) {
        Some(bytes) if bytes > cap => structured_truncation_marker(Some(bytes), cap),
        _ => payload,
    }
}

/// Append `chunk` to `text` without exceeding `cap` bytes. Returns whether
/// the whole chunk fit; a partial append stops on a UTF-8 boundary.
pub(crate) fn append_bounded(text: &mut String, chunk: &str, cap: usize) -> bool {
    let room = cap.saturating_sub(text.len());
    if chunk.len() <= room {
        text.push_str(chunk);
        return true;
    }
    let mut end = room;
    while end > 0 && !chunk.is_char_boundary(end) {
        end -= 1;
    }
    text.push_str(&chunk[..end]);
    false
}
