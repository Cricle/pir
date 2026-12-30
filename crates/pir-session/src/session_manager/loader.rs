use super::*;

/// Wrap upstream's `content: string` message shape as one text block.
///
/// Upstream types a user/system message's `content` as
/// `string | (TextContent | ImageContent)[]`, so a real pi session line may
/// carry plain text as a JSON string where pir's `Vec<ContentBlock>` expects
/// a block array. Without this repair the WHOLE line fails
/// [`StoredMessage`] deserialization: it lands in `unparsed_raw_lines`, and
/// the migration then refuses its rewrite (the preserve-unknown-lines rule) —
/// a v2 session whose messages use the string form opens with the header
/// ONLY, reading as an empty transcript. The text becomes a single text
/// block, the same lossy reduction [`StoredSystemMessage`] already applies to
/// its string content; a later rewrite publishes the block form, which pi
/// reads back identically. Any other content shape is left untouched so it
/// still fails loudly into `unparsed_raw` instead of being coerced.
pub(crate) fn normalize_string_message_content(value: &mut serde_json::Value) {
    let Some(message) = value.get_mut("message") else {
        return;
    };
    if !matches!(
        message.get("role").and_then(JsonValue::as_str),
        Some("user" | "developer" | "assistant" | "toolResult")
    ) {
        return;
    }
    let Some(JsonValue::String(text)) = message.get("content") else {
        return;
    };
    let text = text.clone();
    message["content"] = JsonValue::Array(vec![serde_json::json!({
        "type": "text",
        "text": text,
    })]);
}

/// Repair a `"content": null` message payload (upstream
/// `parseSessionEntryLine`, session-manager.ts:439-451): a system message
/// with null content becomes `""`; a user/assistant/toolResult message with
/// null content becomes `[]`. The entry is repaired and kept rather than
/// failing [`StoredMessage`] deserialization and disappearing from the
/// projection.
pub(crate) fn repair_null_message_content(value: &mut serde_json::Value) {
    let Some(message) = value.get_mut("message") else {
        return;
    };
    if message
        .get("content")
        .is_none_or(|content| !content.is_null())
    {
        return;
    }
    match message.get("role").and_then(serde_json::Value::as_str) {
        Some("system") => {
            message["content"] = serde_json::Value::String(String::new());
        }
        Some("user" | "assistant" | "toolResult") => {
            message["content"] = serde_json::Value::Array(Vec::new());
        }
        _ => {}
    }
}

/// Parse one JSONL line into a file entry, applying the v2→v3 `hookMessage` →
/// `custom` role rename for files whose header version is below 3 (upstream
/// `migrateV2ToV3` moves the rename into the load path so migrated messages
/// can be deserialized at all).
pub fn parse_entry_line_with_version(line: &str, header_version: Option<u32>) -> Option<FileEntry> {
    if line.trim().is_empty() {
        return None;
    }
    // Fast path (see `parse_entry_line`): the line deserializes directly,
    // without the throwaway `serde_json::Value` tree. A v2 `hookMessage`
    // line can never succeed here — no stored-message variant accepts that
    // role — so it still takes the rename/repair path below unchanged.
    if let Ok(entry) = serde_json::from_str::<FileEntry>(line) {
        return Some(entry);
    }
    let mut value: serde_json::Value = serde_json::from_str(line).ok()?;
    repair_null_message_content(&mut value);
    normalize_string_message_content(&mut value);
    if header_version.is_some_and(|version| version < 3)
        && value.get("type").and_then(serde_json::Value::as_str) == Some("message")
        && value
            .get("message")
            .and_then(|message| message.get("role"))
            .and_then(serde_json::Value::as_str)
            == Some("hookMessage")
    {
        if let Some(message) = value.get_mut("message") {
            message["role"] = serde_json::Value::String("custom".to_owned());
        }
    }
    serde_json::from_value(value).ok()
}

/// One session file's streaming read result (upstream `loadEntriesFromFile`):
/// every raw line aligned with its parse outcome, so undeserializable lines
/// are carried verbatim instead of being silently erased.
pub(crate) struct LoadedSessionFile {
    /// Raw text of lines that FAILED to parse, aligned with [`Self::parsed`]
    /// (`None` where the line parsed or was blank). The loader no longer keeps
    /// every line: a 100 MB session used to hold a second full copy of the file
    /// in a `Vec<String>` while parsing.
    ///
    /// An `Arc<str>` shared with [`Self::unparsed_lines`], so a corrupt line
    /// costs its bytes ONCE in resident heap instead of being retained twice
    /// for the manager's life by two owned `String`s.
    pub(crate) unparsed_raw: Vec<Option<Arc<str>>>,
    /// Parse outcome per line (`None` for blank and unparseable lines), already
    /// in the manager's final `Arc` form.
    ///
    /// MEMORY SHAPE: the parsed entries are wrapped exactly once, DURING the
    /// parse, instead of landing in an intermediate `Vec<Option<FileEntry>>`
    /// and being moved into a second `Arc` buffer afterwards. On a full open
    /// that intermediate table was `size_of::<Option<FileEntry>>()` (664 B at
    /// the time of writing) per line — a multi-hundred-KB block whose only
    /// purpose was to be walked once into `Arc::new`.
    pub(crate) parsed: Vec<Option<Arc<FileEntry>>>,
    /// Raw text of non-blank lines that failed to parse. Shares each line's
    /// allocation with [`Self::unparsed_raw`] (an `Arc<str>` clone, not a
    /// second copy of the bytes).
    pub(crate) unparsed_lines: Vec<Arc<str>>,
    /// True when the final line lacked a `\n` (upstream's non-empty `pending`).
    pub(crate) torn_tail: bool,
    /// True when the first parsed entry is a session header (upstream's
    /// `loadEntriesFromFile` validation).
    pub(crate) header_valid: bool,
}

impl LoadedSessionFile {
    /// Parsed entries in file order, MOVED out of the parse result.
    ///
    /// INVARIANT (move, not clone): every element already is the manager's
    /// `Arc<FileEntry>` handle, so this is a pointer move — no entry, message
    /// body or tool result is duplicated here.
    pub(crate) fn into_shared_entries(self) -> Vec<Arc<FileEntry>> {
        let capacity = self.parsed.iter().filter(|entry| entry.is_some()).count();
        let mut shared: Vec<Arc<FileEntry>> = Vec::with_capacity(capacity);
        shared.extend(self.parsed.into_iter().flatten());
        shared
    }
}

/// Upper bound for a single session entry line; a longer line fails the load
/// instead of growing memory without limit (the former whole-file 256 MiB cap
/// silently truncated mid-line and then corrupted the file with a newline
/// repair — the cap now errors, per line, with no truncation).
pub(crate) const MAX_SESSION_LINE_BYTES: usize = 256 * 1024 * 1024;

/// The one error both full-session loaders raise for a line above
/// [`MAX_SESSION_LINE_BYTES`].
///
/// The cap is checked BEFORE the line is decoded, parsed or retained, so an
/// oversized (usually corrupt) line costs one `memchr` pass over the map or
/// one read buffer, never a resident copy. Shared so the streaming and the
/// mapped loader cannot drift apart on the message or the limit.
fn session_line_too_long(path: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "Session entry line exceeds {MAX_SESSION_LINE_BYTES}-byte limit: {}",
        path.display()
    )
}

/// Upper bound for one line while building a session listing
/// ([`SessionManager::list_sessions`] / [`SessionManager::list_session_headers`]).
///
/// A listing only needs the entry tag, the message role and small metadata
/// from a line. The full 256 MiB entry cap is the loader contract; paying it
/// here made a directory with one multi-hundred-MiB single-line session
/// allocate the whole line (growing `Vec` plus JSON string) just to count one
/// message. Over-cap lines are still consumed and counted from their retained
/// prefix, so `message_count` stays exact while listing memory stays bounded.
pub(crate) const LISTING_PEEK_LINE_BYTES: usize = 1024 * 1024;

/// Read-buffer size for a listing's per-file reader. The listing scans the
/// file for message tags (`fill_buf` chunks); a large buffer cuts the syscall
/// and loop count on a multi-hundred-MiB single-line session. 1 MiB matches
/// the loader's streaming buffer; the per-file allocation is transient and
/// released before the next candidate, while the listing's retained peak is
/// still bounded by [`LISTING_PEEK_LINE_BYTES`].
pub(crate) const LISTING_READ_BUFFER_SIZE: usize = 1024 * 1024;

/// Streaming read buffer size (upstream `SESSION_READ_BUFFER_SIZE`).
pub const SESSION_READ_BUFFER_SIZE: usize = 1024 * 1024;

/// Read-buffer size for streaming the SKIPPED prefix of a paged session
/// ([`SessionManager::for_each_prefix_entry`]). The prefix is scanned once per
/// consumer (usage totals, the virtual-model restore, recorded system
/// messages), so the whole 1 MiB loader buffer was allocated several times per
/// build — and each read was appended into `pending` whole, growing the
/// drain-retaining pending buffer to the read size as well. 64 KiB keeps the
/// identical streaming semantics (the memory cap is per LINE, not per read)
/// at a fraction of the transient footprint.
pub(crate) const PREFIX_SCAN_BUFFER_SIZE: usize = 64 * 1024;

/// Decode one session line, borrowing from `raw` when it is valid UTF-8 and
/// falling back to the lossy decode (upstream `StringDecoder`) — counting the
/// lossy lines — when it is not. One validation pass per line: the former
/// shape probed `from_utf8(..).is_err()` and then decoded again.
pub(crate) fn decode_session_line<'a>(
    raw: &'a [u8],
    lossy_lines: &mut usize,
) -> std::borrow::Cow<'a, str> {
    match std::str::from_utf8(raw) {
        Ok(text) => std::borrow::Cow::Borrowed(text),
        Err(_) => {
            *lossy_lines += 1;
            String::from_utf8_lossy(raw)
        }
    }
}

/// Upper bound for ONE line while streaming the skipped prefix of a paged
/// session ([`SessionManager::for_each_prefix_entry`] and the paged
/// compaction streamer). Prefix scans tolerate unknown/unparseable lines by
/// design, so without a cap a single corrupt line would grow the pending
/// buffer without limit. Deliberately smaller than
/// [`MAX_SESSION_LINE_BYTES`] (the full loader's contract): this is bulk
/// streaming of an already-unknown file, and a 32 MiB single entry line is
/// far beyond any realistic message.
pub const MAX_PREFIX_ENTRY_LINE_BYTES: usize = 32 * 1024 * 1024;

/// Append the missing trailing newline to a session file that was left torn by
/// a crash between an entry's line and its closing newline.
///
/// This is the same repair [`load_entries_from_file`] performs on the full-open
/// path (upstream `appendFileSync "\n"`); a paged open skips that loader, so it
/// must repair the tail itself before the manager starts appending — appending
/// raw JSON onto an unterminated line joins the two records and makes the whole
/// line unparseable on every later load.
#[cfg(feature = "session")]
pub(crate) fn repair_missing_trailing_newline(path: &Path) -> crate::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    if length == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(());
    }
    let mut append = std::fs::OpenOptions::new().append(true).open(path)?;
    append.write_all(b"\n")?;
    append.sync_all()?;
    Ok(())
}

thread_local! {
    /// Test seam (R1-L3-016): bytes examined by the streaming newline search
    /// on this thread. The old shape re-scanned the whole accumulated `pending`
    /// after every read (O(L^2) for one long line); the cursor shape scans each
    /// byte once. Thread-local so parallel integration tests stay isolated.
    static SESSION_LINE_SCAN_BYTES: Cell<u64> = const { Cell::new(0) };
    /// Test seam (R1-L1-009): `(entries visited, branch paths built)` by the
    /// turn-end entry-id lookup on this thread. The linear shape visited the
    /// whole branch path once per tool result (O(path x toolResults)); the
    /// indexed shape visits it a bounded number of times regardless of the
    /// result count. Thread-local so parallel integration tests stay isolated.
    static TURN_ENTRY_LOOKUP_SCANS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

pub(crate) fn note_turn_entry_lookup_scan() {
    TURN_ENTRY_LOOKUP_SCANS.with(|state| {
        let (entries, builds) = state.get();
        state.set((entries.saturating_add(1), builds));
    });
}

pub(crate) fn note_turn_entry_lookup_path_build() {
    TURN_ENTRY_LOOKUP_SCANS.with(|state| {
        let (entries, builds) = state.get();
        state.set((entries, builds.saturating_add(1)));
    });
}

pub(crate) fn reset_turn_entry_lookup_scans() {
    TURN_ENTRY_LOOKUP_SCANS.with(|state| state.set((0, 0)));
}

pub(crate) fn turn_entry_lookup_scans() -> (usize, usize) {
    TURN_ENTRY_LOOKUP_SCANS.with(Cell::get)
}

/// Bytes examined by the streaming session-line newline search on the current
/// thread (test seam, R1-L3-016).
#[doc(hidden)]
pub fn session_line_scan_bytes() -> u64 {
    SESSION_LINE_SCAN_BYTES.with(Cell::get)
}

/// Reset the current thread's streaming newline-search counter
/// (test seam, R1-L3-016).
#[doc(hidden)]
pub fn reset_session_line_scan_bytes() {
    SESSION_LINE_SCAN_BYTES.with(|bytes| bytes.set(0));
}

/// `memchr(b'\n', slice)` plus the scan-accounting seam: adds only the bytes
/// actually examined (the match is inclusive) to the thread-local total.
pub(crate) fn find_session_newline(slice: &[u8]) -> Option<usize> {
    let found = memchr::memchr(b'\n', slice);
    let examined = found.map_or(slice.len(), |index| index + 1);
    SESSION_LINE_SCAN_BYTES.with(|total| total.set(total.get().saturating_add(examined as u64)));
    found
}

/// Read all entries from a session file (upstream `loadEntriesFromFile`):
/// streamed line-by-line with a bounded read buffer and no whole-file cap, so
/// a read never stops mid-line. Invalid UTF-8 is tolerated lossily (upstream
/// `StringDecoder`) with a warning note. The header is validated before any
/// repair, and a missing trailing newline is repaired only after a COMPLETE
/// read (upstream `appendFileSync "\n"` on a non-empty final line).
/// Mmap-backed full-session loader. Returns `None` when the file cannot be
/// mapped (empty file, platform/permission), leaving the streaming loader as
/// the fallback. Lines are borrowed from the read-only map; only parsed values
/// and genuinely unparseable lines are owned.
///
/// The mmap reader rides the `session` feature (`tail_page`), so a
/// no-session build has no mapped loader at all and every read takes the
/// streaming fallback.
#[cfg(feature = "session")]
pub(crate) fn load_entries_from_file_mapped(
    path: &Path,
) -> crate::Result<Option<LoadedSessionFile>> {
    // Test/diagnostic escape hatch: the streaming loader remains the reference
    // implementation and can be forced for before/after measurements.
    if std::env::var_os("PIR_DISABLE_SESSION_MMAP").is_some() {
        return Ok(None);
    }
    let file = std::fs::File::open(path)
        .map_err(|error| anyhow::anyhow!("cannot read session {}: {error}", path.display()))?;
    let length = file
        .metadata()
        .map_err(|error| anyhow::anyhow!("cannot read session {}: {error}", path.display()))?
        .len();
    if length == 0 {
        return Ok(None);
    }
    let map = match tail_page::map_read_only(&file) {
        Ok(map) => map,
        Err(_) => return Ok(None),
    };
    // Exact per-line capacity: the map is fully readable, so one newline count
    // (a `memchr` pass, ~0.1 ms per 100 MB) replaces the byte-size estimate
    // `len / 256` (capped at 16 384). The estimate multiplies by the ELEMENT
    // size of `Vec<Option<FileEntry>>` (~664 B), so on a 2 MB fixture it
    // reserved one 5.4 MB block for 1 490 actual lines — 5x the file's parsed
    // footprint — and any file of 4 MB+ hit the cap at ~11 MB. The exact count
    // reserves exactly one slot per line, and the tail gets one more.
    let line_capacity = memchr::memchr_iter(b'\n', &map).count().saturating_add(1);
    let mut parsed: Vec<Option<Arc<FileEntry>>> = Vec::with_capacity(line_capacity);
    let mut unparsed_raw: Vec<Option<Arc<str>>> = Vec::with_capacity(line_capacity);
    let mut unparsed_lines: Vec<Arc<str>> = Vec::new();
    let mut header_version: Option<u32> = None;
    let mut lossy_lines = 0usize;
    let mut push_line = |raw: &[u8]| {
        let text = decode_session_line(raw, &mut lossy_lines);
        let entry = parse_entry_line_with_version(&text, header_version);
        if header_version.is_none() {
            if let Some(header) = entry.as_ref().and_then(FileEntry::as_header) {
                header_version = Some(header.version.unwrap_or(1));
            }
        }
        if entry.is_none() && !text.trim().is_empty() {
            // One allocation, shared by both tables: the manager keeps the
            // raw line for verbatim rewrites and the fork copies it, without
            // a second owned copy of a possibly huge corrupt line.
            let owned: Arc<str> = Arc::from(text.into_owned());
            unparsed_raw.push(Some(Arc::clone(&owned)));
            unparsed_lines.push(owned);
        } else {
            unparsed_raw.push(None);
        }
        parsed.push(entry.map(Arc::new));
    };

    let mut start = 0usize;
    let mut torn_tail = false;
    while start < map.len() {
        match find_session_newline(&map[start..]) {
            Some(relative) => {
                let end = start + relative;
                // Same per-line cap the streaming loader enforces: a single
                // line is the loader's memory unit, and the mapped path is the
                // DEFAULT open for any non-empty file. Without this check the
                // documented contract ("a longer line fails the load instead of
                // growing memory without limit") only held for the fallback —
                // a multi-GiB line was decoded, parsed and retained twice.
                if end - start > MAX_SESSION_LINE_BYTES {
                    return Err(session_line_too_long(path));
                }
                push_line(&map[start..end]);
                start = end + 1;
            }
            None => {
                // The final line has no newline: parse it exactly like the
                // streaming loader's `pending` tail and mark it torn.
                if map.len() - start > MAX_SESSION_LINE_BYTES {
                    return Err(session_line_too_long(path));
                }
                push_line(&map[start..]);
                torn_tail = true;
                break;
            }
        }
    }
    drop(push_line);
    finish_loaded_session(
        path,
        parsed,
        unparsed_raw,
        unparsed_lines,
        torn_tail,
        lossy_lines,
    )
    .map(Some)
}

pub(crate) fn load_entries_from_file(path: &Path) -> crate::Result<LoadedSessionFile> {
    use std::io::Read;
    if !path.exists() {
        return Ok(LoadedSessionFile {
            parsed: Vec::new(),
            unparsed_raw: Vec::new(),
            unparsed_lines: Vec::new(),
            torn_tail: false,
            header_valid: false,
        });
    }
    // Large sessions: map the file read-only and parse borrowed lines. This
    // avoids the streaming loader's `pending` buffer (a 64 MiB single-line
    // session otherwise holds the 64 MiB line plus the parsed entry). Fall
    // back to the incremental reader when mapping is unavailable (always in a
    // no-session build: the mmap reader rides the `session` feature).
    #[cfg(not(feature = "session"))]
    let mapped = None::<LoadedSessionFile>;
    #[cfg(feature = "session")]
    let mapped = load_entries_from_file_mapped(path)?;
    if let Some(loaded) = mapped {
        return Ok(loaded);
    }
    let mut file = std::fs::File::open(path)
        .map_err(|error| anyhow::anyhow!("cannot read session {}: {error}", path.display()))?;
    // Reserve from the file size (an entry averages a few hundred bytes), so a
    // large session does not pay repeated Vec growth on top of its parse.
    let estimated_entries = std::fs::metadata(path)
        .map(|meta| ((meta.len() / 256) as usize).min(16_384))
        .unwrap_or(0);
    let mut buffer = vec![0u8; SESSION_READ_BUFFER_SIZE];
    // Each line is parsed AS IT COMPLETES and its raw text is dropped right
    // there. The previous shape first collected every line into a
    // `Vec<String>` and parsed afterwards, which materialized a second full
    // copy of the file during the load (a 100 MB session was measured peaking
    // at ~1.8 GB on load + one turn). Only lines that FAIL to parse stay
    // owned, in `unparsed_raw` (aligned with `parsed` so the fork can carry
    // them verbatim); `unparsed_lines` keeps the manager's append-only list.
    let mut parsed: Vec<Option<Arc<FileEntry>>> = Vec::with_capacity(estimated_entries);
    let mut unparsed_raw: Vec<Option<Arc<str>>> = Vec::with_capacity(estimated_entries);
    let mut unparsed_lines: Vec<Arc<str>> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    // Bytes at the tail of `pending` already searched for a newline. The loop
    // used to rescan `pending[line_start..]` from zero after every read, which
    // is O(L^2) for one long line; the cursor makes each byte be scanned once.
    let mut scanned = 0usize;
    let mut lossy_lines = 0usize;
    let mut header_version: Option<u32> = None;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| anyhow::anyhow!("cannot read session {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        pending.extend_from_slice(&buffer[..read]);
        let mut line_start = 0usize;
        while let Some(relative) = find_session_newline(&pending[line_start + scanned..]) {
            let end = line_start + scanned + relative;
            let raw = &pending[line_start..end];
            // ONE UTF-8 validation per line: decoding the line and observing
            // whether it was lossy is the same check, so the former separate
            // `from_utf8(raw).is_err()` probe (a second full validation of the
            // whole file) folds into the decode.
            let text = decode_session_line(raw, &mut lossy_lines);
            let entry = parse_entry_line_with_version(&text, header_version);
            if header_version.is_none() {
                if let Some(header) = entry.as_ref().and_then(FileEntry::as_header) {
                    header_version = Some(header.version.unwrap_or(1));
                }
            }
            if entry.is_none() && !text.trim().is_empty() {
                // One allocation, shared by both tables (see the mapped
                // loader's identical branch).
                let owned: Arc<str> = Arc::from(text.into_owned());
                unparsed_raw.push(Some(Arc::clone(&owned)));
                unparsed_lines.push(owned);
            } else {
                unparsed_raw.push(None);
            }
            parsed.push(entry.map(Arc::new));
            line_start = end + 1;
            scanned = 0;
        }
        pending.drain(..line_start);
        // Everything left was covered by the search above; the next read only
        // has to scan the bytes it appends.
        scanned = pending.len();
        if pending.len() > MAX_SESSION_LINE_BYTES {
            return Err(session_line_too_long(path));
        }
    }
    let torn_tail = !pending.is_empty();
    if torn_tail {
        let text = decode_session_line(&pending, &mut lossy_lines);
        // The version a header on this last line carries is never consumed:
        // nothing is parsed after it (upstream reads the version off the
        // first entry, which the loop above already resolved).
        let entry = parse_entry_line_with_version(&text, header_version);
        if entry.is_none() && !text.trim().is_empty() {
            // One allocation, shared by both tables: the manager keeps the
            // raw line for verbatim rewrites and the fork copies it, without
            // a second owned copy of a possibly huge corrupt line.
            let owned: Arc<str> = Arc::from(text.into_owned());
            unparsed_raw.push(Some(Arc::clone(&owned)));
            unparsed_lines.push(owned);
        } else {
            unparsed_raw.push(None);
        }
        parsed.push(entry.map(Arc::new));
    }
    finish_loaded_session(
        path,
        parsed,
        unparsed_raw,
        unparsed_lines,
        torn_tail,
        lossy_lines,
    )
}

/// How many skipped-line warnings one session load names individually before
/// collapsing the rest into a single summary line. A load that skipped a whole
/// corrupt range must stay diagnosable without flooding stderr; the summary
/// keeps the exact total.
pub(crate) const UNPARSED_LINE_WARN_LIMIT: usize = 5;

/// One-line preview of a raw session line for a warning message (PIR-BIN-092):
/// trimmed and character-capped so a 256 MiB line cannot flood the log.
pub(crate) fn unparsed_line_preview(raw: &str) -> String {
    const MAX_CHARS: usize = 160;
    let trimmed = raw.trim();
    if trimmed.chars().count() <= MAX_CHARS {
        return trimmed.to_owned();
    }
    let head: String = trimmed.chars().take(MAX_CHARS).collect();
    format!("{head}...")
}

/// Warn about every line the loader skipped, naming its 1-based line number and
/// a preview of the raw text (PIR-BIN-092: before this, a skipped line was only
/// counted by the manager's rewrite-refusal warning — no line number, nothing
/// naming the row — and its disappearance from the branch was silent).
///
/// `unparsed_raw` is aligned with the loader's per-line table (blank lines are
/// `None`), so the enumerated index + 1 is the physical line number.
pub(crate) fn warn_unparsed_lines(path: &Path, unparsed_raw: &[Option<Arc<str>>]) {
    let skipped: Vec<(usize, &str)> = unparsed_raw
        .iter()
        .enumerate()
        .filter_map(|(index, raw)| raw.as_deref().map(|raw| (index + 1, raw)))
        .collect();
    if skipped.is_empty() {
        return;
    }
    for (line_number, raw) in skipped.iter().take(UNPARSED_LINE_WARN_LIMIT) {
        tracing::warn!(
            "session {}: skipping undeserializable line {line_number} \
             (earlier history is kept; the raw line stays in the file and is \
             carried verbatim by rewrites): {}",
            path.display(),
            unparsed_line_preview(raw)
        );
    }
    if skipped.len() > UNPARSED_LINE_WARN_LIMIT {
        tracing::warn!(
            "session {}: {} undeserializable line(s) in total; the first {} are \
             listed above (the earliest is line {})",
            path.display(),
            skipped.len(),
            UNPARSED_LINE_WARN_LIMIT,
            skipped[0].0
        );
    }
}

/// Shared post-processing for the streaming and mmap session loaders: warn
/// about lossy UTF-8 lines, validate the header, and repair a torn trailing
/// newline. Extracted so both loaders cannot drift.
pub(crate) fn finish_loaded_session(
    path: &Path,
    parsed: Vec<Option<Arc<FileEntry>>>,
    unparsed_raw: Vec<Option<Arc<str>>>,
    unparsed_lines: Vec<Arc<str>>,
    torn_tail: bool,
    lossy_lines: usize,
) -> crate::Result<LoadedSessionFile> {
    if lossy_lines > 0 {
        tracing::warn!(
            "session {} contains {lossy_lines} line(s) with invalid UTF-8; decoded lossily",
            path.display()
        );
    }

    let mut loaded = LoadedSessionFile {
        parsed,
        unparsed_raw,
        unparsed_lines,
        torn_tail,
        header_valid: false,
    };

    // Validate the session header before repairing the file (upstream
    // `loadEntriesFromFile`): the first parsed line must be a session header;
    // otherwise the file is not a session (no entries, no repair).
    let first_entry = loaded.parsed.iter().flatten().next();
    loaded.header_valid = first_entry.is_some_and(|entry| entry.is_header());
    if first_entry.is_some() && !loaded.header_valid {
        loaded.parsed.clear();
        loaded.unparsed_raw.clear();
        loaded.unparsed_lines.clear();
        return Ok(loaded);
    }

    // Only a session that actually loads gets per-line skip warnings: a file
    // that is not a session at all is refused by the caller with its own
    // error, and enumerating every line of it as "skipped" would bury that.
    if loaded.header_valid {
        warn_unparsed_lines(path, &loaded.unparsed_raw);
    }

    if loaded.header_valid && loaded.torn_tail {
        // Repair a missing trailing newline (upstream `appendFileSync "\n"`).
        let mut append = std::fs::OpenOptions::new().append(true).open(path)?;
        append.write_all(b"\n")?;
    }
    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oversized_session(tag: &str) -> std::path::PathBuf {
        use std::io::Write;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let directory = std::env::temp_dir().join(format!(
            "pir-session-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).expect("create fixture directory");
        let path = directory.join("oversized.jsonl");
        let mut file = std::fs::File::create(&path).expect("create session file");
        // A small first line, then ONE line longer than the per-line cap,
        // written in chunks so the test itself never materializes it.
        file.write_all(b"{\"type\":\"session\",\"version\":3}\n")
            .expect("first line");
        let chunk = [b'x'; 1024 * 1024];
        while file.metadata().expect("stat fixture").len()
            <= MAX_SESSION_LINE_BYTES as u64 + 1024 * 1024
        {
            file.write_all(&chunk).expect("oversized line chunk");
        }
        file.write_all(b"\n").expect("terminate the oversized line");
        file.flush().expect("flush session file");
        path
    }

    fn assert_cap_error(path: &Path, outcome: crate::Result<()>) {
        let error = match outcome {
            Ok(_) => panic!("the load must refuse the oversized line"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(
            message.contains("exceeds") && message.contains(&MAX_SESSION_LINE_BYTES.to_string()),
            "unexpected error: {message}"
        );
        let _ = std::fs::remove_dir_all(path.parent().expect("fixture dir"));
    }

    /// The mapped loader is the DEFAULT full-open path for any non-empty
    /// session file, so it must enforce the same per-line cap the streaming
    /// loader does. The oversized line has to be refused (never decoded,
    /// parsed or retained) instead of being buffered, which is what the
    /// module docs promise.
    #[cfg(feature = "session")]
    #[test]
    fn mapped_loader_refuses_a_line_over_the_per_line_cap() {
        let path = oversized_session("mmap-cap");
        assert_cap_error(&path, load_entries_from_file_mapped(&path).map(|_| ()));
    }

    /// The streaming fallback and the mapped default must agree on the cap:
    /// `load_entries_from_file` picks either path, and both must refuse.
    #[test]
    fn either_loader_refuses_a_line_over_the_per_line_cap() {
        let path = oversized_session("loader-cap");
        assert_cap_error(&path, load_entries_from_file(&path).map(|_| ()));
    }
}
