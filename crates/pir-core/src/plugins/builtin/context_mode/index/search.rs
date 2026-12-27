use super::*;

// `bm25(fts, 5.0, 1.0)`: a title hit is worth five content hits.
// ---------------------------------------------------------------------------
// Scoped search helpers (session / worktree / project, RRF, timeline)
// ---------------------------------------------------------------------------

/// `(?n = 'project' OR (?n = 'session' AND c.session_id = ?m) OR (?n =
/// 'worktree' AND c.worktree = ?k))` with the caller's parameter indexes.
pub(super) fn scope_predicate(
    scope_index: usize,
    session_index: usize,
    worktree_index: usize,
) -> String {
    // A row written before the scope columns existed (or by a host that never
    // pushed a cwd) has an empty worktree; keep it visible in worktree scope.
    // Session scope stays strict: an unscoped row does not belong to a session.
    format!(
        "(?{scope_index} = 'project' \
          OR (?{scope_index} = 'session' AND c.session_id = ?{session_index}) \
          OR (?{scope_index} = 'worktree' AND (c.worktree = ?{worktree_index} OR c.worktree = '')))"
    )
}

pub(super) fn row_to_hit(row: &rusqlite::Row<'_>, terms: &[String]) -> rusqlite::Result<SearchHit> {
    let content: String = row.get(6)?;
    let indexed_at: i64 = row.get(7)?;
    let rank: f64 = row.get(8)?;
    Ok(SearchHit {
        id: row.get(0)?,
        title: row.get(1)?,
        source: row.get(2)?,
        content_type: row.get(3)?,
        snippet: make_snippet(&content, terms, SNIPPET_CHARS),
        line_start: row.get(4)?,
        line_end: row.get(5)?,
        indexed_at,
        // BM25 is smaller-is-better; flip it so higher is better.
        score: -rank,
    })
}

// The positional SQL bindings (scope/session/worktree/limit/offset) stay
// separate so this hot path does not allocate a request struct per query.
#[allow(clippy::too_many_arguments)]
pub(super) fn scoped_relevance(
    connection: &Connection,
    request: &ScopedSearch,
    scope: &str,
    session: &str,
    worktree: &str,
    expression: &str,
    terms: &[String],
    limit: usize,
) -> rusqlite::Result<Vec<SearchHit>> {
    let sql = format!(
        "SELECT c.id, c.title, c.source, c.content_type, c.line_start, c.line_end, c.content, \
                c.indexed_at, bm25(chunks_fts, 5.0, 1.0) AS rank \
         FROM chunks_fts \
         JOIN chunks c ON c.id = chunks_fts.rowid \
         WHERE chunks_fts MATCH ?1 \
           AND (?2 IS NULL OR c.source = ?2) \
           AND (?3 IS NULL OR LOWER(c.content_type) = ?3) \
           AND {} \
         ORDER BY rank \
         LIMIT ?7 OFFSET ?8",
        scope_predicate(4, 5, 6)
    );
    let mut statement = connection.prepare_cached(&sql)?;
    let mut rows = statement.query(params![
        expression,
        request.source.as_deref(),
        request.content_type.as_deref(),
        scope,
        session,
        worktree,
        limit as i64,
        request.offset as i64,
    ])?;
    let mut hits = Vec::new();
    while let Some(row) = rows.next()? {
        hits.push(row_to_hit(row, terms)?);
    }
    Ok(hits)
}

/// Recency-ordered candidates (project-scope RRF side channel).
pub(super) fn recent_candidates(
    connection: &Connection,
    request: &ScopedSearch,
    scope: &str,
    session: &str,
    worktree: &str,
    terms: &[String],
    limit: usize,
) -> rusqlite::Result<Vec<SearchHit>> {
    let sql = format!(
        "SELECT c.id, c.title, c.source, c.content_type, c.line_start, c.line_end, c.content, \
                c.indexed_at, -CAST(c.indexed_at AS REAL) AS rank \
         FROM chunks c \
         WHERE (?1 IS NULL OR c.source = ?1) \
           AND (?2 IS NULL OR LOWER(c.content_type) = ?2) \
           AND {} \
         ORDER BY c.indexed_at DESC, c.id DESC \
         LIMIT ?6",
        scope_predicate(3, 4, 5)
    );
    let mut statement = connection.prepare_cached(&sql)?;
    let mut rows = statement.query(params![
        request.source.as_deref(),
        request.content_type.as_deref(),
        scope,
        session,
        worktree,
        limit as i64,
    ])?;
    let mut hits = Vec::new();
    while let Some(row) = rows.next()? {
        hits.push(row_to_hit(row, terms)?);
    }
    Ok(hits)
}

/// Reciprocal Rank Fusion of BM25 and recency (k = 60, the standard constant).
pub(super) fn rrf_project(
    connection: &Connection,
    request: &ScopedSearch,
    scope: &str,
    session: &str,
    worktree: &str,
    expression: &str,
    terms: &[String],
) -> rusqlite::Result<Vec<SearchHit>> {
    const RRF_K: f64 = 60.0;
    let pool = request.limit.saturating_mul(4).max(request.limit);
    let lexical = scoped_relevance(
        connection,
        &ScopedSearch {
            offset: 0,
            ..clone_request(request)
        },
        scope,
        session,
        worktree,
        expression,
        terms,
        pool,
    )?;
    let recent = recent_candidates(connection, request, scope, session, worktree, terms, pool)?;

    let mut fused: HashMap<i64, (f64, SearchHit)> = HashMap::with_capacity(pool * 2);
    for (rank, hit) in lexical.into_iter().enumerate() {
        let score = 1.0 / (RRF_K + (rank + 1) as f64);
        fused.insert(hit.id, (score, hit));
    }
    for (rank, hit) in recent.into_iter().enumerate() {
        let score = 1.0 / (RRF_K + (rank + 1) as f64);
        match fused.get_mut(&hit.id) {
            Some((total, _)) => *total += score,
            None => {
                fused.insert(hit.id, (score, hit));
            }
        }
    }
    let mut ordered: Vec<(f64, SearchHit)> = fused.into_values().collect();
    ordered.sort_by(|left, right| {
        right
            .0
            .total_cmp(&left.0)
            .then_with(|| left.1.id.cmp(&right.1.id))
    });
    Ok(ordered
        .into_iter()
        .skip(request.offset)
        .take(request.limit)
        .map(|(score, mut hit)| {
            hit.score = score;
            hit
        })
        .collect())
}

/// Borrow-friendly clone for a one-off offset override (the struct is small;
/// the query strings are not duplicated because this path runs once).
pub(super) fn clone_request(request: &ScopedSearch) -> ScopedSearch {
    ScopedSearch {
        queries: Vec::new(),
        source: request.source.clone(),
        content_type: request.content_type.clone(),
        limit: request.limit,
        offset: request.offset,
        scope: request.scope,
        sort: request.sort,
        after: request.after,
        session_id: request.session_id.clone(),
        worktree: request.worktree.clone(),
    }
}

pub(super) fn timeline_page(
    connection: &Connection,
    request: &ScopedSearch,
    scope: &str,
    session: &str,
    worktree: &str,
    terms: &[String],
) -> rusqlite::Result<Vec<SearchHit>> {
    let sql = format!(
        "SELECT c.id, c.title, c.source, c.content_type, c.line_start, c.line_end, c.content, \
                c.indexed_at, -CAST(c.indexed_at AS REAL) AS rank \
         FROM chunks c \
         WHERE (?1 IS NULL OR c.source = ?1) \
           AND (?2 IS NULL OR LOWER(c.content_type) = ?2) \
           AND (?3 IS NULL OR c.indexed_at > ?3) \
           AND {} \
         ORDER BY c.indexed_at ASC, c.id ASC \
         LIMIT ?7 OFFSET ?8",
        scope_predicate(4, 5, 6)
    );
    let mut statement = connection.prepare_cached(&sql)?;
    let mut rows = statement.query(params![
        request.source.as_deref(),
        request.content_type.as_deref(),
        request.after,
        scope,
        session,
        worktree,
        request.limit as i64,
        request.offset as i64,
    ])?;
    let mut hits = Vec::new();
    while let Some(row) = rows.next()? {
        hits.push(row_to_hit(row, terms)?);
    }
    Ok(hits)
}

pub(super) fn like_fallback_search_scoped(
    connection: &Connection,
    terms: &[String],
    request: &ScopedSearch,
    scope: &str,
    session: &str,
    worktree: &str,
    limit: usize,
) -> rusqlite::Result<Vec<SearchHit>> {
    let likes = terms
        .iter()
        .map(|term| {
            format!(
                "%{}%",
                term.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        })
        .collect::<Vec<_>>();
    let conditions = terms
        .iter()
        .map(|_| "(c.title LIKE ? ESCAPE '\\' OR c.content LIKE ? ESCAPE '\\')".to_string())
        .collect::<Vec<_>>()
        .join(" OR ");
    let source_index = likes.len() * 2 + 1;
    let type_index = source_index + 1;
    let scope_index = type_index + 1;
    let session_index = scope_index + 1;
    let worktree_index = session_index + 1;
    let sql = format!(
        "SELECT c.id, c.title, c.source, c.content_type, c.line_start, c.line_end, c.content, \
                c.indexed_at, 0.0 AS rank \
         FROM chunks c \
         WHERE ({conditions}) \
           AND (?{source_index} IS NULL OR c.source = ?{source_index}) \
           AND (?{type_index} IS NULL OR LOWER(c.content_type) = ?{type_index}) \
           AND {} \
         LIMIT ?{limit_index}",
        scope_predicate(scope_index, session_index, worktree_index),
        limit_index = worktree_index + 1,
    );
    let mut statement = connection.prepare_cached(&sql)?;
    let mut bindings: Vec<rusqlite::types::Value> = Vec::with_capacity(likes.len() * 2 + 5);
    for like in &likes {
        bindings.push(like.clone().into());
        bindings.push(like.clone().into());
    }
    bindings.push(request.source.clone().into());
    bindings.push(request.content_type.clone().into());
    bindings.push(scope.to_owned().into());
    bindings.push(session.to_owned().into());
    bindings.push(worktree.to_owned().into());
    bindings.push((limit as i64).into());
    let mut rows = statement.query(rusqlite::params_from_iter(bindings.iter()))?;
    let mut hits = Vec::new();
    while let Some(row) = rows.next()? {
        let mut hit = row_to_hit(row, terms)?;
        hit.score = 0.0;
        hits.push(hit);
    }
    Ok(hits)
}

pub(super) const SEARCH_SQL: &str = "\
SELECT c.id, c.title, c.source, c.content_type, c.line_start, c.line_end, c.content, c.indexed_at, \
       bm25(chunks_fts, 5.0, 1.0) AS rank \
FROM chunks_fts \
JOIN chunks c ON c.id = chunks_fts.rowid \
WHERE chunks_fts MATCH ?1 \
  AND (?2 IS NULL OR c.source = ?2) \
  AND (?3 IS NULL OR LOWER(c.content_type) = ?3) \
ORDER BY rank \
LIMIT ?4";

pub(super) fn init_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS chunks (\
             id INTEGER PRIMARY KEY AUTOINCREMENT,\
             source TEXT NOT NULL,\
             content_type TEXT NOT NULL,\
             title TEXT NOT NULL,\
             content TEXT NOT NULL,\
             line_start INTEGER NOT NULL,\
             line_end INTEGER NOT NULL,\
             indexed_at INTEGER NOT NULL,\
             session_id TEXT NOT NULL DEFAULT '',\
             worktree TEXT NOT NULL DEFAULT ''\
         );\
         CREATE INDEX IF NOT EXISTS chunks_source_idx ON chunks(source);\
         CREATE INDEX IF NOT EXISTS chunks_content_type_idx ON chunks(content_type);\
         CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(\
             title, content, tokenize='porter unicode61'\
         );\
         CREATE TABLE IF NOT EXISTS fetch_cache (\
             url TEXT NOT NULL,\
             source TEXT NOT NULL,\
             fetched_at INTEGER NOT NULL,\
             content_type TEXT NOT NULL,\
             body TEXT NOT NULL,\
             PRIMARY KEY (url, source)\
         );\
         CREATE TABLE IF NOT EXISTS events (\
             seq INTEGER PRIMARY KEY AUTOINCREMENT,\
             session_id TEXT NOT NULL,\
             turn INTEGER NOT NULL DEFAULT 0,\
             kind TEXT NOT NULL,\
             tool TEXT NOT NULL,\
             path TEXT,\
             key TEXT,\
             ok INTEGER NOT NULL DEFAULT 1,\
             exit_code INTEGER,\
             bytes INTEGER NOT NULL DEFAULT 0,\
             body TEXT NOT NULL,\
             created_at INTEGER NOT NULL\
         );\
         CREATE INDEX IF NOT EXISTS events_session_idx ON events(session_id, seq);",
    )?;
    // Schema v2: scoped search columns on databases created by v1. SQLite
    // has no `ADD COLUMN IF NOT EXISTS`, so probe the table first.
    for column in ["session_id", "worktree"] {
        if !has_column(connection, "chunks", column)? {
            connection.execute_batch(&format!(
                "ALTER TABLE chunks ADD COLUMN {column} TEXT NOT NULL DEFAULT '';"
            ))?;
        }
    }
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS chunks_scope_idx ON chunks(session_id, worktree);",
    )?;
    // Stamp the schema version into the database header. Existing databases
    // built before versioning read 0 and are migrated by the block above.
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version < SCHEMA_VERSION {
        connection.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    }
    Ok(())
}

/// Whether `table` has `column` (schema migration probe).
pub(super) fn has_column(
    connection: &Connection,
    table: &str,
    column: &str,
) -> rusqlite::Result<bool> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name.eq_ignore_ascii_case(column) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `(fts5_available, schema_version, chunks, sources)`.
pub(super) fn read_diagnostics(
    connection: &Connection,
) -> rusqlite::Result<(bool, i64, usize, usize)> {
    let fts5 = fts5_available(connection);
    let schema_version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let chunks: i64 = connection.query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))?;
    let sources: i64 =
        connection.query_row("SELECT COUNT(DISTINCT source) FROM chunks", [], |row| {
            row.get(0)
        })?;
    Ok((
        fts5,
        schema_version,
        chunks.max(0) as usize,
        sources.max(0) as usize,
    ))
}

/// Whether this SQLite build has FTS5. Checks the compile options first
/// (fast, bundled SQLite reports `ENABLE_FTS5`) and falls back to creating a
/// TEMP virtual table, which touches no file.
pub(super) fn fts5_available(connection: &Connection) -> bool {
    let compiled = connection
        .query_row(
            "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .unwrap_or(false);
    if compiled {
        return true;
    }
    connection
        .execute_batch(
            "CREATE VIRTUAL TABLE temp.ctx_fts5_probe USING fts5(x);\
             DROP TABLE temp.ctx_fts5_probe;",
        )
        .is_ok()
}

pub(super) fn replace_source(
    transaction: &rusqlite::Transaction<'_>,
    doc: &IndexDoc,
    default_session: &str,
    default_worktree: &str,
) -> rusqlite::Result<usize> {
    // Replacement is scoped to (source, session): re-indexing the same label
    // from one session updates that session's rows instead of deleting the
    // other sessions' rows for the same label. The user-facing source label is
    // stored verbatim, so `ctx_search(source:)` keeps working across sessions.
    let session = if doc.session_id.is_empty() {
        default_session
    } else {
        doc.session_id.as_str()
    };
    let worktree = if doc.worktree.is_empty() {
        default_worktree
    } else {
        doc.worktree.as_str()
    };
    // FTS rows are keyed by chunks.id; delete them first while the metadata
    // rows still identify the ids.
    transaction.execute(
        "DELETE FROM chunks_fts WHERE rowid IN \
         (SELECT id FROM chunks WHERE source = ?1 AND session_id = ?2)",
        params![doc.source, session],
    )?;
    transaction.execute(
        "DELETE FROM chunks WHERE source = ?1 AND session_id = ?2",
        params![doc.source, session],
    )?;
    let indexed_at = pir_ai_types::util::now_ms() as i64;
    let mut insert_chunk = transaction.prepare_cached(
        "INSERT INTO chunks \
         (source, content_type, title, content, line_start, line_end, indexed_at, \
          session_id, worktree) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    let mut insert_fts = transaction
        .prepare_cached("INSERT INTO chunks_fts (rowid, title, content) VALUES (?1, ?2, ?3)")?;
    for chunk in &doc.chunks {
        insert_chunk.execute(params![
            doc.source,
            doc.content_type,
            chunk.title,
            chunk.content,
            chunk.line_start as i64,
            chunk.line_end as i64,
            indexed_at,
            session,
            worktree,
        ])?;
        let id = transaction.last_insert_rowid();
        insert_fts.execute(params![id, chunk.title, chunk.content])?;
    }
    Ok(doc.chunks.len())
}
