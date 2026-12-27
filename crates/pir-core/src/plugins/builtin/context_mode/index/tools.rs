use super::*;

// ---------------------------------------------------------------------------
// Tools: ctx_index / ctx_search / ctx_stats / ctx_purge
// ---------------------------------------------------------------------------

use crate::agent::tool_batch::ToolResult;
use crate::agent::tool_execution::{AgentTool, BoxFuture, ToolContext};

/// Resolve a `ctx_index` path against the session cwd and require it to stay
/// inside that cwd after canonicalization (so `..`, absolute paths and
/// symlink/junction escapes are all rejected). Mirrors the resolution in
/// `ctx_execute_file::read_confined_file`.
pub(super) fn resolve_index_path(cwd: &Path, raw: &str) -> Result<PathBuf, String> {
    if Path::new(raw)
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(format!(
            "ctx_index: file access blocked: outside the project root (`{raw}` contains a `..` component)"
        ));
    }
    let cwd = cwd.canonicalize().map_err(|error| {
        format!(
            "ctx_index: cannot resolve the session working directory `{}`: {error}",
            cwd.display()
        )
    })?;
    let candidate = {
        let path = Path::new(raw);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        }
    };
    let resolved = candidate
        .canonicalize()
        .map_err(|error| format!("ctx_index: cannot resolve `{raw}` (it must exist): {error}"))?;
    if !resolved.starts_with(&cwd) {
        return Err(format!(
            "ctx_index: file access blocked: outside the project root; only paths under `{}` are allowed",
            cwd.display()
        ));
    }
    Ok(resolved)
}

/// Build the documents for a `ctx_index` call. Runs on the blocking pool
/// (directory walk + file reads); returns owned docs, never the content.
pub fn documents_for_index(
    cwd: &Path,
    content: Option<String>,
    path: Option<String>,
    source: Option<String>,
    content_type: Option<String>,
) -> Result<Vec<IndexDoc>, String> {
    let content_type = content_type
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().to_ascii_lowercase());
    // Source labels are user-facing keys, and both `ctx_search` and
    // `ctx_purge` trim their source filter before the exact-match SQL. Trim
    // the stored label here too; otherwise `source: " docs "` is indexed
    // verbatim and can never be addressed (or scoped-purged) as `"docs"`.
    let source = source
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    if let Some(content) = content {
        let source = source.unwrap_or_else(|| "inline".to_owned());
        let content_type = content_type.unwrap_or_else(|| "markdown".to_owned());
        return Ok(vec![IndexDoc::from_text(source, content_type, &content)]);
    }
    let Some(path) = path else {
        return Err("ctx_index: provide exactly one of `content` or `path`".to_owned());
    };
    // Same confinement as `ctx_execute_file`: canonicalize the session cwd and
    // the target, reject `..` components and anything that resolves outside
    // the cwd (absolute paths and symlink escapes included). Without this,
    // `ctx_index(path: "~/.ssh/id_rsa")` would be an exfiltration primitive.
    let resolved = resolve_index_path(cwd, &path)?;
    let metadata = std::fs::metadata(&resolved)
        .map_err(|error| format!("ctx_index: cannot stat `{path}`: {error}"))?;

    if metadata.is_dir() {
        let base = source.unwrap_or_else(|| path.trim().trim_end_matches(['/', '\\']).to_owned());
        let files = walk_directory(&resolved)?;
        let mut docs = Vec::with_capacity(files.len());
        for file in files {
            let Ok(bytes) = std::fs::read(&file.path) else {
                continue;
            };
            if bytes.len() as u64 > MAX_INDEX_FILE_BYTES {
                continue;
            }
            let extension = file
                .path
                .extension()
                .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let file_type = content_type
                .clone()
                .unwrap_or_else(|| content_type_for_extension(&extension).to_owned());
            let text = String::from_utf8_lossy(&bytes);
            docs.push(IndexDoc::from_text(
                format!("{base}/{}", file.relative),
                file_type,
                &text,
            ));
        }
        return Ok(docs);
    }

    if !metadata.is_file() {
        return Err(format!(
            "ctx_index: `{path}` is neither a regular file nor a directory"
        ));
    }
    if metadata.len() > MAX_INDEX_FILE_BYTES {
        return Err(format!(
            "ctx_index: `{path}` is {} bytes; the limit is {} MiB",
            metadata.len(),
            MAX_INDEX_FILE_BYTES / (1024 * 1024)
        ));
    }
    // Single-file indexing enforces the same extension allow-list as the
    // directory walk; otherwise any in-cwd binary/credential file could be
    // stored in the searchable database.
    let extension = resolved
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !WALK_EXTENSIONS.contains(&extension.as_str()) {
        return Err(format!(
            "ctx_index: `{path}` has an unsupported file extension; single files must be one of: {}",
            WALK_EXTENSIONS.join(", ")
        ));
    }
    let bytes = std::fs::read(&resolved)
        .map_err(|error| format!("ctx_index: cannot read `{path}`: {error}"))?;
    let content_type =
        content_type.unwrap_or_else(|| content_type_for_extension(&extension).to_owned());
    let source = source.unwrap_or_else(|| path.trim().to_owned());
    let text = String::from_utf8_lossy(&bytes);
    Ok(vec![IndexDoc::from_text(source, content_type, &text)])
}

pub struct CtxIndexTool {
    state: Arc<super::super::ContextModeState>,
}

impl CtxIndexTool {
    pub fn new(state: Arc<super::super::ContextModeState>) -> Self {
        Self { state }
    }
}

impl AgentTool for CtxIndexTool {
    fn name(&self) -> &'static str {
        super::super::CTX_INDEX_TOOL_NAME
    }

    fn description(&self) -> &'static str {
        "Store content in the local FTS5 knowledge base (BM25 with title weighting and porter stemming). Markdown is split by headings with fenced code blocks kept intact; other text is split into ~2 KiB chunks. The raw content stays in storage and is never echoed back. \
Provide exactly one of content, path or url. A path must resolve inside the session working directory (`..`, absolute outside paths and symlink escapes are rejected) and must be a regular file or directory with an allowed text/code extension (md, mdx, txt, json, yaml, yml, ts, tsx, js, jsx, py, rs, go, sh). \
A url is fetched over http/https and converted to readable text (HTML → markdown-ish) before indexing; the raw page is never echoed. \
Directories are walked with bounded defaults (depth 5, 200 files, 4096 entries per directory, 2048 directories, node_modules/.git/dist/build/.next/coverage/.venv/__pycache__ skipped, no symlinks, root .gitignore respected). \
Returns indexing metadata (file/chunk/source counts) and the ctx_search result shape, not the content. Query it later with ctx_search, optionally scoped by source. \
Use this for docs, specs, READMEs and API references you will query across turns. For one-off analysis of logs or command output, use ctx_execute or ctx_execute_file instead so the bytes are not persisted."
    }

    fn prompt_snippet(&self) -> Option<String> {
        Some(
            "Index a file, directory or URL into the local searchable knowledge base instead \
of reading it into context; retrieve sections later with ctx_search"
                .to_owned(),
        )
    }

    fn parameters(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "Text/markdown to index. Provide this OR path OR url."
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to read and index (content never enters context). Provide this OR content OR url."
                },
                "url": {
                    "type": "string",
                    "description": "http/https page to fetch, convert to text and index. Provide this OR content OR path."
                },
                "source": {
                    "type": "string",
                    "description": "Label for the indexed content (e.g. 'react-docs'). Defaults to 'inline' for content and to the path/url otherwise."
                },
                "contentType": {
                    "type": "string",
                    "description": "Content type label used by ctx_search filters: markdown, text, code, json, yaml. Inferred from the extension for paths."
                }
            },
            "additionalProperties": false
        }))
    }

    fn has_external_side_effects(&self) -> bool {
        // Reads files from the cwd and writes the SQLite knowledge base, so
        // approval/permission layers must not treat this as read-only.
        true
    }

    fn run(&self, args: &serde_json::Value, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let state = Arc::clone(&self.state);
        let content = args
            .get("content")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let path = args
            .get("path")
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.trim().is_empty())
            .map(str::to_owned);
        let source = args
            .get("source")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let content_type = args
            .get("contentType")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let url = args
            .get("url")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned);
        let cwd = ctx.cwd.clone();
        let journal_path = path.clone();

        Box::pin(async move {
            let provided = usize::from(content.is_some())
                + usize::from(path.is_some())
                + usize::from(url.is_some());
            if provided != 1 {
                return ToolResult::error(
                    "ctx_index: provide exactly one of `content`, `path` or `url`",
                );
            }
            if let Some(url) = url {
                state.bind_scope(&cwd);
                let page = match super::super::fetch::fetch_page(&url).await {
                    Ok(page) => page,
                    Err(message) => return ToolResult::error(message),
                };
                let is_html = page.content_type.to_ascii_lowercase().contains("html");
                let text = if is_html {
                    super::super::fetch::html_to_text(&page.body)
                } else {
                    page.body
                };
                let label = source.unwrap_or_else(|| url.clone());
                let bytes = text.len();
                let doc = IndexDoc::from_text(
                    label.clone(),
                    if is_html { "markdown" } else { "text" }.to_owned(),
                    &text,
                );
                return match state.index.index_documents(vec![doc]).await {
                    Ok(report) => {
                        state
                            .journal(
                                "index",
                                "ctx_index",
                                Some(url),
                                true,
                                None,
                                bytes,
                                format!(
                                    "fetched + indexed {} chunk(s) from {label}",
                                    report.chunks
                                ),
                            )
                            .await;
                        let value = serde_json::json!({
                            "files": report.files,
                            "chunks": report.chunks,
                            "indexed": report,
                            "queries": [],
                        });
                        ToolResult {
                            content: serde_json::to_string_pretty(&value)
                                .unwrap_or_else(|_| "{}".to_owned()),
                            images: Vec::new(),
                            details: None,
                            structured_content: Some(value),
                            is_error: false,
                            blocked: false,
                            terminate: false,
                        }
                    }
                    Err(error) => ToolResult::error(format!("ctx_index: {error}")),
                };
            }
            let scope_cwd = cwd.clone();
            let built = tokio::task::spawn_blocking(move || {
                documents_for_index(&cwd, content, path, source, content_type)
            })
            .await;
            let docs = match built {
                Ok(Ok(docs)) => docs,
                Ok(Err(message)) => return ToolResult::error(message),
                Err(error) => {
                    return ToolResult::error(format!("ctx_index: indexing task failed: {error}"))
                }
            };
            state.bind_scope(&scope_cwd);
            let label = docs
                .first()
                .map(|doc| doc.source.clone())
                .unwrap_or_else(|| "content".to_owned());
            let bytes: usize = docs
                .iter()
                .flat_map(|doc| doc.chunks.iter())
                .map(|chunk| chunk.content.len())
                .sum();
            // An empty directory is a valid (if useless) index: report zero
            // counts rather than failing.
            match state.index.index_documents(docs).await {
                Ok(report) => {
                    state
                        .journal(
                            "index",
                            "ctx_index",
                            journal_path,
                            true,
                            None,
                            bytes,
                            format!("indexed {} chunk(s) from {label}", report.chunks),
                        )
                        .await;
                    // Counts + the exact ctx_search top-level shape; the
                    // content itself is never echoed. The counts are repeated
                    // at the top level for callers that only look there.
                    let files = report.files;
                    let chunks = report.chunks;
                    let value = serde_json::json!({
                        "files": files,
                        "chunks": chunks,
                        "indexed": report,
                        "queries": [],
                    });
                    ToolResult {
                        content: serde_json::to_string_pretty(&value).unwrap_or_else(|_| {
                            "{\"files\":0,\"chunks\":0,\"indexed\":null,\"queries\":[]}".to_owned()
                        }),
                        images: Vec::new(),
                        details: None,
                        structured_content: Some(value),
                        is_error: false,
                        blocked: false,
                        terminate: false,
                    }
                }
                Err(error) => ToolResult::error(format!("ctx_index: {error}")),
            }
        })
    }
}

pub struct CtxSearchTool {
    state: Arc<super::super::ContextModeState>,
}

impl CtxSearchTool {
    pub fn new(state: Arc<super::super::ContextModeState>) -> Self {
        Self { state }
    }
}

impl AgentTool for CtxSearchTool {
    fn name(&self) -> &'static str {
        super::super::CTX_SEARCH_TOOL_NAME
    }

    fn description(&self) -> &'static str {
        "Search the indexed knowledge base with several queries in one call. Each query returns BM25-ranked sections (title hits weighted 5x, porter stemming so 'caching' matches 'cached') with title, source, a ~500-char snippet and line hints; chunk ids are deduplicated across queries. Default 3 results per query, max 20; at most 32 queries per call, each up to 512 bytes. \
`scope` selects visibility: `session` (this session's writes), `worktree` (the current working tree; default) or `project` (every row in this project's database, ranked by BM25 + recency fusion). \
`offset` pages within a query, `sort:\"timeline\"` returns oldest-first by real time and uses `after` as an epoch-ms cursor. Optional source/contentType filters scope the search. \
The response is the exact shape ctx_index advertises: { queries: [{ query, results: [...] }] }. \
The knowledge base must already contain content — index it first with ctx_index (content, path or url), ctx_fetch_and_index, or a large ctx_execute output with intent. An empty base returns an error telling you to index first. \
Use 2-4 specific technical terms per query and batch related questions here instead of re-reading raw sources; unlike ctx_execute, this searches content stored in previous calls."
    }

    fn prompt_snippet(&self) -> Option<String> {
        Some(
            "Search the indexed knowledge base with several queries in one call and get \
BM25-ranked sections with line hints"
                .to_owned(),
        )
    }

    fn parameters(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "queries": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "One or more search queries, each with specific technical terms. An empty array lists the source/timeline when `source` or `sort:\"timeline\"` is set."
                },
                "query": {
                    "type": "string",
                    "description": "Single-query shorthand; ignored when queries is non-empty."
                },
                "scope": {
                    "type": "string",
                    "enum": ["session", "worktree", "project"],
                    "description": "Visibility: this session, this worktree (default), or the whole project (BM25 + recency RRF)."
                },
                "source": {
                    "type": "string",
                    "description": "Only return chunks whose source label matches exactly."
                },
                "contentType": {
                    "type": "string",
                    "description": "Only return chunks with this content type (markdown, text, code, json, yaml)."
                },
                "limit": {
                    "type": "number",
                    "description": "Results per query. Default 3, clamped to 1..20."
                },
                "offset": {
                    "type": "number",
                    "description": "Skip this many ranked hits (paging)."
                },
                "sort": {
                    "type": "string",
                    "enum": ["relevance", "timeline"],
                    "description": "relevance (default) or timeline (oldest first; `after` is the epoch-ms cursor)."
                },
                "after": {
                    "type": "number",
                    "description": "Timeline cursor: only rows indexed after this epoch-ms timestamp."
                }
            },
            "additionalProperties": false
        }))
    }

    fn has_external_side_effects(&self) -> bool {
        false
    }

    fn run(&self, args: &serde_json::Value, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let state = Arc::clone(&self.state);
        let mut queries = pir_builtin_context_mode::query_list(args, true);
        let source = args
            .get("source")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|source| !source.is_empty())
            .map(str::to_owned);
        let content_type = args
            .get("contentType")
            .and_then(serde_json::Value::as_str)
            .map(|content_type| content_type.trim().to_ascii_lowercase())
            .filter(|content_type| !content_type.is_empty());
        let limit = args
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .map(|limit| (limit as usize).clamp(1, MAX_SEARCH_LIMIT))
            .unwrap_or(DEFAULT_SEARCH_LIMIT);
        let scope = SearchScope::parse(args.get("scope").and_then(serde_json::Value::as_str));
        let mut sort = SearchSort::parse(args.get("sort").and_then(serde_json::Value::as_str));
        let offset = args
            .get("offset")
            .and_then(serde_json::Value::as_u64)
            .map(|offset| offset as usize)
            .unwrap_or(0);
        let after = args
            .get("after")
            .and_then(serde_json::Value::as_i64)
            .filter(|after| *after >= 0);
        // An empty query set is the "list this source / this timeline" form:
        // the scope stays useful, the ordering is by time, and BM25 is skipped.
        if queries.is_empty() && (source.is_some() || sort == SearchSort::Timeline) {
            queries.push(String::new());
            sort = SearchSort::Timeline;
        }
        let worktree = ctx
            .cwd
            .canonicalize()
            .unwrap_or_else(|_| ctx.cwd.clone())
            .to_string_lossy()
            .into_owned();
        let session_id = state.hooks.session_id();

        Box::pin(async move {
            if queries.is_empty() {
                return ToolResult::error(
                    "ctx_search: provide `queries` (an array of strings) or `query` (a single string)",
                );
            }
            if let Err(error) = pir_builtin_context_mode::check_query_limits(&queries) {
                return ToolResult::error(match error {
                    pir_builtin_context_mode::QueryLimitError::TooMany { got } => format!(
                        "ctx_search: at most {MAX_SEARCH_QUERIES} queries are allowed per call (got {got})"
                    ),
                    pir_builtin_context_mode::QueryLimitError::TooLong { index, bytes } => format!(
                        "ctx_search: query #{} is {bytes} bytes; each query is limited to {MAX_QUERY_BYTES} bytes",
                        index + 1
                    ),
                });
            }
            match state
                .index
                .search_scoped(ScopedSearch {
                    queries,
                    source,
                    content_type,
                    limit,
                    offset,
                    scope,
                    sort,
                    after,
                    session_id,
                    worktree: Some(worktree),
                })
                .await
            {
                Ok(Some(response)) => {
                    let value = serde_json::to_value(&response)
                        .unwrap_or(serde_json::Value::Null);
                    ToolResult {
                        content: serde_json::to_string_pretty(&value)
                            .unwrap_or_else(|_| "{\"queries\":[]}".to_owned()),
                        images: Vec::new(),
                        details: None,
                        structured_content: Some(value),
                        is_error: false,
                        blocked: false,
                        terminate: false,
                    }
                }
                Ok(None) => ToolResult::error(
                    "ctx_search: the knowledge base is empty — index content first with ctx_index (content or path), ctx_fetch_and_index, or ctx_execute with intent, then search again",
                ),
                Err(error) => ToolResult::error(format!("ctx_search: {error}")),
            }
        })
    }
}

pub struct CtxStatsTool {
    state: Arc<super::super::ContextModeState>,
}

impl CtxStatsTool {
    pub fn new(state: Arc<super::super::ContextModeState>) -> Self {
        Self { state }
    }
}

impl AgentTool for CtxStatsTool {
    fn name(&self) -> &'static str {
        super::super::CTX_STATS_TOOL_NAME
    }

    fn description(&self) -> &'static str {
        "Report this process's context-mode counters and the knowledge-base state: executions (ctx_execute, ctx_execute_file, and each ctx_batch_execute/ctx_batch command), bytes read in, bytes returned to context, auto-indexed outputs, journal usage for this session and for the whole project/all-time, chunk/source counts, the SQLite database path and its size. Read-only diagnostics; use it to see what is stored before purging or to check how much context the sandbox has saved."
    }

    fn prompt_snippet(&self) -> Option<String> {
        Some(
            "Report context-mode counters and knowledge-base state: bytes kept out of context, \
chunk/source counts, database size"
                .to_owned(),
        )
    }

    fn parameters(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }))
    }

    fn has_external_side_effects(&self) -> bool {
        false
    }

    fn run(&self, _args: &serde_json::Value, _ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let state = Arc::clone(&self.state);
        let session = state.hooks.session_id();
        Box::pin(async move {
            let process = state.stats.snapshot();
            let db = match state.index.stats().await {
                Ok(db) => db,
                Err(error) => return ToolResult::error(format!("ctx_stats: {error}")),
            };
            let project = match state.index.event_usage(None).await {
                Ok(usage) => usage,
                Err(error) => return ToolResult::error(format!("ctx_stats: {error}")),
            };
            let session_usage = match session.clone() {
                Some(session) => match state.index.event_usage(Some(session)).await {
                    Ok(usage) => usage,
                    Err(error) => return ToolResult::error(format!("ctx_stats: {error}")),
                },
                None => super::super::index::EventUsage {
                    calls: 0,
                    bytes: 0,
                    by_kind: Vec::new(),
                },
            };
            // The session's retention state proves the store is bounded: it
            // reports what is stored now against the active caps.
            let retention = match session.clone() {
                Some(session) => match state.index.retention(session).await {
                    Ok(report) => serde_json::to_value(&report).unwrap_or(serde_json::Value::Null),
                    Err(error) => {
                        return ToolResult::error(format!("ctx_stats: {error}"));
                    }
                },
                None => serde_json::Value::Null,
            };
            let value = serde_json::json!({
                "executions": process.executions,
                "fileExecutions": process.file_executions,
                "bytesIn": process.bytes_in,
                "bytesOut": process.bytes_out,
                "autoIndexes": process.auto_indexes,
                "usage": {
                    "session": session_usage,
                    "project": project,
                    "allTime": project,
                },
                "retention": {
                    "limits": state.index.retention_limits(),
                    "session": retention,
                },
                "chunks": db.chunks,
                "sources": db.sources,
                "sourceList": db.source_list,
                "dbPath": db.db_path,
                "dbSizeBytes": db.db_size_bytes,
            });
            ToolResult {
                content: serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned()),
                images: Vec::new(),
                details: None,
                structured_content: Some(value),
                is_error: false,
                blocked: false,
                terminate: false,
            }
        })
    }
}

pub struct CtxPurgeTool {
    state: Arc<super::super::ContextModeState>,
}

impl CtxPurgeTool {
    pub fn new(state: Arc<super::super::ContextModeState>) -> Self {
        Self { state }
    }
}

impl AgentTool for CtxPurgeTool {
    fn name(&self) -> &'static str {
        super::super::CTX_PURGE_TOOL_NAME
    }

    fn description(&self) -> &'static str {
        "DESTRUCTIVE: permanently delete indexed data. Requires confirm: true; false or absent returns 'purge cancelled' and changes nothing. Scopes (supply at most one): `source` deletes that source's chunks and fetch cache; `session` deletes that session's journal rows (so ctx_resume no longer sees it); `project: true` wipes the whole project knowledge base (chunks, sources, fetch cache and journal). With no scope the whole knowledge base's chunks are removed. Returns the number of rows removed. Use only when the user explicitly asks to clear or reset the index; run ctx_stats first to preview what exists."
    }

    fn prompt_snippet(&self) -> Option<String> {
        Some(
            "Permanently delete indexed data (a source, this session's journal, or the whole \
project base); destructive, needs confirm: true"
                .to_owned(),
        )
    }

    fn parameters(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "confirm": {
                    "type": "boolean",
                    "description": "Must be true. Destructive operation; false or absent returns 'purge cancelled'."
                },
                "source": {
                    "type": "string",
                    "description": "Delete only this source's chunks and fetch cache."
                },
                "session": {
                    "type": "string",
                    "description": "Delete only this session's journal rows."
                },
                "project": {
                    "type": "boolean",
                    "description": "true wipes the whole project knowledge base (chunks, sources, fetch cache, journal)."
                }
            },
            "additionalProperties": false
        }))
    }

    fn has_external_side_effects(&self) -> bool {
        true
    }

    fn run(&self, args: &serde_json::Value, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let state = Arc::clone(&self.state);
        let confirm = args
            .get("confirm")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        // Destructive scopes: a present-but-null, blank, or non-string value
        // must never silently widen a scoped purge into a global one. Only
        // `project: true` counts as the project scope; `project: false` asks
        // for no project purge (upstream).
        let source = match args.get("source") {
            None => None,
            Some(value) => match value
                .as_str()
                .map(str::trim)
                .filter(|source| !source.is_empty())
            {
                Some(source) => Some(source.to_owned()),
                None => {
                    return Box::pin(async {
                        ToolResult::error(
                            "ctx_purge: the `source` parameter must be a non-empty string when provided",
                        )
                    });
                }
            },
        };
        let session = match args.get("session") {
            None => None,
            Some(value) => match value
                .as_str()
                .map(str::trim)
                .filter(|session| !session.is_empty())
            {
                Some(session) => Some(session.to_owned()),
                None => {
                    return Box::pin(async {
                        ToolResult::error(
                            "ctx_purge: the `session` parameter must be a non-empty string when provided",
                        )
                    });
                }
            },
        };
        let project = args
            .get("project")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let scopes =
            usize::from(source.is_some()) + usize::from(session.is_some()) + usize::from(project);
        if scopes > 1 {
            return Box::pin(async {
                ToolResult::error(
                    "ctx_purge: supply at most one scope (`source`, `session`, or `project: true`)",
                )
            });
        }
        let _ = ctx;

        Box::pin(async move {
            if !confirm {
                return ToolResult::ok("purge cancelled");
            }
            let value = if project {
                match state.index.purge_project().await {
                    Ok((chunks, events)) => serde_json::json!({
                        "purged": chunks,
                        "purgedEvents": events,
                        "project": true,
                    }),
                    Err(error) => return ToolResult::error(format!("ctx_purge: {error}")),
                }
            } else if let Some(session) = session {
                match state.index.purge_session(session.clone()).await {
                    Ok(events) => serde_json::json!({
                        "purgedEvents": events,
                        "session": session,
                    }),
                    Err(error) => return ToolResult::error(format!("ctx_purge: {error}")),
                }
            } else {
                let scope = source.clone();
                match state.index.purge(source).await {
                    Ok(rows) => serde_json::json!({ "purged": rows, "source": scope }),
                    Err(error) => return ToolResult::error(format!("ctx_purge: {error}")),
                }
            };
            ToolResult {
                content: serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned()),
                images: Vec::new(),
                details: None,
                structured_content: Some(value),
                is_error: false,
                blocked: false,
                terminate: false,
            }
        })
    }
}
