use super::*;
use pir_ai_types::ContentBlock;

// ---------------------------------------------------------------------------
// SessionManager
// ---------------------------------------------------------------------------

/// Whether one entry makes the session a conversation (the file is created
/// only once a user or assistant message exists, upstream `_hasConversation`).
pub(crate) fn entry_is_conversation(entry: &FileEntry) -> bool {
    match entry {
        FileEntry::Message(inner) => matches!(inner.message.role(), "user" | "assistant"),
        _ => false,
    }
}

/// A deterministic append failure injected by a test (the production writer
/// has no failure seam: real errors come from the OS).
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendFailure {
    /// Fail before writing any bytes of the new entry.
    BeforeWrite,
    /// Write `bytes` bytes of the new entry's line, then fail (a short
    /// `write_all`, the case that used to leave a partial JSONL line).
    PartialWrite(usize),
}

/// Build one JSONL row (`line` plus its trailing newline) as a single buffer.
pub(crate) fn json_row(line: &str) -> Vec<u8> {
    let mut row = Vec::with_capacity(line.len() + 1);
    row.extend_from_slice(line.as_bytes());
    row.push(b'\n');
    row
}

/// Serialize one entry straight into a JSONL row (`json` plus its trailing
/// newline) with ONE buffer.
///
/// Byte-identical to `serde_json::to_string(entry)` followed by `'\n'`
/// (`to_string` is the same serializer writing into a `Vec`), but the
/// serialized text is never copied again: the entry is encoded exactly where
/// it is written from, and [`entry_json_row_hint`] sizes the buffer so the
/// common row grows zero times.
pub(crate) fn encode_entry_row(entry: &FileEntry) -> serde_json::Result<Vec<u8>> {
    let mut row = Vec::with_capacity(entry_json_row_hint(entry).saturating_add(1));
    serde_json::to_writer(&mut row, entry)?;
    row.push(b'\n');
    Ok(row)
}

/// Cheap serialized-size estimate for one entry's JSONL row: the initial
/// capacity for [`encode_entry_row`]'s buffer.
///
/// This is the stored-row twin of the wire-size hint the provider body path
/// uses (`pir_ai_types::approximate_message_json_bytes`): it sums the payload
/// bytes that dominate a row and adds a fixed envelope allowance, WITHOUT
/// serializing anything. It is only a capacity hint — underestimating costs
/// one buffer growth step and never changes the bytes written.
pub(crate) fn entry_json_row_hint(entry: &FileEntry) -> usize {
    /// `type`, `id`, `parentId`, `timestamp` and the object punctuation.
    const ROW_ENVELOPE_BYTES: usize = 256;
    let payload = match entry {
        // The hot path, and the only rows that can carry a transcript-sized
        // body (a tool result with whole file contents).
        FileEntry::Message(entry) => stored_message_json_hint(&entry.message),
        // The summary dominates a checkpoint row.
        FileEntry::Compaction(entry) => entry.summary.len(),
        FileEntry::BranchSummary(entry) => entry.summary.len(),
        // Extension payloads: the arbitrary JSON body is the only field that
        // can be large.
        FileEntry::Custom(entry) => entry.data.as_ref().map_or(0, json_value_json_hint),
        FileEntry::CustomMessage(entry) => json_value_json_hint(&entry.content),
        FileEntry::ContextEdit(entry) => entry
            .replacement
            .as_ref()
            .map_or(0, |replacement| json_value_json_hint(&replacement.content)),
        // Fixed small shapes (header, label, model/thinking change, usage,
        // session info): the envelope allowance covers them.
        _ => 0,
    };
    payload.saturating_add(ROW_ENVELOPE_BYTES)
}

/// [`entry_json_row_hint`] for the stored message a message row carries.
fn stored_message_json_hint(message: &StoredMessage) -> usize {
    match message {
        StoredMessage::Assistant(inner) => content_json_hint(&inner.content),
        StoredMessage::User(inner) => content_json_hint(&inner.content),
        StoredMessage::ToolResult(inner) => content_json_hint(&inner.content)
            .saturating_add(inner.details.as_ref().map_or(0, json_value_json_hint)),
        StoredMessage::System(inner) => inner
            .content
            .len()
            .saturating_add(inner.sections.as_ref().map_or(0, json_value_json_hint))
            .saturating_add(inner.tools_added.as_deref().map_or(0, json_value_json_hint))
            .saturating_add(inner.tools_removed.as_ref().map_or(0, json_value_json_hint)),
        StoredMessage::BashExecution(inner) => {
            inner.command.len().saturating_add(inner.output.len())
        }
        StoredMessage::Custom(inner) => json_value_json_hint(&inner.content)
            .saturating_add(inner.details.as_ref().map_or(0, json_value_json_hint)),
    }
}

/// Payload bytes of one message's content blocks (see
/// `pir_ai_types::approximate_message_json_bytes`, the provider-side twin).
fn content_json_hint(blocks: &[ContentBlock]) -> usize {
    blocks
        .iter()
        .map(content_block_json_hint)
        .fold(0usize, usize::saturating_add)
}

/// [`content_json_hint`] for one content block.
fn content_block_json_hint(block: &ContentBlock) -> usize {
    match block {
        ContentBlock::Text(content) => content
            .text
            .len()
            .saturating_add(content.text_signature.as_deref().map_or(0, str::len)),
        ContentBlock::Thinking(content) => content
            .thinking
            .len()
            .saturating_add(content.thinking_signature.as_deref().map_or(0, str::len)),
        ContentBlock::Image(content) => content.data.len().saturating_add(content.mime_type.len()),
        ContentBlock::ToolCall(call) => call
            .id
            .len()
            .saturating_add(call.name.len())
            .saturating_add(
                call.arguments
                    .iter()
                    .map(|(key, value)| key.len().saturating_add(json_value_json_hint(value)))
                    .sum::<usize>(),
            )
            .saturating_add(call.thought_signature.as_deref().map_or(0, str::len))
            .saturating_add(call.namespace.as_deref().map_or(0, str::len))
            .saturating_add(call.arguments_error.as_deref().map_or(0, str::len)),
    }
}

/// Approximate serialized size of one JSON tree (keys/strings plus fixed
/// per-node overhead), matching the worker mailbox's `json_size_estimate`.
fn json_value_json_hint(value: &JsonValue) -> usize {
    match value {
        JsonValue::Null => 4,
        JsonValue::Bool(_) => 5,
        JsonValue::Number(_) => 8,
        JsonValue::String(text) => text.len().saturating_add(2),
        JsonValue::Array(items) => items.iter().fold(2, |total, item| {
            total
                .saturating_add(json_value_json_hint(item))
                .saturating_add(1)
        }),
        JsonValue::Object(map) => map.iter().fold(2, |total, (key, item)| {
            total
                .saturating_add(key.len())
                .saturating_add(json_value_json_hint(item))
                .saturating_add(4)
        }),
    }
}

/// Write one already encoded JSONL row and count it through the seam.
///
/// The single counting point for a persisted row: [`write_json_line`] (the
/// string-shaped seam) and `persist_entry` (the `to_writer` row from
/// [`encode_entry_row`]) both route here, so
/// [`session_json_line_writes`] still reports exactly one row per append.
pub(crate) fn write_json_row_counted(
    writer: &mut impl std::io::Write,
    row: &[u8],
) -> std::io::Result<()> {
    SESSION_JSON_LINE_WRITES.with(|writes| writes.set(writes.get().saturating_add(1)));
    write_json_row(writer, row)
}

/// Write one JSONL row (`line` plus its trailing newline) with ONE
/// `write_all` call.
///
/// Kept for the string-shaped seam below; the persistence paths encode their
/// entries directly with [`encode_entry_row`] and write the row through
/// [`write_json_row_counted`].
pub(crate) fn write_json_line(writer: &mut impl std::io::Write, line: &str) -> std::io::Result<()> {
    write_json_row_counted(writer, &json_row(line))
}

thread_local! {
    /// JSONL rows written through [`write_json_row_counted`] ON THIS THREAD
    /// since the last reset (test/profiling probe). Thread-local so parallel
    /// tests in one integration-test binary can assert an exact count without
    /// serializing the whole file.
    static SESSION_JSON_LINE_WRITES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Number of JSONL rows [`write_json_row_counted`] has written on this thread
/// (test/profiling probe): one `SessionManager::append_message` must account
/// for exactly ONE row write on the real `persist_entry` path.
#[doc(hidden)]
pub fn session_json_line_writes() -> u64 {
    SESSION_JSON_LINE_WRITES.with(|writes| writes.get())
}

/// Reset [`session_json_line_writes`] for this thread (test probe).
#[doc(hidden)]
pub fn reset_session_json_line_writes() {
    SESSION_JSON_LINE_WRITES.with(|writes| writes.set(0));
}

/// Test/profiling seam for [`write_json_line`]: a counting `Write` proves one
/// row reaches the file through a single `write_all` call.
#[doc(hidden)]
pub fn write_json_line_for_test<W: std::io::Write>(
    writer: &mut W,
    line: &str,
) -> std::io::Result<()> {
    write_json_line(writer, line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pir_ai_types::{TextContent, ToolResultMessage, ToolResultRole};

    /// A transcript-sized tool-result entry (the row class whose serialized
    /// body motivated encoding straight into the row buffer).
    fn large_tool_result_entry() -> FileEntry {
        let text = "fn main() { println!(\"row\"); }\n".repeat(10_000);
        FileEntry::Message(MessageEntry {
            id: "entry-1".to_owned(),
            parent_id: Some("entry-0".to_owned()),
            timestamp: "2026-12-29T00:00:00.000Z".to_owned(),
            message: StoredMessage::ToolResult(ToolResultMessage {
                role: ToolResultRole::ToolResult,
                tool_call_id: "call-1".to_owned(),
                tool_name: "bash".to_owned(),
                content: vec![ContentBlock::Text(TextContent {
                    text,
                    text_signature: None,
                })],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                structured_content: None,
                nested_calls: None,
                is_error: false,
                duration_ms: Some(7),
                timestamp: 1_767_000_000_000,
            }),
        })
    }

    /// Regression: the direct-to-buffer encoder must produce exactly the
    /// historic `serde_json::to_string(entry)` + `'\n'` bytes (the shape every
    /// reader and upstream pi expect), including for a large tool-result row.
    #[test]
    fn encoded_row_is_byte_identical_to_to_string_plus_newline() {
        let entry = large_tool_result_entry();
        let row = encode_entry_row(&entry).expect("encode row");

        let mut expected = serde_json::to_string(&entry)
            .expect("serialize entry")
            .into_bytes();
        expected.push(b'\n');

        assert_eq!(row, expected, "the row must stay to_string + newline");
        assert!(
            row.len() > 200_000,
            "the tool-result row is the large case, got {} bytes",
            row.len()
        );
    }
}
