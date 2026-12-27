use super::*;

/// Attempts, and the pause between them, for a session read that observed a
/// ZERO-BYTE file (see [`load_entries_retrying_transient_empties`]).
///
/// The budget is `ATTEMPTS * DELAY` = ~500 ms, and it has to cover the whole
/// competing-writer window, not just one observation: a CI runner is far
/// slower than a developer's disk (Windows runners add antivirus/filter-driver
/// latency to every open+read, and each retry re-reads the full transcript).
/// The previous 10 x 5 ms = 50 ms budget lost that race on CI: the W13 test
/// `open_retries_a_transient_zero_byte_file_instead_of_reinitializing` timed
/// out and reported "a zero-byte transient must not be read as a new empty
/// session", while passing locally in 0.05 s.
///
/// Spending the whole budget on every zero-byte file is not acceptable: an
/// `open` over a GENUINELY empty session file measured 596 ms with a flat
/// 100-attempt loop, a 12x startup regression on the `open`/`--session`
/// empty-file case. The retry therefore only waits while the file still looks
/// like it is being written (see `TRANSIENT_EMPTY_MTIME_GRACE`); a zero-byte
/// file whose mtime is already older than that is returned as the documented
/// empty session on the FIRST observation.
pub(crate) const EMPTY_SESSION_READ_ATTEMPTS: usize = 100;
pub(crate) const EMPTY_SESSION_READ_DELAY: std::time::Duration =
    std::time::Duration::from_millis(5);

/// How recently a zero-byte session file must have been modified for the
/// reader to treat it as a transient rather than a genuinely empty file.
///
/// This is the only thing that keeps the widened retry budget from costing
/// every empty-file `open` the full ~500 ms. A competing writer that has just
/// created the name (the `create_new`-then-write path) or a filesystem that
/// has just exposed a rename target leaves an mtime within this window, so the
/// retry runs. A file untouched for longer than this cannot still be mid-write
/// by a writer that has been observed doing nothing for that long, so the
/// reader stops immediately.
///
/// 2 s is deliberately generous: mtime granularity on FAT/NTFS is coarse
/// (2 s in the worst FAT case) and a container clock can lag, so a tighter
/// window would misclassify a real transient on exactly the filesystems this
/// guard exists for. The cost of being generous is only that an empty file
/// created less than 2 s ago pays the retry once; the cost of being tight is
/// the data-loss bug this whole function prevents.
pub(crate) const TRANSIENT_EMPTY_MTIME_GRACE: std::time::Duration =
    std::time::Duration::from_secs(2);

/// [`load_entries_from_file`] with a bounded retry while the file is observed
/// as ZERO BYTES.
///
/// INVARIANT: an empty published session file is not a state pir's writer can
/// produce — a rewrite publishes by renaming a fully flushed temp file, and the
/// first-write path takes `create_new` and writes the header immediately. A
/// reader can still catch a zero-length name transiently: (a) a competing host
/// on the `create_new`-then-write path, and (b) a filesystem/antivirus that
/// exposes the rename target before its bytes. `set_session_file` treats "no
/// entries" as a NEW session and WRITES a header into the path, so believing
/// such a transient would replace the other writer's transcript. The retry is
/// bounded, so a genuinely empty file (the documented `open`/`--session`
/// empty-file case) simply pays the delay once and is initialized exactly as
/// before.
///
/// A NON-EMPTY file that yields no parseable entry is NOT retried: that is
/// invalid data, and the caller must report it without rewriting the file.
pub(crate) fn load_entries_retrying_transient_empties(
    path: &Path,
) -> crate::Result<LoadedSessionFile> {
    let mut loaded = load_entries_from_file(path)?;
    for attempt in 1..=EMPTY_SESSION_READ_ATTEMPTS {
        if loaded.parsed.iter().any(|entry| entry.is_some())
            || attempt == EMPTY_SESSION_READ_ATTEMPTS
        {
            return Ok(loaded);
        }
        // Bytes AFTER an empty read mean the read raced a writer: re-read
        // instead of judging the file from the stale empty parse (the caller's
        // "non-empty but unparseable is invalid data" branch must see a
        // CURRENT read).
        if std::fs::metadata(path).is_ok_and(|meta| meta.len() > 0) {
            return load_entries_from_file(path);
        }
        // Only a file that still looks ACTIVE is worth waiting for. Without
        // this check a genuinely empty session file pays the whole budget
        // (measured: 596 ms), which is a 12x regression on the documented
        // empty-file `open`. `metadata` errors fall through to the retry: an
        // unreadable path is not evidence that the file is settled.
        if !looks_like_a_write_in_progress(path) {
            return Ok(loaded);
        }
        std::thread::sleep(EMPTY_SESSION_READ_DELAY);
        loaded = load_entries_from_file(path)?;
    }
    Ok(loaded)
}

/// Whether a zero-byte session file was modified recently enough that a
/// competing writer could still be filling it.
///
/// `false` means the file has been sitting at zero bytes for longer than
/// [`TRANSIENT_EMPTY_MTIME_GRACE`], which no mid-write path produces; the
/// caller then treats it as the documented empty session instead of waiting
/// out the full retry budget.
///
/// A missing/unreadable mtime returns `true` (keep retrying): the whole point
/// of the retry is to not misjudge a file it cannot observe, and the retry is
/// still bounded, so the failure mode stays "one bounded delay", never a hang.
pub(crate) fn looks_like_a_write_in_progress(path: &Path) -> bool {
    let Ok(modified) = std::fs::metadata(path).and_then(|meta| meta.modified()) else {
        return true;
    };
    match std::time::SystemTime::now().duration_since(modified) {
        // A future mtime (clock skew, a container sharing the host volume)
        // is not evidence of inactivity.
        Ok(age) => age <= TRANSIENT_EMPTY_MTIME_GRACE,
        Err(_) => true,
    }
}

/// Read and validate only the first parseable line of a session file
/// (bounded, upstream `readSessionHeader`). Returns `Ok(None)` when the file
/// has no session header; I/O errors and the scan limit surface as `Err`.
///
/// MEMORY SHAPE: a header is ONE short line, so the read buffer follows the
/// listing ladder (8 KiB / 64 KiB / 1 MiB by file size) instead of a flat
/// 1 MiB. The old shape allocated a full MiB before reading ~100 bytes, on
/// every open and every discovery probe (hundreds of files in a session dir).
pub(crate) fn read_session_header_bounded(path: &Path) -> crate::Result<Option<SessionHeader>> {
    let buffer_size = std::fs::metadata(path)
        .map(|metadata| listing_read_buffer_size(metadata.len()))
        .unwrap_or(8 * 1024);
    let mut reader = std::io::BufReader::with_capacity(buffer_size, std::fs::File::open(path)?);
    read_session_header_from_reader(&mut reader)
}

/// The bounded header scan shared by [`read_session_header_bounded`] and the
/// one-pass listing read: consume lines until the first *parseable* entry,
/// which must be the session header. The reader is left positioned right
/// after that line, so a caller can continue streaming the same file without
/// a second open.
pub(crate) fn read_session_header_from_reader(
    reader: &mut impl std::io::BufRead,
) -> crate::Result<Option<SessionHeader>> {
    use std::io::{BufRead as _, Read as _};

    let mut scanned = 0u64;
    let mut line = Vec::new();
    loop {
        line.clear();
        let remaining = SESSION_HEADER_SCAN_BYTES.saturating_sub(scanned);
        if remaining == 0 {
            // The scan budget is exhausted; a byte beyond it means the header
            // is not bounded by the limit.
            if !reader.fill_buf()?.is_empty() {
                anyhow::bail!("Session header exceeds {SESSION_HEADER_SCAN_BYTES}-byte scan limit");
            }
            return Ok(None);
        }
        let read = reader
            .by_ref()
            .take(remaining)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(None);
        }
        scanned += read as u64;
        // The limit was reached in the middle of a line and the file goes on:
        // the header scan is unbounded.
        if line.last() != Some(&b'\n')
            && scanned == SESSION_HEADER_SCAN_BYTES
            && !reader.fill_buf()?.is_empty()
        {
            anyhow::bail!("Session header exceeds {SESSION_HEADER_SCAN_BYTES}-byte scan limit");
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        let Some(entry) = parse_entry_line(text) else {
            continue;
        };
        return Ok(match entry {
            FileEntry::Session(header) => Some(header),
            _ => None,
        });
    }
}

/// Best-effort header read for discovery: unreadable or oversized files are
/// not sessions and must not prevent other sessions from being found
/// (upstream `readSessionHeaderForDiscovery`).
pub(crate) fn read_session_header_for_discovery(path: &Path) -> Option<SessionHeader> {
    read_session_header_bounded(path).ok().flatten()
}
