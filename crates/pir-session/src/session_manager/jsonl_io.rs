use super::*;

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

/// Write one JSONL row (`line` plus its trailing newline) with ONE
/// `write_all` call.
///
/// Shared by the create path and `persist_entry`'s append path, so the
/// counting-Writer seam below exercises the REAL append write (the append
/// path used to build its row inline, leaving the seam covering nothing).
pub(crate) fn write_json_line(writer: &mut impl std::io::Write, line: &str) -> std::io::Result<()> {
    SESSION_JSON_LINE_WRITES.with(|writes| writes.set(writes.get().saturating_add(1)));
    write_json_row(writer, &json_row(line))
}

thread_local! {
    /// JSONL rows written through [`write_json_line`] ON THIS THREAD since the
    /// last reset (test/profiling probe). Thread-local so parallel tests in
    /// one integration-test binary can assert an exact count without
    /// serializing the whole file.
    static SESSION_JSON_LINE_WRITES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Number of JSONL rows [`write_json_line`] has written on this thread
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
