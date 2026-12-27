use super::*;

// ---------------------------------------------------------------------------
// Retention (per session)
// ---------------------------------------------------------------------------

/// Journal rows and stored BYTES (`body`) currently held for `session`.
///
/// The cap measures the stored body, not the `bytes` metadata column: the
/// column records the tool's original output size, while `body` is what
/// actually occupies the database and the WAL.
///
/// `LENGTH(text)` counts CHARACTERS in SQLite, so a UTF-8 body would count
/// once per code point rather than once per byte. Casting to BLOB measures the
/// encoded bytes, which is what the retention caps are actually bounding.
pub(super) fn journal_usage(
    connection: &Connection,
    session: &str,
) -> rusqlite::Result<(i64, i64)> {
    connection.query_row(
        "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(body AS BLOB))), 0) \
         FROM events WHERE session_id = ?1",
        [session],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

/// Chunk rows and encoded bytes (`title + content`) currently stored for
/// `session` (see [`journal_usage`] for why the BLOB cast is required).
pub(super) fn chunk_usage(connection: &Connection, session: &str) -> rusqlite::Result<(i64, i64)> {
    connection.query_row(
        "SELECT COUNT(*), \
                COALESCE(SUM(LENGTH(CAST(title AS BLOB)) + LENGTH(CAST(content AS BLOB))), 0) \
         FROM chunks WHERE session_id = ?1",
        [session],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

/// Drop a session's journal rows beyond the TTL, the row cap and the byte
/// cap, oldest first. Every query is scoped to `session`, so one session can
/// never evict another session's rows.
pub(super) fn trim_session_journal(
    connection: &Connection,
    session: &str,
    limits: &RetentionLimits,
) -> rusqlite::Result<usize> {
    let now = pir_ai_types::util::now_ms() as i64;
    let oldest = now - (limits.journal_ttl_secs as i64) * 1_000;
    let mut removed = connection.execute(
        "DELETE FROM events WHERE session_id = ?1 AND created_at < ?2",
        params![session, oldest],
    )?;

    let (rows, _) = journal_usage(connection, session)?;
    if rows > limits.journal_max_rows as i64 {
        // Keep exactly the newest `max_rows` rows.
        removed += connection.execute(
            "DELETE FROM events WHERE seq IN \
             (SELECT seq FROM events WHERE session_id = ?1 ORDER BY seq ASC LIMIT ?2)",
            params![session, rows - limits.journal_max_rows as i64],
        )?;
    }

    let (_, stored_bytes) = journal_usage(connection, session)?;
    if stored_bytes > limits.journal_max_bytes as i64 {
        // Newest-first accumulation: the first row that would push the total
        // past the cap is the cutoff (`seq` is append order within a session).
        let mut statement = connection.prepare(
            "SELECT seq, LENGTH(CAST(body AS BLOB)) FROM events \
             WHERE session_id = ?1 ORDER BY seq DESC",
        )?;
        let mut scanned = statement.query([session])?;
        let mut total = 0i64;
        let mut cutoff = None;
        while let Some(row) = scanned.next()? {
            let seq: i64 = row.get(0)?;
            let size: i64 = row.get(1)?;
            if total + size.max(0) > limits.journal_max_bytes as i64 {
                cutoff = Some(seq);
                break;
            }
            total += size.max(0);
        }
        drop(scanned);
        drop(statement);
        if let Some(cutoff) = cutoff {
            removed += connection.execute(
                "DELETE FROM events WHERE session_id = ?1 AND seq <= ?2",
                params![session, cutoff],
            )?;
        }
    }
    Ok(removed)
}

/// Drop a session's oldest chunks until the session is within the row and
/// byte caps. Chunks are ordered by `(indexed_at, id)`, so the newest
/// material always survives.
pub(super) fn trim_session_chunks(
    connection: &Connection,
    session: &str,
    limits: &RetentionLimits,
) -> rusqlite::Result<usize> {
    let (rows, bytes) = chunk_usage(connection, session)?;
    if rows <= limits.chunk_max_rows as i64 && bytes <= limits.chunk_max_bytes as i64 {
        return Ok(0);
    }
    let mut statement = connection.prepare(
        "SELECT LENGTH(CAST(title AS BLOB)) + LENGTH(CAST(content AS BLOB)) FROM chunks \
         WHERE session_id = ?1 ORDER BY indexed_at ASC, id ASC",
    )?;
    let mut scanned = statement.query([session])?;
    let mut rows_left = rows;
    let mut bytes_left = bytes;
    let mut drop_rows = 0i64;
    while let Some(row) = scanned.next()? {
        if rows_left <= limits.chunk_max_rows as i64 && bytes_left <= limits.chunk_max_bytes as i64
        {
            break;
        }
        bytes_left -= row.get::<_, i64>(0)?.max(0);
        rows_left -= 1;
        drop_rows += 1;
    }
    drop(scanned);
    drop(statement);
    if drop_rows == 0 {
        return Ok(0);
    }
    // FTS rows are keyed by chunks.id: delete them first, while the metadata
    // rows still identify the ids. `drop_rows` already counts the chunks that
    // fall outside the caps, so that is the number removed.
    connection.execute(
        "DELETE FROM chunks_fts WHERE rowid IN \
         (SELECT id FROM chunks WHERE session_id = ?1 ORDER BY indexed_at ASC, id ASC LIMIT ?2)",
        params![session, drop_rows],
    )?;
    connection.execute(
        "DELETE FROM chunks WHERE id IN \
         (SELECT id FROM chunks WHERE session_id = ?1 ORDER BY indexed_at ASC, id ASC LIMIT ?2)",
        params![session, drop_rows],
    )?;
    Ok(drop_rows as usize)
}

/// Keep the project-wide fetch cache bounded (oldest `fetched_at` first).
pub(super) fn trim_fetch_cache(
    connection: &Connection,
    limits: &RetentionLimits,
) -> rusqlite::Result<usize> {
    let (rows, bytes): (i64, i64) = connection.query_row(
        "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(body AS BLOB))), 0) FROM fetch_cache",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if rows <= limits.fetch_cache_max_rows as i64 && bytes <= limits.fetch_cache_max_bytes as i64 {
        return Ok(0);
    }
    let mut statement = connection.prepare(
        "SELECT LENGTH(CAST(body AS BLOB)) FROM fetch_cache \
         ORDER BY fetched_at ASC, url ASC, source ASC",
    )?;
    let mut scanned = statement.query([])?;
    let mut rows_left = rows;
    let mut bytes_left = bytes;
    let mut drop_rows = 0i64;
    while let Some(row) = scanned.next()? {
        if rows_left <= limits.fetch_cache_max_rows as i64
            && bytes_left <= limits.fetch_cache_max_bytes as i64
        {
            break;
        }
        bytes_left -= row.get::<_, i64>(0)?.max(0);
        rows_left -= 1;
        drop_rows += 1;
    }
    drop(scanned);
    drop(statement);
    if drop_rows == 0 {
        return Ok(0);
    }
    connection.execute(
        "DELETE FROM fetch_cache WHERE rowid IN \
         (SELECT rowid FROM fetch_cache ORDER BY fetched_at ASC, url ASC, source ASC LIMIT ?1)",
        [drop_rows],
    )
}

/// What a session stores now, and whether that exceeds a limit.
pub(super) fn read_retention(
    connection: &Connection,
    session: &str,
    limits: &RetentionLimits,
) -> rusqlite::Result<RetentionReport> {
    let (journal_rows, journal_bytes) = journal_usage(connection, session)?;
    let (chunk_rows, chunk_bytes) = chunk_usage(connection, session)?;
    let oldest_created: Option<i64> = connection
        .query_row(
            "SELECT MIN(created_at) FROM events WHERE session_id = ?1",
            [session],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let now = pir_ai_types::util::now_ms() as i64;
    let journal_oldest_secs = oldest_created
        .map(|created| (now.saturating_sub(created).max(0) / 1_000) as u64)
        .unwrap_or(0);
    Ok(RetentionReport {
        session_id: session.to_owned(),
        journal_rows: journal_rows.max(0) as usize,
        journal_bytes: journal_bytes.max(0) as u64,
        journal_oldest_secs,
        chunk_rows: chunk_rows.max(0) as usize,
        chunk_bytes: chunk_bytes.max(0) as u64,
        over_limit: journal_rows > limits.journal_max_rows as i64
            || journal_bytes > limits.journal_max_bytes as i64
            || journal_oldest_secs > limits.journal_ttl_secs
            || chunk_rows > limits.chunk_max_rows as i64
            || chunk_bytes > limits.chunk_max_bytes as i64,
    })
}
