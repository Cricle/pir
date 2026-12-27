use super::*;

// ---------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------

/// Lazy handle onto the project's FTS5 database. `with_path` makes tests
/// hermetic; the default resolves the agent-dir path on first use so plugin
/// construction never touches the filesystem or `~/.pi`.
///
/// ## Which project?
///
/// The default path is keyed by the session cwd the host pushes through
/// [`AgentPlugin::on_session_context`](crate::plugins::plugin::AgentPlugin::on_session_context)
/// (via [`Self::set_session_cwd`]), not by the process cwd. Two sessions with
/// different cwds in one process therefore get different databases and
/// cannot purge each other's index. `std::env::current_dir()` remains the
/// fallback for hosts that never push a snapshot.
///
/// The path is memoized on the inputs it was derived from — the effective
/// cwd and the agent-dir base — and re-resolved when EITHER changes (upstream
/// has no equivalent: there each `RemoteExecutionEnv`-like consumer is built
/// once). A long-lived process that changes its agent dir, or a host that
/// pushes the session cwd only after the first DB use, therefore moves to the
/// matching database instead of keeping the first resolution for the process
/// lifetime; the open connection follows the new path (see [`Self::call`]).
pub struct IndexStore {
    explicit_path: Option<PathBuf>,
    /// Base directory override for the default path (hermetic tests: never
    /// write to the real agent dir). `None` = the shared agent dir.
    base_dir: Option<PathBuf>,
    /// Session cwd pushed by the host, preferred over the process cwd.
    session_cwd: Mutex<Option<PathBuf>>,
    /// Session identity written with every chunk (`ctx_search(scope:"session")`).
    scope_session: Mutex<Option<String>>,
    /// Worktree root written with every chunk (`ctx_search(scope:"worktree")`).
    scope_worktree: Mutex<Option<String>>,
    /// Last resolved default path plus the `(cwd, base)` it came from.
    /// Single-entry on purpose: bounded, and the previous path is simply
    /// dropped when the inputs change.
    resolved: Mutex<Option<ResolvedPath>>,
    /// The open connection and the path it was opened on, so a resolved-path
    /// change reopens against the new database instead of silently keeping
    /// the old one.
    connection: Mutex<Option<OpenConnection>>,
    /// Per-session retention limits enforced on every write. Process
    /// constant in production; tests and embedders may lower them through
    /// [`Self::with_retention_limits`].
    limits: RetentionLimits,
}

/// One memoized default-path resolution.
pub(super) struct ResolvedPath {
    /// The effective cwd (session push or process cwd), canonicalized.
    pub(super) cwd: PathBuf,
    /// The agent-dir base the path was rooted at.
    pub(super) base: PathBuf,
    pub(super) path: PathBuf,
}

pub(super) struct OpenConnection {
    pub(super) path: PathBuf,
    pub(super) connection: Connection,
}

impl IndexStore {
    /// A store at the project's default agent-dir path (resolved lazily).
    pub fn project_default() -> Self {
        Self::default_at(None)
    }

    /// A default-path store whose agent-dir base is overridden (hermetic
    /// tests and embedders that must not touch `~/.pi`).
    pub fn with_base_dir(base: PathBuf) -> Self {
        Self::default_at(Some(base))
    }

    pub(super) fn default_at(base_dir: Option<PathBuf>) -> Self {
        Self {
            explicit_path: None,
            base_dir,
            session_cwd: Mutex::new(None),
            scope_session: Mutex::new(None),
            scope_worktree: Mutex::new(None),
            resolved: Mutex::new(None),
            connection: Mutex::new(None),
            limits: RetentionLimits::defaults(),
        }
    }

    /// A store at an explicit path (hermetic tests, embedders).
    pub fn with_path(path: PathBuf) -> Self {
        Self {
            explicit_path: Some(path),
            base_dir: None,
            session_cwd: Mutex::new(None),
            scope_session: Mutex::new(None),
            scope_worktree: Mutex::new(None),
            resolved: Mutex::new(None),
            connection: Mutex::new(None),
            limits: RetentionLimits::defaults(),
        }
    }

    /// Override the per-session retention limits (tests exercising eviction
    /// without writing megabytes). Must be called before the first write.
    #[doc(hidden)]
    pub fn with_retention_limits(mut self, limits: RetentionLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The active retention limits.
    pub fn retention_limits(&self) -> &RetentionLimits {
        &self.limits
    }

    /// Record the session identity + worktree written with every chunk. The
    /// plugin calls this from `on_session_context` and from each tool's
    /// working directory, so a doc that carries no explicit scope still lands
    /// in the right visibility bucket.
    pub fn set_scope(&self, session_id: Option<String>, worktree: Option<String>) {
        if let Ok(mut guard) = self.scope_session.lock() {
            if let Some(session_id) = session_id {
                *guard = Some(session_id);
            }
        }
        if let Some(worktree) = worktree {
            *self
                .scope_worktree
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(worktree);
        }
    }

    pub(super) fn scope_defaults(&self) -> (String, String) {
        let session = self
            .scope_session
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_default();
        let worktree = self
            .scope_worktree
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_default();
        (session, worktree)
    }

    /// Record the host-pushed session cwd (from
    /// `AgentPlugin::on_session_context`). Only the default-path resolution
    /// uses it; an explicit `with_path` is unaffected.
    pub fn set_session_cwd(&self, cwd: PathBuf) {
        let mut guard = match self.session_cwd.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(cwd);
    }

    /// The database path (resolved without opening the DB).
    pub fn path(&self) -> PathBuf {
        if let Some(path) = &self.explicit_path {
            return path.clone();
        }
        let pushed = self
            .session_cwd
            .lock()
            .map_err(|poisoned| poisoned.into_inner())
            .ok()
            .and_then(|guard| guard.clone());
        let cwd = pushed
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        let base = match &self.base_dir {
            Some(base) => base.clone(),
            None => crate::coding_agent::context::agent_dir(),
        };
        let mut resolved = match self.resolved.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(entry) = resolved.as_ref() {
            if entry.cwd == cwd && entry.base == base {
                return entry.path.clone();
            }
        }
        let path = default_db_path(&cwd, &base);
        *resolved = Some(ResolvedPath {
            cwd,
            base,
            path: path.clone(),
        });
        path
    }

    /// Close the connection (plugin shutdown): checkpoint the WAL and drop
    /// the handle so SQLite releases the database cleanly. Idempotent and
    /// best effort — a poisoned lock or a failed checkpoint must not fail
    /// teardown. A later [`Self::call`] reopens lazily.
    pub fn close(&self) {
        let connection = match self.connection.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(open) = connection {
            let _ = open
                .connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }

    /// Whether a connection is currently open (shutdown test seam).
    pub fn is_open(&self) -> bool {
        match self.connection.lock() {
            Ok(guard) => guard.is_some(),
            Err(poisoned) => poisoned.into_inner().is_some(),
        }
    }

    /// Run `f` against the single connection on the blocking pool. The
    /// connection opens (and the schema initializes) on first use, and
    /// reopens when the resolved path changed since it was opened (agent-dir
    /// or session-cwd change).
    pub async fn call<T, F>(self: &Arc<Self>, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || -> anyhow::Result<T> {
            let mut guard = store
                .connection
                .lock()
                .map_err(|_| anyhow!("context-mode index: database lock poisoned"))?;
            // Resolve AFTER taking the connection lock: a session-cwd/agent-dir
            // change that lands while we were waiting must not leave the
            // connection opened on the superseded path (the next `call` would
            // otherwise reopen once more). Lock order is connection ->
            // resolved/session-cwd; `path()` alone never takes the connection
            // lock, so this cannot deadlock.
            let path = store.path();
            let reopen = guard.as_ref().is_none_or(|open| open.path != path);
            if reopen {
                if let Some(open) = guard.take() {
                    let _ = open
                        .connection
                        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                }
                *guard = Some(OpenConnection {
                    path: path.clone(),
                    connection: Self::open_connection_at(&path)?,
                });
            }
            let open = guard
                .as_mut()
                .ok_or_else(|| anyhow!("context-mode index: connection disappeared"))?;
            f(&mut open.connection).map_err(|error| anyhow!("context-mode index: {error}"))
        })
        .await
        .map_err(|error| anyhow!("context-mode index: blocking task failed: {error}"))?
    }

    /// Open (and initialize) the database at `path`. The path is passed in
    /// rather than re-resolved so the connection always matches the path the
    /// caller resolved and recorded.
    pub(super) fn open_connection_at(path: &Path) -> anyhow::Result<Connection> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create index directory {}", parent.display()))?;
        }
        let connection = Connection::open(path)
            .with_context(|| format!("open context-mode index {}", path.display()))?;
        // WAL: a reader never blocks the writer; synchronous=NORMAL is the
        // standard WAL durability/latency trade-off for a rebuildable index.
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;\
             PRAGMA synchronous = NORMAL;\
             PRAGMA busy_timeout = 5000;",
        )?;
        init_schema(&connection)?;
        Ok(connection)
    }

    /// Insert documents, replacing any previous chunks with the same source
    /// (re-indexing a source updates it instead of duplicating it).
    ///
    /// Retention is enforced per write: each affected session is trimmed to
    /// its chunk row/byte caps inside the same transaction, so the store can
    /// never grow without bound. `report.evicted_chunks` says how many older
    /// chunks had to go.
    pub async fn index_documents(
        self: &Arc<Self>,
        docs: Vec<IndexDoc>,
    ) -> anyhow::Result<IndexReport> {
        let (default_session, default_worktree) = self.scope_defaults();
        let limits = self.limits.clone();
        self.call(move |connection| {
            let transaction = connection.transaction()?;
            let mut report = IndexReport {
                files: docs.len(),
                chunks: 0,
                sources: Vec::new(),
                evicted_chunks: 0,
            };
            let mut sessions: Vec<String> = Vec::new();
            for doc in &docs {
                let inserted =
                    replace_source(&transaction, doc, &default_session, &default_worktree)?;
                report.chunks += inserted;
                // The chunk row's session column is the doc's own id when it
                // has one, else the store's current scope. An empty id is its
                // own bucket: unscoped chunks are trimmed too, so a host that
                // never pushes a session id cannot grow the store unbounded.
                let session = if doc.session_id.is_empty() {
                    default_session.as_str()
                } else {
                    doc.session_id.as_str()
                };
                if !sessions.iter().any(|known| known == session) {
                    sessions.push(session.to_owned());
                }
                if let Some(existing) = report
                    .sources
                    .iter_mut()
                    .find(|summary| summary.source == doc.source)
                {
                    existing.chunks += inserted;
                } else {
                    report.sources.push(SourceSummary {
                        source: doc.source.clone(),
                        content_type: doc.content_type.clone(),
                        chunks: inserted,
                    });
                }
            }
            for session in &sessions {
                report.evicted_chunks += trim_session_chunks(&transaction, session, &limits)?;
            }
            trim_fetch_cache(&transaction, &limits)?;
            transaction.commit()?;
            Ok(report)
        })
        .await
    }

    /// Run all queries in one call. `Ok(None)` means the knowledge base is
    /// empty (the caller turns that into the "index first" error).
    pub async fn search(
        self: &Arc<Self>,
        queries: Vec<String>,
        source: Option<String>,
        content_type: Option<String>,
        limit: usize,
    ) -> anyhow::Result<Option<SearchResponse>> {
        let limit = limit.clamp(1, MAX_SEARCH_LIMIT) as i64;
        self.call(move |connection| {
            // Existence check, not COUNT(*): the search path must never scan
            // the chunks table; one index probe answers "is the base empty?".
            let has_any: Option<i64> = connection
                .query_row("SELECT 1 FROM chunks LIMIT 1", [], |row| row.get(0))
                .optional()?;
            if has_any.is_none() {
                return Ok(None);
            }
            let mut statement = connection.prepare_cached(SEARCH_SQL)?;
            let mut response = SearchResponse {
                queries: Vec::with_capacity(queries.len()),
            };
            // Chunk ids are deduplicated across every query in this call, so
            // one section never occupies two result slots.
            let mut seen: HashSet<i64> = HashSet::new();
            for query in &queries {
                let Some((expression, terms, non_ascii)) = build_match_expression(query) else {
                    response.queries.push(QueryResult {
                        query: query.clone(),
                        results: Vec::new(),
                    });
                    continue;
                };
                let mut rows = statement.query(params![
                    expression,
                    source.as_deref(),
                    content_type.as_deref(),
                    limit
                ])?;
                let mut results = Vec::new();
                while let Some(row) = rows.next()? {
                    let id: i64 = row.get(0)?;
                    if !seen.insert(id) {
                        continue;
                    }
                    let content: String = row.get(6)?;
                    let indexed_at: i64 = row.get(7)?;
                    let rank: f64 = row.get(8)?;
                    let (line_start, line_end): (i64, i64) = (row.get(4)?, row.get(5)?);
                    results.push(SearchHit {
                        id,
                        title: row.get(1)?,
                        source: row.get(2)?,
                        content_type: row.get(3)?,
                        snippet: make_snippet(&content, &terms, SNIPPET_CHARS),
                        line_start,
                        line_end,
                        indexed_at,
                        // FTS5 bm25() is smaller-is-better and negative for
                        // matches; flip it so higher is better for the model.
                        score: -rank,
                    });
                }
                // CJK and other non-ASCII queries often cannot match the FTS
                // token stream at all (`unicode61` folds contiguous CJK runs
                // into one token), so an empty FTS result is not evidence of
                // absence. Fall back to a bounded LIKE scan; tokens that DO
                // match FTS keep their bm25 ranking untouched.
                if results.is_empty() && non_ascii {
                    for mut hit in like_fallback_search(
                        connection,
                        &terms,
                        source.as_deref(),
                        content_type.as_deref(),
                        limit,
                    )? {
                        if !seen.insert(hit.id) {
                            continue;
                        }
                        // Fetch the content for snippet computation; the
                        // fallback scan keeps it out of the row projection to
                        // avoid dragging every candidate's body through the
                        // ranking pass.
                        let content: Option<String> = connection
                            .query_row(
                                "SELECT content FROM chunks WHERE id = ?1",
                                params![hit.id],
                                |row| row.get(0),
                            )
                            .optional()?;
                        if let Some(content) = content.as_deref() {
                            fill_snippet(&mut hit, content, &terms);
                        }
                        results.push(hit);
                    }
                }
                response.queries.push(QueryResult {
                    query: query.clone(),
                    results,
                });
            }
            Ok(Some(response))
        })
        .await
    }

    /// Scoped search (upstream `ctx_search`): `session`/`worktree`/`project`
    /// visibility, `offset` paging, `timeline` ordering and the project-scope
    /// BM25 + recency reciprocal-rank fusion.
    pub async fn search_scoped(
        self: &Arc<Self>,
        request: ScopedSearch,
    ) -> anyhow::Result<Option<SearchResponse>> {
        let limit = request.limit.clamp(1, MAX_SEARCH_LIMIT);
        self.call(move |connection| {
            let has_any: Option<i64> = connection
                .query_row("SELECT 1 FROM chunks LIMIT 1", [], |row| row.get(0))
                .optional()?;
            if has_any.is_none() {
                return Ok(None);
            }
            let scope = request.scope.as_str();
            let session = request.session_id.as_deref().unwrap_or("");
            let worktree = request.worktree.as_deref().unwrap_or("");

            let mut response = SearchResponse {
                queries: Vec::with_capacity(request.queries.len()),
            };
            let mut seen: HashSet<i64> = HashSet::new();

            if request.sort == SearchSort::Timeline {
                // One time-ordered page for the whole call; queries only shape
                // the snippet window.
                let terms = request
                    .queries
                    .first()
                    .and_then(|query| build_match_expression(query))
                    .map(|(_, terms, _)| terms)
                    .unwrap_or_default();
                let mut hits =
                    timeline_page(connection, &request, scope, session, worktree, &terms)?;
                let first = request.queries.first().cloned().unwrap_or_default();
                response.queries.push(QueryResult {
                    query: first,
                    results: std::mem::take(&mut hits),
                });
                for query in request.queries.iter().skip(1) {
                    response.queries.push(QueryResult {
                        query: query.clone(),
                        results: Vec::new(),
                    });
                }
                return Ok(Some(response));
            }

            let fused = request.scope == SearchScope::Project;
            for query in &request.queries {
                let Some((expression, terms, non_ascii)) = build_match_expression(query) else {
                    response.queries.push(QueryResult {
                        query: query.clone(),
                        results: Vec::new(),
                    });
                    continue;
                };
                let mut results = if fused {
                    rrf_project(
                        connection,
                        &request,
                        scope,
                        session,
                        worktree,
                        &expression,
                        &terms,
                    )?
                } else {
                    scoped_relevance(
                        connection,
                        &request,
                        scope,
                        session,
                        worktree,
                        &expression,
                        &terms,
                        limit,
                    )?
                };
                if results.is_empty() && non_ascii {
                    // CJK/non-ASCII terms often cannot match the FTS token
                    // stream; fall back to a bounded LIKE scan in the same
                    // scope (the legacy path's behaviour).
                    for mut hit in like_fallback_search_scoped(
                        connection, &terms, &request, scope, session, worktree, limit,
                    )? {
                        if let Some(content) = connection
                            .query_row(
                                "SELECT content FROM chunks WHERE id = ?1",
                                params![hit.id],
                                |row| row.get::<_, String>(0),
                            )
                            .optional()?
                        {
                            fill_snippet(&mut hit, &content, &terms);
                        }
                        results.push(hit);
                    }
                }
                results.retain(|hit| seen.insert(hit.id));
                response.queries.push(QueryResult {
                    query: query.clone(),
                    results,
                });
            }
            Ok(Some(response))
        })
        .await
    }

    /// Append one journal row (upstream `events`): the raw material
    /// `ctx_resume` renders after a compaction.
    ///
    /// The row is written inside a transaction that then enforces this
    /// session's retention limits (TTL, row cap, byte cap), so a session can
    /// never grow the database without bound. Evicted rows are reported
    /// through [`Self::retention`] and `ctx_doctor`.
    pub async fn append_event(self: &Arc<Self>, event: JournalInput) -> anyhow::Result<i64> {
        let limits = self.limits.clone();
        self.call(move |connection| {
            let transaction = connection.transaction()?;
            transaction.execute(
                "INSERT INTO events \
                 (session_id, turn, kind, tool, path, key, ok, exit_code, bytes, body, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    event.session_id,
                    event.turn,
                    event.kind,
                    event.tool,
                    event.path,
                    event.key,
                    i64::from(event.ok),
                    event.exit_code,
                    event.bytes as i64,
                    event.body,
                    pir_ai_types::util::now_ms() as i64,
                ],
            )?;
            let seq = transaction.last_insert_rowid();
            trim_session_journal(&transaction, &event.session_id, &limits)?;
            transaction.commit()?;
            Ok(seq)
        })
        .await
    }

    /// This session's current retention state (plus the active limits).
    /// Read-only and non-creating: an absent database reports zero usage and
    /// is never created (same contract as [`Self::diagnostics`]).
    pub async fn retention(self: &Arc<Self>, session: String) -> anyhow::Result<RetentionReport> {
        let path = self.path();
        if !std::fs::metadata(&path)
            .map(|meta| meta.is_file())
            .unwrap_or(false)
        {
            return Ok(RetentionReport {
                session_id: session,
                journal_rows: 0,
                journal_bytes: 0,
                journal_oldest_secs: 0,
                chunk_rows: 0,
                chunk_bytes: 0,
                over_limit: false,
            });
        }
        let limits = self.limits.clone();
        self.call(move |connection| read_retention(connection, &session, &limits))
            .await
    }

    /// This session's journal rows in sequence order (optionally only the last
    /// `limit`; `None` = all).
    pub async fn session_events(
        self: &Arc<Self>,
        session: String,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<JournalEvent>> {
        self.call(move |connection| {
            let sql = if limit.is_some() {
                "SELECT seq, session_id, turn, kind, tool, path, ok, exit_code, bytes, body, created_at \
                 FROM events WHERE session_id = ?1 ORDER BY seq DESC LIMIT ?2"
            } else {
                "SELECT seq, session_id, turn, kind, tool, path, ok, exit_code, bytes, body, created_at \
                 FROM events WHERE session_id = ?1 ORDER BY seq ASC"
            };
            let mut statement = connection.prepare(sql)?;
            let mut events = Vec::new();
            let mut rows = match limit {
                Some(limit) => statement.query(params![session, limit as i64])?,
                None => statement.query(params![session])?,
            };
            while let Some(row) = rows.next()? {
                events.push(JournalEvent {
                    seq: row.get(0)?,
                    session_id: row.get(1)?,
                    turn: row.get(2)?,
                    kind: row.get(3)?,
                    tool: row.get(4)?,
                    path: row.get(5)?,
                    ok: row.get::<_, i64>(6)? != 0,
                    exit_code: row.get(7)?,
                    bytes: row.get::<_, i64>(8)?.max(0) as usize,
                    body: row.get(9)?,
                    created_at: row.get(10)?,
                });
            }
            // A tail read comes back newest-first; callers want sequence order.
            if limit.is_some() {
                events.reverse();
            }
            Ok(events)
        })
        .await
    }

    /// Journal totals for one session, or the whole project when `session`
    /// is `None` (upstream `ctx_stats` session/project/all-time rows).
    pub async fn event_usage(
        self: &Arc<Self>,
        session: Option<String>,
    ) -> anyhow::Result<EventUsage> {
        self.call(move |connection| {
            let (totals_sql, kinds_sql) = if session.is_some() {
                (
                    "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM events WHERE session_id = ?1",
                    "SELECT kind, COUNT(*), COALESCE(SUM(bytes), 0) FROM events \
                     WHERE session_id = ?1 GROUP BY kind ORDER BY 3 DESC, 1",
                )
            } else {
                (
                    "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM events",
                    "SELECT kind, COUNT(*), COALESCE(SUM(bytes), 0) FROM events \
                     GROUP BY kind ORDER BY 3 DESC, 1",
                )
            };
            let (calls, bytes) = match session.as_deref() {
                Some(session) => connection.query_row(totals_sql, [session], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })?,
                None => connection.query_row(totals_sql, [], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })?,
            };
            let mut statement = connection.prepare(kinds_sql)?;
            let mut rows = match session.as_deref() {
                Some(session) => statement.query([session])?,
                None => statement.query([])?,
            };
            let mut by_kind = Vec::new();
            while let Some(row) = rows.next()? {
                by_kind.push(EventKindUsage {
                    kind: row.get(0)?,
                    calls: row.get(1)?,
                    bytes: row.get(2)?,
                });
            }
            Ok(EventUsage {
                calls,
                bytes,
                by_kind,
            })
        })
        .await
    }

    /// One journal row by sequence (nil when absent).
    pub async fn event_by_seq(self: &Arc<Self>, seq: i64) -> anyhow::Result<Option<JournalEvent>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT seq, session_id, turn, kind, tool, path, ok, exit_code, bytes, body, created_at \
                     FROM events WHERE seq = ?1",
                    params![seq],
                    |row| {
                        Ok(JournalEvent {
                            seq: row.get(0)?,
                            session_id: row.get(1)?,
                            turn: row.get(2)?,
                            kind: row.get(3)?,
                            tool: row.get(4)?,
                            path: row.get(5)?,
                            ok: row.get::<_, i64>(6)? != 0,
                            exit_code: row.get(7)?,
                            bytes: row.get::<_, i64>(8)?.max(0) as usize,
                            body: row.get(9)?,
                            created_at: row.get(10)?,
                        })
                    },
                )
                .optional()
        })
        .await
    }

    /// Knowledge-base counters + per-source chunk counts.
    pub async fn stats(self: &Arc<Self>) -> anyhow::Result<DbStats> {
        let (chunks, source_list) = self
            .call(|connection| {
                let chunks: i64 =
                    connection.query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))?;
                let mut statement = connection.prepare_cached(
                    "SELECT source, content_type, COUNT(*) FROM chunks \
                     GROUP BY source, content_type ORDER BY source, content_type",
                )?;
                let mut rows = statement.query([])?;
                let mut list = Vec::new();
                while let Some(row) = rows.next()? {
                    let count: i64 = row.get(2)?;
                    list.push(SourceSummary {
                        source: row.get(0)?,
                        content_type: row.get(1)?,
                        chunks: count.max(0) as usize,
                    });
                }
                Ok((chunks.max(0) as usize, list))
            })
            .await?;
        let db_path = self.path();
        let db_size_bytes = std::fs::metadata(&db_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        Ok(DbStats {
            chunks,
            sources: source_list.len(),
            source_list,
            db_path: db_path.to_string_lossy().into_owned(),
            db_size_bytes,
        })
    }

    /// Read-only diagnostics for `ctx_doctor`: path, on-disk size (database
    /// and WAL), FTS5 availability, schema version and chunk/source counts.
    ///
    /// An absent database is NOT created: the method reports
    /// `exists: false` with zero counters (FTS5 availability still comes from
    /// an in-memory probe). An existing database is opened through the normal
    /// lazy path (schema init is idempotent); no chunk data is modified.
    pub async fn diagnostics(self: &Arc<Self>) -> anyhow::Result<IndexDiagnostics> {
        let path = self.path();
        let file_metadata = std::fs::metadata(&path).ok().filter(|meta| meta.is_file());
        let exists = file_metadata.is_some();
        let size_bytes = file_metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
        let wal_path = PathBuf::from(format!("{}-wal", path.to_string_lossy()));
        let wal_bytes = std::fs::metadata(&wal_path)
            .map(|meta| meta.len())
            .unwrap_or(0);

        if !exists {
            // No file permission/creation: probe FTS5 in memory so the report
            // says whether this build could ever serve the knowledge base.
            let fts5_available = tokio::task::spawn_blocking(|| {
                Connection::open_in_memory()
                    .map(|connection| fts5_available(&connection))
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            return Ok(IndexDiagnostics {
                path: path.to_string_lossy().into_owned(),
                exists: false,
                open: false,
                size_bytes: 0,
                wal_bytes: 0,
                fts5_available,
                schema_version: 0,
                chunks: 0,
                sources: 0,
            });
        }

        let (fts5_available, schema_version, chunks, sources) =
            self.call(|connection| read_diagnostics(connection)).await?;
        Ok(IndexDiagnostics {
            path: path.to_string_lossy().into_owned(),
            exists,
            open: self.is_open(),
            size_bytes,
            wal_bytes,
            fts5_available,
            schema_version,
            chunks,
            sources,
        })
    }

    /// Delete every journal row of `session` (upstream `ctx_purge({session})`)
    /// and return the number of events removed. Chunks written by the session
    /// stay addressable through `source`, matching upstream's split between
    /// the event journal and the content store.
    pub async fn purge_session(self: &Arc<Self>, session: String) -> anyhow::Result<usize> {
        self.call(move |connection| {
            let removed = connection.execute(
                "DELETE FROM events WHERE session_id = ?1",
                [session.as_str()],
            )?;
            Ok(removed)
        })
        .await
    }

    /// Delete the whole project knowledge base: chunks, FTS rows, sources,
    /// fetch cache and the event journal. Returns `(chunks, events)`.
    pub async fn purge_project(self: &Arc<Self>) -> anyhow::Result<(usize, usize)> {
        self.call(move |connection| {
            let transaction = connection.transaction()?;
            let chunks: i64 =
                transaction.query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))?;
            let events: i64 =
                transaction.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))?;
            transaction.execute("DELETE FROM chunks_fts", [])?;
            transaction.execute("DELETE FROM chunks", [])?;
            transaction.execute("DELETE FROM fetch_cache", [])?;
            transaction.execute("DELETE FROM events", [])?;
            transaction.commit()?;
            Ok((chunks.max(0) as usize, events.max(0) as usize))
        })
        .await
    }

    /// Delete every chunk (or every chunk of `source`) and return the row
    /// count that was removed. The fetch cache is cleared too, so a later
    /// re-fetch actually re-reads the URL.
    pub async fn purge(self: &Arc<Self>, source: Option<String>) -> anyhow::Result<usize> {
        self.call(move |connection| {
            let transaction = connection.transaction()?;
            let deleted: i64 = match source.as_deref() {
                Some(source) => transaction.query_row(
                    "SELECT COUNT(*) FROM chunks WHERE source = ?1",
                    [source],
                    |row| row.get(0),
                )?,
                None => {
                    transaction.query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))?
                }
            };
            match source.as_deref() {
                Some(source) => {
                    transaction.execute(
                        "DELETE FROM chunks_fts WHERE rowid IN \
                         (SELECT id FROM chunks WHERE source = ?1)",
                        [source],
                    )?;
                    transaction.execute("DELETE FROM chunks WHERE source = ?1", [source])?;
                    transaction.execute("DELETE FROM fetch_cache WHERE source = ?1", [source])?;
                }
                None => {
                    transaction.execute("DELETE FROM chunks_fts", [])?;
                    transaction.execute("DELETE FROM chunks", [])?;
                    transaction.execute("DELETE FROM fetch_cache", [])?;
                }
            }
            transaction.commit()?;
            Ok(deleted.max(0) as usize)
        })
        .await
    }

    /// Number of chunks stored for `source`.
    pub async fn source_chunk_count(self: &Arc<Self>, source: String) -> anyhow::Result<usize> {
        self.call(move |connection| {
            let count: i64 = connection.query_row(
                "SELECT COUNT(*) FROM chunks WHERE source = ?1",
                [&source],
                |row| row.get(0),
            )?;
            Ok(count.max(0) as usize)
        })
        .await
    }

    /// A cached fetch younger than `max_age`, if present.
    pub async fn cached_fetch(
        self: &Arc<Self>,
        url: String,
        source: String,
        max_age: Duration,
    ) -> anyhow::Result<Option<CachedFetch>> {
        self.call(move |connection| {
            let row = connection
                .query_row(
                    "SELECT body, content_type, fetched_at FROM fetch_cache \
                     WHERE url = ?1 AND source = ?2",
                    params![url, source],
                    |row| {
                        let body: String = row.get(0)?;
                        let content_type: String = row.get(1)?;
                        let fetched_at: i64 = row.get(2)?;
                        Ok((body, content_type, fetched_at))
                    },
                )
                .optional()?;
            let Some((body, content_type, fetched_at)) = row else {
                return Ok(None);
            };
            let age_ms = pir_ai_types::util::now_ms().saturating_sub(fetched_at.max(0) as u64);
            if age_ms > max_age.as_millis() as u64 {
                return Ok(None);
            }
            Ok(Some(CachedFetch { body, content_type }))
        })
        .await
    }

    /// Store a fetched body for the URL/source cache key.
    pub async fn store_fetch(
        self: &Arc<Self>,
        url: String,
        source: String,
        content_type: String,
        body: String,
    ) -> anyhow::Result<()> {
        self.call(move |connection| {
            connection.execute(
                "INSERT INTO fetch_cache (url, source, fetched_at, content_type, body) \
                 VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT(url, source) DO UPDATE SET \
                   fetched_at = excluded.fetched_at, \
                   content_type = excluded.content_type, \
                   body = excluded.body",
                params![
                    url,
                    source,
                    pir_ai_types::util::now_ms() as i64,
                    content_type,
                    body
                ],
            )?;
            Ok(())
        })
        .await
    }
}
