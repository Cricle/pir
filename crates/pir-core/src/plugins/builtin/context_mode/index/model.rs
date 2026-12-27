use super::*;

// ---------------------------------------------------------------------------
// Budgets
// ---------------------------------------------------------------------------

/// One indexed file's upper bound (also the `ctx_execute_file` read cap).
pub const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// Current on-disk schema version (`PRAGMA user_version`). Bumped when the
/// table layout changes; `ctx_doctor` reports it and the open path migrates
/// older databases (v1 → v2 adds the session/worktree scope columns and the
/// journal `events` table).
pub const SCHEMA_VERSION: i64 = 2;

// ---------------------------------------------------------------------------
// Per-session retention
// ---------------------------------------------------------------------------

// The knowledge base is an append-only store fed by hooks, so without a bound
// a long-lived project grows until the disk fills. Every limit below is
// enforced per session: one session can never evict another session's rows,
// and a session that stops being used stops contributing new rows.
//
// Ordering is always "newest survives": a journal row is kept by `seq` (insert
// order) and a chunk by `(indexed_at, id)`, so eviction removes the oldest
// material first.

/// Journal retention caps, re-exported from the engine-free crate (the same
/// values the journal shaping in `journal.rs` uses).
pub use pir_builtin_context_mode::{
    SESSION_JOURNAL_MAX_BYTES, SESSION_JOURNAL_MAX_ROWS, SESSION_JOURNAL_TTL_SECS,
};
/// Chunks kept per session.
pub const SESSION_CHUNK_MAX_ROWS: usize = 4_000;
/// Chunk text bytes kept per session (`title + content`).
pub const SESSION_CHUNK_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Cached fetch bodies kept for the whole project (they are raw pages, not
/// per-session material): oldest `fetched_at` rows are evicted first.
pub const FETCH_CACHE_MAX_ROWS: usize = 256;
/// Cached fetch bytes kept for the whole project.
pub const FETCH_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Upper bound on the number of queries in one `ctx_search` call.
///
/// Owned by the engine-free crate (it also validates `ctx_batch`); re-exported
/// so both tool paths and the crate cannot drift.
pub use pir_builtin_context_mode::{MAX_QUERY_BYTES, MAX_SEARCH_QUERIES};

/// Files larger than this are skipped by the directory walk.
pub(super) const MAX_INDEX_FILE_BYTES: u64 = MAX_FILE_BYTES;

/// `ctx_resume`'s state-block byte budget (upstream `RESUME_CAP`).
pub const RESUME_CAP: usize = 2_048;

/// Search defaults.
pub const DEFAULT_SEARCH_LIMIT: usize = 3;
pub const MAX_SEARCH_LIMIT: usize = 20;

/// Snippet window around the first matching term.
pub const SNIPPET_CHARS: usize = 500;

/// `ctx_fetch_and_index` cache defaults.
pub const DEFAULT_FETCH_TTL_SECS: u64 = 24 * 60 * 60;

/// Directory-walk bounds for `ctx_index(path: <dir>)`.
pub(super) const WALK_MAX_DEPTH: usize = 5;
pub(super) const WALK_MAX_FILES: usize = 200;

/// Breadth bound: at most this many directory entries are read per
/// directory (the rest are ignored). Without it a single huge flat directory
/// forces an unbounded listing + sort before the file cap can stop the walk.
pub(super) const WALK_MAX_ENTRIES_PER_DIR: usize = 4096;

/// Total-directory bound: a tree of empty directories must not keep the walk
/// running after the file budget was never filled.
pub(super) const WALK_MAX_DIRECTORIES: usize = 2048;

pub(super) const WALK_SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "dist",
    "build",
    ".next",
    "coverage",
    ".venv",
    "__pycache__",
];

pub(super) const WALK_EXTENSIONS: &[&str] = &[
    "md", "mdx", "txt", "json", "yaml", "yml", "ts", "tsx", "js", "jsx", "py", "rs", "go", "sh",
];

// ---------------------------------------------------------------------------
// Data shapes
// ---------------------------------------------------------------------------
// `ParsedChunk` / `IndexDoc` and the chunker are pure text shaping owned by the
// engine-free `pir-builtin-context-mode` crate; this module re-exports them.
pub use pir_builtin_context_mode::{chunk_document, IndexDoc, ParsedChunk};

/// Which rows a search may see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchScope {
    Session,
    Worktree,
    Project,
}

impl SearchScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Worktree => "worktree",
            Self::Project => "project",
        }
    }

    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("session") => Self::Session,
            Some("project") => Self::Project,
            _ => Self::Worktree,
        }
    }
}

/// Result ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchSort {
    Relevance,
    Timeline,
}

impl SearchSort {
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("timeline") => Self::Timeline,
            _ => Self::Relevance,
        }
    }
}

/// One scoped search request (upstream `ctx_search` inputs).
pub struct ScopedSearch {
    pub queries: Vec<String>,
    pub source: Option<String>,
    pub content_type: Option<String>,
    pub limit: usize,
    pub offset: usize,
    pub scope: SearchScope,
    pub sort: SearchSort,
    /// Timeline cursor: return rows with `indexed_at > after` (epoch ms).
    pub after: Option<i64>,
    pub session_id: Option<String>,
    pub worktree: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSummary {
    pub source: String,
    pub content_type: String,
    pub chunks: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexReport {
    pub files: usize,
    pub chunks: usize,
    pub sources: Vec<SourceSummary>,
    /// Older chunks removed by this write to keep the session within its
    /// retention caps.
    pub evicted_chunks: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub id: i64,
    pub title: String,
    pub source: String,
    pub content_type: String,
    pub snippet: String,
    pub line_start: i64,
    pub line_end: i64,
    /// Epoch milliseconds; also the cursor `sort:"timeline", after:<ms>` pages by.
    pub indexed_at: i64,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResult {
    pub query: String,
    pub results: Vec<SearchHit>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub queries: Vec<QueryResult>,
}

/// One journal row (upstream `events`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalEvent {
    pub seq: i64,
    pub session_id: String,
    pub turn: i64,
    pub kind: String,
    pub tool: String,
    pub path: Option<String>,
    pub ok: bool,
    pub exit_code: Option<i64>,
    pub bytes: usize,
    pub body: String,
    pub created_at: i64,
}

/// Usage totals read back from the journal (upstream `ctx_stats` scope rows).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventUsage {
    pub calls: i64,
    pub bytes: i64,
    pub by_kind: Vec<EventKindUsage>,
}

/// One journal `kind` row inside [`EventUsage`].
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventKindUsage {
    pub kind: String,
    pub calls: i64,
    pub bytes: i64,
}

/// The active retention limits (surfaced by `ctx_doctor`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionLimits {
    pub journal_max_rows: usize,
    pub journal_max_bytes: u64,
    pub journal_ttl_secs: u64,
    pub chunk_max_rows: usize,
    pub chunk_max_bytes: u64,
    pub fetch_cache_max_rows: usize,
    pub fetch_cache_max_bytes: u64,
}

impl RetentionLimits {
    /// The compiled-in defaults (every limit is process-constant).
    pub fn defaults() -> Self {
        Self {
            journal_max_rows: SESSION_JOURNAL_MAX_ROWS,
            journal_max_bytes: SESSION_JOURNAL_MAX_BYTES,
            journal_ttl_secs: SESSION_JOURNAL_TTL_SECS,
            chunk_max_rows: SESSION_CHUNK_MAX_ROWS,
            chunk_max_bytes: SESSION_CHUNK_MAX_BYTES,
            fetch_cache_max_rows: FETCH_CACHE_MAX_ROWS,
            fetch_cache_max_bytes: FETCH_CACHE_MAX_BYTES,
        }
    }
}

/// What one session currently stores, and what the last eviction removed.
/// `over_limit` is computed against [`RetentionLimits`], so `ctx_doctor` can
/// report a session that predates the limits before the next write trims it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionReport {
    pub session_id: String,
    pub journal_rows: usize,
    pub journal_bytes: u64,
    pub journal_oldest_secs: u64,
    pub chunk_rows: usize,
    pub chunk_bytes: u64,
    pub over_limit: bool,
}

/// A journal row to append (shape + builder owned by the engine-free crate).
pub use pir_builtin_context_mode::JournalInput;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbStats {
    pub chunks: usize,
    pub sources: usize,
    pub source_list: Vec<SourceSummary>,
    pub db_path: String,
    pub db_size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct CachedFetch {
    pub body: String,
    pub content_type: String,
}

/// Read-only database state reported by `ctx_doctor`. Produced without
/// creating the database file: an absent base reports `exists: false` and
/// zero counters, and FTS5 availability is probed in memory.
#[derive(Debug, Clone)]
pub struct IndexDiagnostics {
    pub path: String,
    pub exists: bool,
    pub open: bool,
    pub size_bytes: u64,
    pub wal_bytes: u64,
    pub fts5_available: bool,
    pub schema_version: i64,
    pub chunks: usize,
    pub sources: usize,
}
