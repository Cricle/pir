use super::*;

/// The header+peek discovery payload of [`SessionManager::list_sessions`]
/// (upstream `buildSessionInfo`): the latest `session_info` name, the first
/// user message's text, the message count, and — only when explicitly
/// requested — the joined text of every user/assistant message (the
/// selector-search corpus). The listing itself passes `collect_corpus=false`
/// and stores a lazy descriptor instead (R1-L3-013).
pub(crate) struct SessionInfoPeek {
    pub(crate) name: Option<String>,
    pub(crate) first_message: String,
    pub(crate) all_messages_text: String,
    pub(crate) message_count: usize,
    /// Newest entry `timestamp` (unix millis) seen while peeking. Upstream
    /// `SessionInfo.modified` is the last in-file activity, not the file mtime
    /// (session-manager.ts:859-873).
    pub(crate) last_activity: Option<u64>,
}

/// The newest NUMERIC `timestamp` value on one JSONL line (unix millis).
///
/// Entry `timestamp` fields are ISO strings while the nested message
/// `timestamp` is the numeric activity clock (upstream `msg.timestamp`); the
/// scan therefore visits every occurrence and keeps the largest numeric one,
/// skipping the quoted ISO values. No JSON parse: a tool-result line can be
/// megabytes.
pub(crate) fn line_timestamp(line: &[u8]) -> Option<u64> {
    const KEY: &[u8] = b"\"timestamp\"";
    let mut best: Option<u64> = None;
    let mut offset = 0;
    while let Some(found) = line[offset..]
        .windows(KEY.len())
        .position(|window| window == KEY)
    {
        let mut index = offset + found + KEY.len();
        while line
            .get(index)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        {
            index += 1;
        }
        if line.get(index) == Some(&b':') {
            index += 1;
            while line
                .get(index)
                .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
            {
                index += 1;
            }
            let start = index;
            while line.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
            }
            if index > start {
                if let Ok(text) = std::str::from_utf8(&line[start..index]) {
                    if let Ok(value) = text.parse::<u64>() {
                        best = Some(best.map_or(value, |current| current.max(value)));
                    }
                }
            }
        }
        offset = (offset + found + 1).max(index);
    }
    best
}

/// A session's last-activity time from the file tail: the newest entry
/// `timestamp` in the last [`ACTIVITY_TAIL_BYTES`], falling back to `fallback`
/// (the file mtime) when the tail carries none. Upstream `modified` is
/// activity, not mtime (PIR-BIN-056); reading a bounded tail keeps `-c` and
/// `--resume` cheap.
pub(crate) const ACTIVITY_TAIL_BYTES: u64 = 256 * 1024;

pub(crate) fn session_last_activity(
    path: &Path,
    file_len: u64,
    fallback: SystemTime,
) -> SystemTime {
    let start = file_len.saturating_sub(ACTIVITY_TAIL_BYTES);
    let Ok(mut file) = std::fs::File::open(path) else {
        return fallback;
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return fallback;
    }
    let mut buffer = Vec::with_capacity((file_len - start) as usize);
    if file
        .take(ACTIVITY_TAIL_BYTES)
        .read_to_end(&mut buffer)
        .is_err()
    {
        return fallback;
    }
    // A mid-line first fragment cannot be parsed; start at the next newline.
    let slice = if start > 0 {
        match buffer.iter().position(|byte| *byte == b'\n') {
            Some(index) => &buffer[index + 1..],
            None => buffer.as_slice(),
        }
    } else {
        buffer.as_slice()
    };
    line_timestamp(slice)
        .map(|millis| SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(millis))
        .unwrap_or(fallback)
}

/// Whether a serialized message line carries `"role":"<role>"` at the JSON
/// structure level. The listing peeks every user/assistant message to build
/// `allMessagesText`, but a tool-result line can be megabytes; a byte scan for
/// the role marker lets the peek skip deserializing those lines entirely.
/// Whitespace between the tokens is tolerated: hand-written fixtures and any
/// valid pretty-printed JSONL must list the same as pir's compact writer.
/// Text content containing the literal is JSON-escaped (`\"`), so it cannot
/// produce a false positive.
///
/// One scan reports both roles: the peek asks "assistant?" and "user?" for
/// every message line, and the old shape scanned (and allocated a quoted-role
/// `String`) once per question.
pub(crate) fn line_message_roles(line: &[u8]) -> (bool, bool) {
    let key = b"\"role\"";
    let mut is_assistant = false;
    let mut is_user = false;
    let mut offset = 0;
    while let Some(found) = line[offset..]
        .windows(key.len())
        .position(|window| window == key)
    {
        let mut rest = &line[offset + found + key.len()..];
        while rest.first().is_some_and(|byte| byte.is_ascii_whitespace()) {
            rest = &rest[1..];
        }
        if rest.first() == Some(&b':') {
            rest = &rest[1..];
            while rest.first().is_some_and(|byte| byte.is_ascii_whitespace()) {
                rest = &rest[1..];
            }
            if rest.starts_with(b"\"assistant\"") {
                is_assistant = true;
            } else if rest.starts_with(b"\"user\"") {
                is_user = true;
            }
        }
        offset += found + key.len();
    }
    (is_assistant, is_user)
}

/// The searchable text of one message's content blocks (upstream
/// `extractTextContent`): TEXT blocks joined with a single space, non-text
/// blocks skipped.
pub(crate) fn searchable_content_text(content: &[pir_ai_types::ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            pir_ai_types::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a serialized entry line carries `{"type":"<expected>"` at the top
/// level (whitespace between the tokens is tolerated). The listing's message
/// count uses this byte scan instead of deserializing every line; pir (and
/// upstream `JSON.stringify`) write the tag first, so the check is exact for
/// the format both sides produce.
pub(crate) fn line_has_entry_type(line: &[u8], expected: &str) -> bool {
    let line = line.trim_ascii_start();
    let Some(rest) = line.strip_prefix(b"{") else {
        return false;
    };
    let Some(rest) = rest.trim_ascii_start().strip_prefix(b"\"type\"") else {
        return false;
    };
    let Some(rest) = rest.trim_ascii_start().strip_prefix(b":") else {
        return false;
    };
    let Some(rest) = rest.trim_ascii_start().strip_prefix(b"\"") else {
        return false;
    };
    let Some(rest) = rest.strip_prefix(expected.as_bytes()) else {
        return false;
    };
    rest.first() == Some(&b'"')
}

/// Read ONE line into `line` with a hard cap, using `fill_buf`/`consume` so a
/// line longer than `max` never grows `line` past the cap.
///
/// Returns `Ok(true)` when one line was consumed: either the terminated line
/// itself (including the `\n`) or the final unterminated tail at EOF, OR an
/// over-long line was skipped (then `line` is left EMPTY — a real line is
/// never empty because a blank line keeps its `\n`). Returns `Ok(false)` at
/// EOF with nothing left. Overlong bytes are discarded through their newline,
/// so the caller can `continue` with the next line instead of misparsing the
/// second half as a fresh one.
///
/// The cap counts CONTENT bytes: a terminated line may carry `max` bytes plus
/// its `\n`, but an unterminated tail has no newline to account for, so it
/// must fit in `max` itself (an EOF tail of `max + 1` is over-long).
pub(crate) fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<bool> {
    Ok(read_bounded_line_impl(reader, line, max, false)?.0)
}

/// [`read_bounded_line`] with control over what an over-cap line leaves in
/// `line`.
///
/// `retain_prefix` keeps the bytes accumulated before the cap was hit instead
/// of clearing them. Callers that only byte-scan the line's head (the listing
/// tag/role checks) use this to count an oversized entry without ever holding
/// the whole line. Parsers that need valid JSON keep it `false` and treat a
/// truncated line as absent.
///
/// Returns `(consumed, truncated)`: `consumed` is the old `read_bounded_line`
/// result (a line or an over-cap line was consumed; `false` only at EOF), and
/// `truncated` says the retained `line` is only a prefix. The retained prefix
/// never exceeds `max` bytes, so `max` remains the memory bound.
pub(crate) fn read_bounded_line_impl<R: std::io::BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max: usize,
    retain_prefix: bool,
) -> std::io::Result<(bool, bool)> {
    line.clear();
    let mut discarding = false;
    let mut truncated = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            // EOF: a non-empty tail is a final unterminated line; an over-long
            // tail was already dropped (or retained as a prefix). The
            // no-prefix path keeps the historical result: a discarded
            // `max + 1` tail reports no line.
            return Ok((!line.is_empty() || (truncated && retain_prefix), truncated));
        }
        let newline = memchr::memchr(b'\n', buf);
        let take = newline.map_or(buf.len(), |index| index + 1);
        if !discarding {
            // The newline, when present, is the one byte `max + 1` admits.
            let allowed = match newline {
                Some(_) => max.saturating_add(1),
                None => max,
            };
            if line.len().saturating_add(take) > allowed {
                discarding = true;
                truncated = true;
                if !retain_prefix {
                    line.clear();
                }
            } else {
                line.extend_from_slice(&buf[..take]);
            }
        }
        reader.consume(take);
        if newline.is_some() {
            return Ok((true, truncated));
        }
    }
}

/// Test/profiling seam for [`read_bounded_line`]: exercises the cap with a
/// small `max` instead of a 256 MiB fixture.
#[doc(hidden)]
pub fn read_bounded_line_for_test<R: std::io::BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<bool> {
    read_bounded_line(reader, line, max)
}

/// Stream the remainder of a session file once and extract the full
/// [`SessionInfoPeek`] payload, including the selector-search corpus. Used by
/// the lazy corpus reader ([`read_session_corpus_for_search`]) and the test
/// seams; production listings use [`peek_session_listing`], which skips the
/// corpus.
pub(crate) fn peek_session_info(reader: &mut impl std::io::BufRead) -> SessionInfoPeek {
    peek_session_info_mode(reader, MAX_SESSION_LINE_BYTES, true, false)
}

/// [`peek_session_info`] with an injectable line cap (test seam): the small
/// `max` exercises the over-cap discard path without a 256 MiB fixture.
pub(crate) fn peek_session_info_with_max(
    reader: &mut impl std::io::BufRead,
    max: usize,
) -> SessionInfoPeek {
    peek_session_info_mode(reader, max, true, false)
}

/// The listing peek: name, first user message, and message count, but NO
/// corpus. Once the first user text is known, later message lines are skipped
/// after the cheap `type`/role byte scans — the listing never deserializes
/// hundreds of conversation messages just to throw their joined text away.
///
/// The line cap is [`LISTING_PEEK_LINE_BYTES`], far below the loader's
/// 256 MiB entry cap: an individual message body is never needed here, and
/// buffering it made a listing allocate the whole line just to count it.
pub(crate) fn peek_session_listing(reader: &mut impl std::io::BufRead) -> SessionInfoPeek {
    peek_session_info_mode(reader, LISTING_PEEK_LINE_BYTES, false, true)
}

/// Shared scanner behind [`peek_session_info`] and [`peek_session_listing`].
///
/// Every `message` line is counted with a cheap byte scan. User/assistant
/// lines are deserialized only when their text is actually needed: always for
/// the first user message, and for every user/assistant message only when
/// `collect_corpus` is set. When `retain_prefix` is set, an over-cap line's
/// head is scanned for the entry tag/role (so the message is still counted)
/// but is never deserialized: a prefix is not valid JSON.
pub(crate) fn peek_session_info_mode(
    reader: &mut impl std::io::BufRead,
    max: usize,
    collect_corpus: bool,
    retain_prefix: bool,
) -> SessionInfoPeek {
    let mut peek = SessionInfoPeek {
        name: None,
        first_message: String::new(),
        all_messages_text: String::new(),
        message_count: 0,
        last_activity: None,
    };
    let mut line = Vec::new();
    while let Ok((consumed, truncated)) =
        read_bounded_line_impl(reader, &mut line, max, retain_prefix)
    {
        if !consumed {
            break;
        }
        if let Some(timestamp) = line_timestamp(&line) {
            peek.last_activity = Some(
                peek.last_activity
                    .map_or(timestamp, |best| best.max(timestamp)),
            );
        }
        if truncated {
            // The retained prefix is enough for the byte-level tag/role scan
            // but not for JSON parsing. Count the message and move on.
            if line_has_entry_type(&line, "message") {
                peek.message_count += 1;
            }
            continue;
        }
        // An empty `line` after a consumed non-truncated read is an over-long
        // line that was discarded through its newline; skip it.
        if line.is_empty() {
            continue;
        }
        if line_has_entry_type(&line, "message") {
            peek.message_count += 1;
            // Upstream keeps only user/assistant text in `allMessagesText`
            // (and only a user's text is the first message). One byte scan
            // answers both role questions.
            let (is_assistant, is_user) = line_message_roles(&line);
            if !is_assistant && !is_user {
                continue;
            }
            // The listing only needs the first user message. Once it exists,
            // the remaining conversation lines contribute nothing to a
            // listing, so skip their JSON parse entirely.
            if !collect_corpus && !peek.first_message.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&line) else {
                continue;
            };
            let Some(FileEntry::Message(message_entry)) = parse_entry_line(text) else {
                continue;
            };
            let text = match &message_entry.message {
                StoredMessage::User(user) if user.role == pir_ai_types::UserRole::User => {
                    searchable_content_text(&user.content)
                }
                StoredMessage::Assistant(assistant) => searchable_content_text(&assistant.content),
                _ => continue,
            };
            if text.is_empty() {
                continue;
            }
            let is_first_user = peek.first_message.is_empty() && is_user && !is_assistant;
            if collect_corpus {
                if !peek.all_messages_text.is_empty() {
                    peek.all_messages_text.push(' ');
                }
                peek.all_messages_text.push_str(&text);
            }
            if is_first_user {
                peek.first_message = text;
            }
        } else if line_has_entry_type(&line, "session_info") {
            let Ok(text) = std::str::from_utf8(&line) else {
                continue;
            };
            let Some(FileEntry::SessionInfo(info)) = parse_entry_line(text) else {
                continue;
            };
            // Latest session_info wins; empty names clear (upstream).
            peek.name = info
                .name
                .as_ref()
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty());
        }
    }
    if peek.first_message.is_empty() {
        peek.first_message = "(no messages)".to_owned();
    }
    peek
}

/// Open one session file ONCE: bounded header scan, `cwd` filter, then the
/// discovery peek over the same reader. `None` when the file is not a session
/// (no header) or its header cwd does not match `resolved_cwd` (the caller
/// then skips it without a peek pass).
pub(crate) fn read_session_listing(
    path: &Path,
    resolved_cwd: Option<&str>,
    file_len: u64,
) -> Option<(SessionHeader, SessionInfoPeek)> {
    SESSION_LIST_FILE_READS.fetch_add(1, Ordering::Relaxed);
    if let Some(parent) = path.parent() {
        record_session_list_file_read_in(parent);
    }
    let mut reader = std::io::BufReader::with_capacity(
        listing_read_buffer_size(file_len),
        std::fs::File::open(path).ok()?,
    );
    let header = read_session_header_from_reader(&mut reader)
        .ok()
        .flatten()?;
    if let Some(reference) = resolved_cwd {
        if !session_cwd_matches(Some(header.cwd.as_str()), reference) {
            return None;
        }
    }
    let peek = peek_session_listing(&mut reader);
    Some((header, peek))
}

/// Build the lazy corpus descriptor a listing stores in
/// [`SessionSummary::all_messages_text`]: the file's mtime (nanoseconds) and
/// length fingerprint the snapshot, and the path lets the search scanner
/// re-read the transcript on demand.
pub(crate) fn lazy_session_corpus_marker(
    path: &Path,
    modified: SystemTime,
    file_len: u64,
) -> String {
    let version = modified
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let path = path.to_string_lossy();
    let mut marker = String::with_capacity(LAZY_SESSION_CORPUS_PREFIX.len() + 40 + path.len());
    marker.push_str(LAZY_SESSION_CORPUS_PREFIX);
    marker.push_str(&format!("{version:x}:{file_len:x}"));
    marker.push('\u{0}');
    marker.push_str(&path);
    marker
}

/// The file path carried by a lazy corpus descriptor, or `None` when `text`
/// is a literal corpus (a summary built in memory / by a test).
pub fn lazy_session_corpus_path(text: &str) -> Option<&Path> {
    let rest = text.strip_prefix(LAZY_SESSION_CORPUS_PREFIX)?;
    let (_fingerprint, path) = rest.split_once('\u{0}')?;
    if path.is_empty() {
        return None;
    }
    Some(Path::new(path))
}

/// Stream a session file and rebuild its full selector-search corpus
/// (R1-L3-013): every user/assistant message's text joined with a space,
/// exactly like the old listing peek. The search code calls this only when a
/// query actually has to scan the messages of a lazily-listed session.
///
/// Best-effort: a non-regular file (the listing's TOCTOU FIFO guard) or a
/// file without a session header yields `None`.
pub fn read_session_corpus_for_search(path: &Path) -> Option<String> {
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut reader = std::io::BufReader::with_capacity(
        LISTING_READ_BUFFER_SIZE,
        std::fs::File::open(path).ok()?,
    );
    read_session_header_from_reader(&mut reader)
        .ok()
        .flatten()?;
    Some(peek_session_info(&mut reader).all_messages_text)
}

/// Scan a session file for the latest `session_info` name ONLY (the
/// header-only listing): message lines are skipped with the same byte-level
/// `type` scan the full peek uses and never deserialized, so no message text
/// (and no `all_messages_text` corpus) is materialized.
pub(crate) fn peek_session_name(reader: &mut impl std::io::BufRead) -> Option<String> {
    peek_session_name_with_max(reader, LISTING_PEEK_LINE_BYTES)
}

/// [`peek_session_name`] with an injectable line cap (test seam; see
/// [`peek_session_info_with_max`]).
pub(crate) fn peek_session_name_with_max(
    reader: &mut impl std::io::BufRead,
    max: usize,
) -> Option<String> {
    let mut name = None;
    let mut line = Vec::new();
    while let Ok((consumed, truncated)) = read_bounded_line_impl(reader, &mut line, max, true) {
        if !consumed {
            break;
        }
        if truncated {
            // A prefix of an oversized line is not valid JSON; it cannot be a
            // complete `session_info` entry, so skip it and keep scanning.
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if !line_has_entry_type(&line, "session_info") {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        let Some(FileEntry::SessionInfo(info)) = parse_entry_line(text) else {
            continue;
        };
        // Latest session_info wins; empty names clear (upstream).
        name = info
            .name
            .as_ref()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
    }
    name
}

/// Test/profiling seam for [`peek_session_info_with_max`], flattened to the
/// fields the cap tests assert: `(name, first_message, message_count)`.
#[doc(hidden)]
pub fn peek_session_info_for_test(
    reader: &mut impl std::io::BufRead,
    max: usize,
) -> (Option<String>, String, usize) {
    let peek = peek_session_info_with_max(reader, max);
    (peek.name, peek.first_message, peek.message_count)
}

/// Test/profiling seam for the listing peek with an injectable cap. Unlike
/// [`peek_session_info_for_test`], over-cap lines keep their prefix so the
/// message count and a following small line still behave like production
/// ([`peek_session_listing`]).
#[doc(hidden)]
pub fn peek_session_listing_for_test(
    reader: &mut impl std::io::BufRead,
    max: usize,
) -> (Option<String>, String, usize) {
    let peek = peek_session_info_mode(reader, max, false, true);
    (peek.name, peek.first_message, peek.message_count)
}

/// Test/profiling seam for [`peek_session_name_with_max`].
#[doc(hidden)]
pub fn peek_session_name_for_test(
    reader: &mut impl std::io::BufRead,
    max: usize,
) -> Option<String> {
    peek_session_name_with_max(reader, max)
}

/// Header-only listing over an ALREADY-OPEN transcript: bounded header scan,
/// cwd filter, then the session_info-only tail scan.
///
/// The caller ([`SessionManager::list_session_headers`]) opens the file once
/// and hands the same handle to [`session_last_activity_on`] afterwards; the
/// old shape opened the path here and again for the activity tail, doubling
/// the per-file opens of a listing (measured 29.6 ms p50 per 100 sessions vs
/// 10.9 ms for the single-open `list_sessions`). The bytes read, the parser
/// and the cwd filter are unchanged.
pub(crate) fn read_session_header_listing(
    file: &std::fs::File,
    resolved_cwd: Option<&str>,
    file_len: u64,
) -> Option<(SessionHeader, Option<String>)> {
    SESSION_HEADER_LIST_FILE_READS.fetch_add(1, Ordering::Relaxed);
    let mut reader = std::io::BufReader::with_capacity(listing_read_buffer_size(file_len), file);
    let header = read_session_header_from_reader(&mut reader)
        .ok()
        .flatten()?;
    if let Some(reference) = resolved_cwd {
        if !session_cwd_matches(Some(header.cwd.as_str()), reference) {
            return None;
        }
    }
    let name = peek_session_name(&mut reader);
    Some((header, name))
}

/// [`session_last_activity`] over an ALREADY-OPEN transcript: same tail window
/// (`file_len - ACTIVITY_TAIL_BYTES`), same mid-line resync, same
/// `unwrap_or(fallback)` to the file mtime — only the open moves to the
/// caller, which already has the handle.
///
/// The handle's own length is preferred over the listing's earlier `file_len`
/// when it moved (a concurrent append between the directory scan and this
/// read): the stale length would anchor the window before the real tail and
/// report an older activity than the file holds. For an unchanged file the two
/// lengths are equal and the result is byte-identical to the two-open shape.
pub(crate) fn session_last_activity_on(
    file: &std::fs::File,
    file_len: u64,
    fallback: SystemTime,
) -> SystemTime {
    let file_len = file
        .metadata()
        .map(|metadata| metadata.len())
        .unwrap_or(file_len);
    let start = file_len.saturating_sub(ACTIVITY_TAIL_BYTES);
    let mut file = file;
    if file.seek(SeekFrom::Start(start)).is_err() {
        return fallback;
    }
    let mut buffer = Vec::with_capacity((file_len - start) as usize);
    if file
        .take(ACTIVITY_TAIL_BYTES)
        .read_to_end(&mut buffer)
        .is_err()
    {
        return fallback;
    }
    // A mid-line first fragment cannot be parsed; start at the next newline.
    let slice = if start > 0 {
        match buffer.iter().position(|byte| *byte == b'\n') {
            Some(index) => &buffer[index + 1..],
            None => buffer.as_slice(),
        }
    } else {
        buffer.as_slice()
    };
    line_timestamp(slice)
        .map(|millis| SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(millis))
        .unwrap_or(fallback)
}

/// Whether a header cwd matches the reference cwd (upstream
/// `sessionCwdMatches`: resolved-path comparison, case-insensitive on Windows
/// — see [`resolved_paths_equal`]). Takes the header cwd borrowed: the
/// listings used to build a `Some(header.cwd.clone())` just to call this, one
/// `String` copy per candidate file.
pub(crate) fn session_cwd_matches(cwd: Option<&str>, resolved_cwd: &str) -> bool {
    cwd.filter(|value| !value.is_empty())
        .is_some_and(|value| resolved_paths_equal(&resolve_path_str(value), resolved_cwd))
}

/// The process working directory as a string (upstream `process.cwd()`).
pub(crate) fn current_cwd_string() -> String {
    std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_else(|_| String::from("."))
}

/// Path of the most recent session file for `cwd`, if any (upstream
/// `findMostRecentSession`).
pub(crate) fn find_most_recent_session(session_dir: &Path, cwd: Option<&str>) -> Option<PathBuf> {
    let resolved_cwd = cwd.map(resolve_path_str);
    let mut files: Vec<(PathBuf, SystemTime)> = std::fs::read_dir(session_dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("jsonl"))
        .filter_map(|path| {
            // `Path::metadata` follows symlinks (a symlink to a regular
            // session stays a candidate) but rejects FIFOs/devices/dirs:
            // opening a `*.jsonl` FIFO would block `/resume` forever.
            // Accepted TOCTOU: the header read opens the path again; a swap to
            // a FIFO between this check and that open could still block.
            let metadata = std::fs::metadata(&path).ok()?;
            if !metadata.is_file() {
                return None;
            }
            let mtime = metadata.modified().ok()?;
            let activity = session_last_activity(&path, metadata.len(), mtime);
            Some((path, activity))
        })
        .collect();
    files.sort_by(|(path_a, time_a), (path_b, time_b)| {
        time_b.cmp(time_a).then_with(|| path_b.cmp(path_a))
    });
    files.into_iter().map(|(path, _)| path).find(|path| {
        read_session_header_for_discovery(path).is_some_and(|header| {
            resolved_cwd
                .as_deref()
                .is_none_or(|reference| session_cwd_matches(Some(header.cwd.as_str()), reference))
        })
    })
}
